//! DDCI (`ddci.cpp`): tuner programs are remapped onto a CI adapter's CAM and
//! back; one [`DdciHub`] mutex is shared by the threads involved (DEV-215).

use std::collections::{BTreeMap, VecDeque};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ms_ca::{CaService, ProgramTable, TablesResult};
use ms_ca_drivers::ddci::{CiWriter, DDCI_SID, Ddci, TsBuffer};
use ms_sched::MAX_ADAPTERS;
use ms_sched::pmt::CaSink;
use ms_ts::TsStage;

const DEFAULT_LOG: u32 = ms_log::LOG_DDCI;
const DVB_FRAME: usize = 188;
/// 32 TS packets = 6,016 bytes = 47 * 128 bytes (FPGA DMA alignment quantum).
const COALESCE_TARGET_BYTES: usize = 32 * DVB_FRAME;
/// 256 TS packets = 48,128 bytes = 376 * 128 bytes (matches ddbridge DMA buffer).
const MAX_WRITE_CHUNK_BYTES: usize = 256 * DVB_FRAME;
/// Per-CI write queue cap (~140 ms at 60 Mbps) before evicting oldest stale batches.
const MAX_CI_QUEUE_BYTES: usize = 1024 * 1024;
/// Upper bound for micro-coalescing small batches before an idle-edge null flush.
const COALESCE_WAIT: Duration = Duration::from_micros(1500);
/// Maximum retry window on persistent EAGAIN/short writes before dropping a chunk.
const WRITE_STALL_TIMEOUT: Duration = Duration::from_millis(200);
const DROP_LOG_GAP: Duration = Duration::from_secs(5);
const LOOPBACK_DROP_LOG_GAP: Duration = Duration::from_secs(10);
/// Loopback push ring cap: 188-aligned ~2 MB (~500 ms at 4 MB/s, #1527).
pub(crate) const DDCI_PUSH_BACKLOG_MAX: usize = 188 * 10240;
/// Loopback push write chunk: 188-aligned 188 KiB (enigma filepush size, #1527).
const DDCI_PUSH_CHUNK: usize = 188 * 1024;
/// Stall threshold before loopback micro-kick re-primes the BCM playpump (#1527).
pub(crate) const DDCI_KICK_STALL_MS: u64 = 1000;
/// Minimum interval between consecutive loopback micro-kicks (#1527).
pub(crate) const DDCI_KICK_MIN_MS: u64 = 500;
const LOOPBACK_EAGAIN_WAIT: Duration = Duration::from_micros(100);
const LOOPBACK_EAGAIN_MAX: Duration = Duration::from_millis(2);
#[cfg(target_os = "linux")]
const POLLOUT_SLICE_MS: i32 = 5;

const NULL_PACKET: [u8; DVB_FRAME] = {
    let mut pkt = [0xFFu8; DVB_FRAME];
    pkt[0] = 0x47;
    pkt[1] = 0x1F;
    pkt[2] = 0xFF;
    pkt[3] = 0x10;
    pkt
};

#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CiWriterStats {
    pub writes: u64,
    pub null_flushes: u64,
    pub payload_bytes: u64,
    pub dropped_batches: u64,
    pub dropped_bytes: u64,
    pub shed_bytes: u64,
    pub queued_bytes: usize,
}

/// Callback & timing policy for Enigma2 loopback writer stall recovery (#1527).
#[derive(Clone)]
pub(crate) struct LoopbackPushConfig {
    pub kick: Arc<dyn Fn() + Send + Sync>,
    pub stall_ms: u64,
    pub min_kick_ms: u64,
}

impl LoopbackPushConfig {
    pub(crate) fn new(kick: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            kick,
            stall_ms: DDCI_KICK_STALL_MS,
            min_kick_ms: DDCI_KICK_MIN_MS,
        }
    }
}

#[derive(Clone)]
enum CiWriterMode {
    Hardware { coalesce_wait: Duration },
    Loopback(LoopbackPushConfig),
}

struct CiWriteQueue {
    queue: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    in_flight_bytes: usize,
    closed: bool,
    exited: bool,
    flush_req: u64,
    flush_done: u64,
    dropped_batches: u64,
    dropped_bytes: u64,
    shed_bytes: u64,
    last_drop_log: Option<Instant>,
    last_push_write: Instant,
    last_kick: Option<Instant>,
    writes: u64,
    null_flushes: u64,
    payload_bytes: u64,
}

impl Default for CiWriteQueue {
    fn default() -> Self {
        Self {
            queue: VecDeque::new(),
            queued_bytes: 0,
            in_flight_bytes: 0,
            closed: false,
            exited: false,
            flush_req: 0,
            flush_done: 0,
            dropped_batches: 0,
            dropped_bytes: 0,
            shed_bytes: 0,
            last_drop_log: None,
            last_push_write: Instant::now(),
            last_kick: None,
            writes: 0,
            null_flushes: 0,
            payload_bytes: 0,
        }
    }
}

struct CiWriteShared {
    state: Mutex<CiWriteQueue>,
    cvar: Condvar,
}

impl CiWriteShared {
    fn new() -> Self {
        Self {
            state: Mutex::new(CiWriteQueue::default()),
            cvar: Condvar::new(),
        }
    }

    fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed
    }
}

/// Decoupled per-CI writer thread: hardware idle-edge coalescer or loopback push loop.
struct CiWriterTask {
    dev: usize,
    mode: CiWriterMode,
    shared: Arc<CiWriteShared>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl CiWriterTask {
    fn spawn(
        dev: usize,
        writer: Box<dyn CiWriter + Send>,
        mode: CiWriterMode,
    ) -> Result<Self, (std::io::Error, Box<dyn CiWriter + Send>)> {
        let shared = Arc::new(CiWriteShared::new());
        let worker_shared = Arc::clone(&shared);
        let worker_mode = mode.clone();
        let writer_slot = Arc::new(Mutex::new(Some(writer)));
        let worker_slot = Arc::clone(&writer_slot);
        let spawned = std::thread::Builder::new()
            .name(format!("CI_wr_{dev}"))
            .spawn(move || {
                let ci = worker_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .expect("writer present");
                run_ci_writer(dev, ci, worker_shared, worker_mode);
            });
        match spawned {
            Ok(handle) => Ok(Self {
                dev,
                mode,
                shared,
                thread: Mutex::new(Some(handle)),
            }),
            Err(err) => {
                let ci = writer_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .expect("writer returned on spawn failure");
                Err((err, ci))
            }
        }
    }

    fn enqueue(&self, payload: Vec<u8>) {
        if payload.is_empty() {
            return;
        }
        let kick_cb = {
            let mut q = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if q.closed {
                return;
            }
            match &self.mode {
                CiWriterMode::Hardware { .. } => {
                    let mut evicted_batches = 0u64;
                    let mut evicted_bytes = 0u64;
                    while !q.queue.is_empty()
                        && q.queued_bytes.saturating_add(payload.len()) > MAX_CI_QUEUE_BYTES
                    {
                        let Some(old) = q.queue.pop_front() else {
                            break;
                        };
                        q.queued_bytes = q.queued_bytes.saturating_sub(old.len());
                        evicted_batches += 1;
                        evicted_bytes += old.len() as u64;
                    }
                    if evicted_batches > 0 {
                        q.dropped_batches = q.dropped_batches.saturating_add(evicted_batches);
                        q.dropped_bytes = q.dropped_bytes.saturating_add(evicted_bytes);
                        let now = Instant::now();
                        if q.last_drop_log
                            .is_none_or(|prev| now.duration_since(prev) >= DROP_LOG_GAP)
                        {
                            q.last_drop_log = Some(now);
                            ms_log::log!(
                                "DDCI {}: write queue full ({} B cap), dropped {} batches ({} B total)",
                                self.dev,
                                MAX_CI_QUEUE_BYTES,
                                q.dropped_batches,
                                q.dropped_bytes
                            );
                        }
                    }
                    q.queued_bytes = q.queued_bytes.saturating_add(payload.len());
                    q.queue.push_back(payload);
                    self.shared.cvar.notify_all();
                    None
                }
                CiWriterMode::Loopback(cfg) => {
                    let now = Instant::now();
                    let pending = q.queued_bytes.saturating_add(q.in_flight_bytes);
                    if pending == 0 {
                        q.last_push_write = now;
                    }
                    // Loopback never overwrites queued bytes: full ring drops newest (#1527).
                    if pending.saturating_add(payload.len()) > DDCI_PUSH_BACKLOG_MAX {
                        q.dropped_batches = q.dropped_batches.saturating_add(1);
                        q.dropped_bytes = q.dropped_bytes.saturating_add(payload.len() as u64);
                        if q.last_drop_log
                            .is_none_or(|prev| now.duration_since(prev) >= LOOPBACK_DROP_LOG_GAP)
                        {
                            q.last_drop_log = Some(now);
                            ms_log::log!(
                                "DDCI {}: push ring full, dropped {} bytes total",
                                self.dev,
                                q.dropped_bytes
                            );
                        }
                    } else {
                        q.queued_bytes = q.queued_bytes.saturating_add(payload.len());
                        q.queue.push_back(payload);
                        self.shared.cvar.notify_all();
                    }
                    let backlog = q.queued_bytes.saturating_add(q.in_flight_bytes);
                    let stall = now.duration_since(q.last_push_write);
                    let stall_limit = Duration::from_millis(cfg.stall_ms);
                    let min_gap = Duration::from_millis(cfg.min_kick_ms);
                    if stall > stall_limit
                        && q.last_kick
                            .is_none_or(|prev| now.duration_since(prev) > min_gap)
                    {
                        q.last_kick = Some(now);
                        ms_log::log!(
                            "DDCI {}: kick stall={}ms backlog={}KB",
                            self.dev,
                            stall.as_millis(),
                            backlog / 1024
                        );
                        Some(Arc::clone(&cfg.kick))
                    } else {
                        None
                    }
                }
            }
        };
        if let Some(kick) = kick_cb {
            kick();
        }
    }

    #[cfg(test)]
    fn flush(&self) {
        let mut q = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let target = q.flush_req.saturating_add(1);
        q.flush_req = target;
        self.shared.cvar.notify_all();
        while !q.exited && q.flush_done < target {
            q = self
                .shared
                .cvar
                .wait(q)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    fn stats(&self) -> CiWriterStats {
        let q = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        CiWriterStats {
            writes: q.writes,
            null_flushes: q.null_flushes,
            payload_bytes: q.payload_bytes,
            dropped_batches: q.dropped_batches,
            dropped_bytes: q.dropped_bytes,
            shed_bytes: q.shed_bytes,
            queued_bytes: q.queued_bytes,
        }
    }
}

impl Drop for CiWriterTask {
    fn drop(&mut self) {
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let mut q = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        q.closed = true;
        self.shared.cvar.notify_all();
        if let Some(handle) = handle {
            let deadline = Instant::now() + ms_net::dataplane::SHUTDOWN_JOIN_TIMEOUT;
            while !q.exited {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (guard, wait) = self
                    .shared
                    .cvar
                    .wait_timeout(q, rem)
                    .unwrap_or_else(PoisonError::into_inner);
                q = guard;
                if wait.timed_out() {
                    break;
                }
            }
            if q.exited {
                drop(q);
                let _ = handle.join();
                q = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
            } else {
                ms_log::log!(
                    "DDCI {} writer thread did not exit within {} ms, detaching",
                    self.dev,
                    ms_net::dataplane::SHUTDOWN_JOIN_TIMEOUT.as_millis()
                );
            }
        }
        if matches!(self.mode, CiWriterMode::Loopback(_)) && q.queued_bytes > 0 {
            let left = q.queued_bytes;
            ms_log::log!(
                "DDCI {}: push stop shedding {} backlog bytes",
                self.dev,
                left
            );
            q.shed_bytes = q.shed_bytes.saturating_add(left as u64);
            q.queue.clear();
            q.queued_bytes = 0;
        }
    }
}

#[derive(Clone)]
enum CiWriterHandle {
    Async(Arc<CiWriterTask>),
    Sync {
        writer: Arc<Mutex<Box<dyn CiWriter + Send>>>,
        append_null: bool,
    },
}

impl CiWriterHandle {
    fn spawn(dev: usize, writer: Box<dyn CiWriter + Send>, mode: CiWriterMode) -> Self {
        let append_null = matches!(mode, CiWriterMode::Hardware { .. });
        match CiWriterTask::spawn(dev, writer, mode) {
            Ok(task) => Self::Async(Arc::new(task)),
            Err((err, writer)) => {
                ms_log::log!(
                    "ddci_open_device: failed to spawn writer thread for DDCI {}: {}; falling back to synchronous writes",
                    dev,
                    err
                );
                Self::Sync {
                    writer: Arc::new(Mutex::new(writer)),
                    append_null,
                }
            }
        }
    }

    fn enqueue(&self, dev: usize, mut payload: Vec<u8>) {
        if payload.is_empty() {
            return;
        }
        match self {
            Self::Async(task) => task.enqueue(payload),
            Self::Sync {
                writer,
                append_null,
            } => {
                if *append_null {
                    payload.extend_from_slice(&NULL_PACKET);
                }
                let mut ci = writer.lock().unwrap_or_else(PoisonError::into_inner);
                write_chunk_sync(&mut **ci, dev, &payload);
            }
        }
    }

    #[cfg(test)]
    fn flush(&self) {
        if let Self::Async(task) = self {
            task.flush();
        }
    }

    #[cfg(test)]
    fn stats(&self) -> CiWriterStats {
        match self {
            Self::Async(task) => task.stats(),
            Self::Sync { .. } => CiWriterStats::default(),
        }
    }
}

struct ExitGuard(Arc<CiWriteShared>);

impl Drop for ExitGuard {
    fn drop(&mut self) {
        let mut q = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        q.exited = true;
        q.flush_done = q.flush_req;
        self.0.cvar.notify_all();
    }
}

fn drain_into(q: &mut CiWriteQueue, scratch: &mut Vec<u8>, max_chunk: usize) {
    while let Some(front) = q.queue.front() {
        if !scratch.is_empty() && scratch.len() + front.len() > max_chunk {
            break;
        }
        let Some(chunk) = q.queue.pop_front() else {
            break;
        };
        q.queued_bytes = q.queued_bytes.saturating_sub(chunk.len());
        scratch.extend_from_slice(&chunk);
    }
}

fn run_ci_writer(
    dev: usize,
    mut ci: Box<dyn CiWriter + Send>,
    shared: Arc<CiWriteShared>,
    mode: CiWriterMode,
) {
    let _exit = ExitGuard(Arc::clone(&shared));
    let (coalesce_wait, max_chunk, is_loopback) = match mode {
        CiWriterMode::Hardware { coalesce_wait } => (coalesce_wait, MAX_WRITE_CHUNK_BYTES, false),
        CiWriterMode::Loopback(_) => (Duration::ZERO, DDCI_PUSH_CHUNK, true),
    };
    let mut scratch = Vec::with_capacity(COALESCE_TARGET_BYTES + DVB_FRAME);
    loop {
        let (going_idle, drained_flush, payload_len) = {
            let mut q = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            while q.queue.is_empty() && !q.closed {
                if q.flush_done < q.flush_req {
                    q.flush_done = q.flush_req;
                    shared.cvar.notify_all();
                }
                q = shared.cvar.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
            if q.closed && (is_loopback || q.queue.is_empty()) {
                break;
            }
            scratch.clear();
            drain_into(&mut q, &mut scratch, max_chunk);
            if !is_loopback
                && scratch.len() < COALESCE_TARGET_BYTES
                && q.queue.is_empty()
                && !q.closed
                && q.flush_done == q.flush_req
                && !coalesce_wait.is_zero()
            {
                let deadline = Instant::now() + coalesce_wait;
                while scratch.len() < COALESCE_TARGET_BYTES
                    && !q.closed
                    && q.flush_done == q.flush_req
                {
                    drain_into(&mut q, &mut scratch, max_chunk);
                    if scratch.len() >= COALESCE_TARGET_BYTES || !q.queue.is_empty() {
                        break;
                    }
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (guard, wait) = shared
                        .cvar
                        .wait_timeout(q, rem)
                        .unwrap_or_else(PoisonError::into_inner);
                    q = guard;
                    drain_into(&mut q, &mut scratch, max_chunk);
                    if wait.timed_out() || !q.queue.is_empty() {
                        break;
                    }
                }
            }
            let going_idle = q.queue.is_empty();
            let drained_flush = if going_idle { q.flush_req } else { 0 };
            q.in_flight_bytes = scratch.len();
            (going_idle, drained_flush, scratch.len())
        };
        if is_loopback {
            write_chunk_loopback(&mut *ci, dev, &scratch, &shared);
        } else {
            // Append one 0x1FFF null packet only on active-to-idle edges (#1437/#1447, DEV-304).
            if going_idle {
                scratch.extend_from_slice(&NULL_PACKET);
            }
            write_chunk(&mut *ci, dev, &scratch, &shared);
        }
        let mut q = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        q.in_flight_bytes = 0;
        q.writes = q.writes.saturating_add(1);
        q.payload_bytes = q.payload_bytes.saturating_add(payload_len as u64);
        if !is_loopback && going_idle {
            q.null_flushes = q.null_flushes.saturating_add(1);
        }
        if drained_flush > q.flush_done {
            q.flush_done = drained_flush;
            shared.cvar.notify_all();
        }
    }
}

fn write_chunk_loopback(
    ci: &mut dyn CiWriter,
    dev: usize,
    buf: &[u8],
    shared: &Arc<CiWriteShared>,
) {
    let total = buf.len();
    let mut sent = 0usize;
    let mut backoff = LOOPBACK_EAGAIN_WAIT;
    while sent < total && !shared.is_closed() {
        let slice = &buf[sent..];
        let rb = ci.writev(&[slice]);
        if rb > 0 {
            sent = sent.saturating_add(rb as usize).min(total);
            backoff = LOOPBACK_EAGAIN_WAIT;
            let mut q = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            q.last_push_write = Instant::now();
            continue;
        }
        let err = ci.last_errno();
        if rb < 0 && (err == libc::EAGAIN || err == libc::EWOULDBLOCK) {
            // BCM playpump drivers ignore POLLOUT; back off 100 us -> 2 ms while stalled.
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(LOOPBACK_EAGAIN_MAX);
            continue;
        }
        if rb < 0 && err == libc::EINTR {
            continue;
        }
        if !shared.is_closed() && !(rb < 0 && err == libc::EBADF) {
            ms_log::log!(
                "DDCI {}: push write {} ({} queued)",
                dev,
                if rb == 0 { "zero" } else { ci.last_error() },
                slice.len()
            );
        }
        return;
    }
}

fn log_incomplete(ci: &dyn CiWriter, dev: usize, rb: isize, total: usize) {
    ms_log::log!(
        "ddci_process_ts: write incomplete to DDCI {},fd {}, wrote {} out of {} (iop 1), errno {}: {}",
        dev,
        ci.fd(),
        rb,
        total,
        ci.last_errno(),
        ci.last_error()
    );
}

fn wait_writable(ci: &dyn CiWriter, shared: &Arc<CiWriteShared>) -> bool {
    if shared.is_closed() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let fd = ci.fd();
        if fd >= 0 {
            return !matches!(
                ms_net::sys::poll_wait_writable(fd, POLLOUT_SLICE_MS),
                ms_tuner::WaitReadable::ErrOrHup
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = ci;
    std::thread::sleep(Duration::from_millis(1));
    !shared.is_closed()
}

fn write_chunk(ci: &mut dyn CiWriter, dev: usize, buf: &[u8], shared: &Arc<CiWriteShared>) {
    let total = buf.len();
    let mut sent = 0usize;
    let mut stall_since: Option<Instant> = None;
    while sent < total {
        let slice = &buf[sent..];
        ms_log::debugm_hot!(
            "writing {} bytes to DDCI device {}, fd {}, sock {}",
            slice.len(),
            dev,
            ci.fd(),
            ci.socket()
        );
        let rb = ci.writev(&[slice]);
        if rb > 0 {
            sent = sent.saturating_add(rb as usize).min(total);
            stall_since = None;
            if sent == total {
                return;
            }
            if !wait_writable(ci, shared) {
                log_incomplete(ci, dev, sent as isize, total);
                return;
            }
            continue;
        }
        let err = ci.last_errno();
        let retryable =
            rb < 0 && (err == libc::EAGAIN || err == libc::EWOULDBLOCK || err == libc::EINTR);
        if !retryable {
            let reported = if sent > 0 { sent as isize } else { rb };
            log_incomplete(ci, dev, reported, total);
            return;
        }
        let since = *stall_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= WRITE_STALL_TIMEOUT || shared.is_closed() {
            let reported = if sent > 0 { sent as isize } else { rb };
            log_incomplete(ci, dev, reported, total);
            return;
        }
        if err != libc::EINTR && !wait_writable(ci, shared) {
            let reported = if sent > 0 { sent as isize } else { rb };
            log_incomplete(ci, dev, reported, total);
            return;
        }
    }
}

fn write_chunk_sync(ci: &mut dyn CiWriter, dev: usize, buf: &[u8]) {
    ms_log::debugm_hot!(
        "writing {} bytes to DDCI device {}, fd {}, sock {}",
        buf.len(),
        dev,
        ci.fd(),
        ci.socket()
    );
    let rb = ci.writev(&[buf]);
    if rb != buf.len() as isize {
        log_incomplete(ci, dev, rb, buf.len());
    }
}

/// Shared DDCI state.
pub struct DdciState {
    pub ddci: Ddci,
    pub programs: ProgramTable,
    writers: BTreeMap<usize, CiWriterHandle>,
    first_channel_hooks: BTreeMap<usize, Arc<dyn Fn() + Send + Sync>>,
    origin: Instant,
}

struct DdciFlags {
    enabled_devices: AtomicUsize,
    sync_version: AtomicUsize,
    ci_adapter: [AtomicBool; MAX_ADAPTERS],
    mapped_adapter: [AtomicBool; MAX_ADAPTERS],
}

impl Default for DdciFlags {
    fn default() -> Self {
        Self {
            enabled_devices: AtomicUsize::new(0),
            sync_version: AtomicUsize::new(1),
            ci_adapter: std::array::from_fn(|_| AtomicBool::new(false)),
            mapped_adapter: std::array::from_fn(|_| AtomicBool::new(false)),
        }
    }
}

/// Lock guard that refreshes atomic fast-path flags when dropped after mutable access.
pub struct DdciGuard<'a> {
    guard: Option<MutexGuard<'a, DdciState>>,
    flags: &'a DdciFlags,
    mutated: bool,
}

impl Deref for DdciGuard<'_> {
    type Target = DdciState;

    fn deref(&self) -> &Self::Target {
        self.guard.as_ref().expect("guard present until drop")
    }
}

impl DerefMut for DdciGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.mutated = true;
        self.guard.as_mut().expect("guard present until drop")
    }
}

impl Drop for DdciGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut guard) = self.guard.take()
            && self.mutated
        {
            DdciHub::sync_flags(&mut guard, self.flags);
        }
    }
}

/// Handle to the shared DDCI state.
#[derive(Clone)]
pub struct DdciHub {
    state: Arc<Mutex<DdciState>>,
    flags: Arc<DdciFlags>,
}

impl Default for DdciHub {
    fn default() -> Self {
        Self::new()
    }
}

impl DdciHub {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(DdciState {
                ddci: Ddci::new(),
                programs: ProgramTable::new(),
                writers: BTreeMap::new(),
                first_channel_hooks: BTreeMap::new(),
                origin: Instant::now(),
            })),
            flags: Arc::new(DdciFlags::default()),
        }
    }

    fn sync_flags(state: &mut DdciState, flags: &DdciFlags) {
        let enabled = state.ddci.devices.values().filter(|d| d.enabled).count();
        flags.enabled_devices.store(enabled, Ordering::Relaxed);
        flags
            .sync_version
            .store(state.ddci.sync_version() as usize, Ordering::Release);
        for aid in 0..MAX_ADAPTERS {
            let is_ci = state.ddci.devices.contains_key(&aid);
            let mut is_mapped = false;
            for d in state.ddci.devices.values_mut() {
                let mapped = d.enabled
                    && d.mapping
                        .values()
                        .any(|m| usize::from(m.ad) == aid && m.rewrite);
                if mapped {
                    is_mapped = true;
                } else {
                    if let Some(ri) = d.read_index.get_mut(aid) {
                        *ri = 0;
                    }
                    if let Some(init) = d.read_index_init.get_mut(aid) {
                        *init = false;
                    }
                }
            }
            flags.ci_adapter[aid].store(is_ci, Ordering::Relaxed);
            flags.mapped_adapter[aid].store(is_mapped, Ordering::Relaxed);
        }
    }

    /// Raw state lock for hot data-plane stages that do not change device/mapping topology.
    fn lock_stage(&self) -> MutexGuard<'_, DdciState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state; a poisoned lock still holds consistent tables.
    pub fn lock(&self) -> DdciGuard<'_> {
        DdciGuard {
            guard: Some(self.state.lock().unwrap_or_else(PoisonError::into_inner)),
            flags: &self.flags,
            mutated: false,
        }
    }

    pub fn enabled_devices(&self) -> usize {
        self.flags.enabled_devices.load(Ordering::Relaxed)
    }

    pub fn sync_version(&self) -> usize {
        self.flags.sync_version.load(Ordering::Acquire)
    }

    pub fn is_ci_adapter(&self, aid: u16) -> bool {
        self.flags
            .ci_adapter
            .get(usize::from(aid))
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    pub fn is_mapped_adapter(&self, aid: u16) -> bool {
        self.flags
            .mapped_adapter
            .get(usize::from(aid))
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// `ddci_open_device`: CI adapter `aid` writes to its CAM through `writer`.
    pub fn open_device(&self, aid: usize, writer: Box<dyn CiWriter + Send>, disable_cat: bool) {
        self.open_device_with_coalesce(aid, writer, disable_cat, COALESCE_WAIT);
    }

    fn open_device_with_coalesce(
        &self,
        aid: usize,
        writer: Box<dyn CiWriter + Send>,
        disable_cat: bool,
        coalesce_wait: Duration,
    ) {
        let handle = CiWriterHandle::spawn(aid, writer, CiWriterMode::Hardware { coalesce_wait });
        let old = {
            let mut state = self.lock();
            state.ddci.create_adapter(aid as u16);
            let mut device = ms_ca_drivers::ddci::DdciDevice::opened(aid as i32);
            // The option parser already logged it, as `disable_cat_adapters` does.
            device.disable_cat = disable_cat;
            state.ddci.devices.insert(aid, device);
            state.ddci.bump_sync_version();
            state.ddci.post_tune_ci(aid as u16);
            state.writers.insert(aid, handle)
        };
        drop(old);
    }

    /// `ddci_open_enigma`: opens an Enigma2 DVR loopback CI device (`--enigma-ddci`, #1527).
    pub(crate) fn open_loopback_device(
        &self,
        aid: usize,
        ci_slot: Option<u32>,
        writer: Box<dyn CiWriter + Send>,
        disable_cat: bool,
        push_cfg: LoopbackPushConfig,
        on_first_channel: Arc<dyn Fn() + Send + Sync>,
    ) {
        let handle = CiWriterHandle::spawn(aid, writer, CiWriterMode::Loopback(push_cfg));
        let old = {
            let mut state = self.lock();
            state.ddci.create_adapter(aid as u16);
            let mut device = ms_ca_drivers::ddci::DdciDevice::opened_loopback(aid as i32, ci_slot);
            device.disable_cat = disable_cat;
            state.ddci.devices.insert(aid, device);
            state.ddci.bump_sync_version();
            state.ddci.post_tune_ci(aid as u16);
            state.first_channel_hooks.insert(aid, on_first_channel);
            state.writers.insert(aid, handle)
        };
        drop(old);
    }

    /// Stops a loopback writer and releases its CI slot claim (`ddci_close_adapter`).
    pub(crate) fn close_loopback_device(&self, aid: usize) -> Option<u32> {
        let (old_writer, released) = {
            let mut state = self.lock();
            if !state.ddci.is_loopback(aid) {
                return None;
            }
            state.first_channel_hooks.remove(&aid);
            let writer = state.writers.remove(&aid);
            let slot = state.ddci.release_loopback_claim(aid);
            (writer, slot)
        };
        drop(old_writer);
        released
    }

    #[cfg(test)]
    pub(crate) fn flush_writers(&self) {
        let writers: Vec<CiWriterHandle> = {
            let state = self.lock_stage();
            state.writers.values().cloned().collect()
        };
        for writer in writers {
            writer.flush();
        }
    }

    #[cfg(test)]
    pub(crate) fn has_writer(&self, aid: usize) -> bool {
        self.lock_stage().writers.contains_key(&aid)
    }

    #[cfg(test)]
    pub(crate) fn writer_stats(&self, aid: usize) -> CiWriterStats {
        let writer = self.lock_stage().writers.get(&aid).cloned();
        writer.map_or_else(CiWriterStats::default, |w| w.stats())
    }

    /// `(adapter, pid)` pairs DDCI subscribed with `DDCI_SID`.
    pub fn ddci_pids(&self) -> Vec<(usize, u16)> {
        let state = self.lock();
        let mut pids = Vec::new();
        for (aid, adapter) in &state.ddci.adapters {
            for (pid, entry) in &adapter.pids {
                if !entry.deleted && entry.sids.contains(&DDCI_SID) {
                    pids.push((usize::from(*aid), *pid));
                }
            }
        }
        pids
    }
}

/// `ddci_ts` on a tuner adapter: mapped packets go to the CAMs and their
/// output replaces null packets. Runs before the descrambler (pmt.cpp:1520).
pub struct DdciStage {
    hub: DdciHub,
    aid: u16,
}

impl DdciStage {
    pub fn new(hub: DdciHub, aid: usize) -> Self {
        hub.lock().ddci.create_adapter(aid as u16);
        Self {
            hub,
            aid: aid as u16,
        }
    }
}

impl TsStage for DdciStage {
    fn process(&mut self, buf: &mut [u8]) {
        let mut data = buf.to_vec();
        let capacity = data.len();
        self.process_buf(&mut data, capacity);
        buf.copy_from_slice(&data[..buf.len()]);
    }

    fn process_buf(&mut self, buf: &mut Vec<u8>, capacity: usize) {
        if usize::from(self.aid) >= MAX_ADAPTERS
            || self.hub.is_ci_adapter(self.aid)
            || self.hub.enabled_devices() == 0
            || !self.hub.is_mapped_adapter(self.aid)
        {
            return;
        }
        let rlen = buf.len();
        let max_len = capacity.max(rlen);
        let mut ts = TsBuffer {
            id: self.aid,
            buf: std::mem::take(buf),
            rlen,
        };
        let mut pending: Vec<(usize, Vec<u8>, CiWriterHandle)> = Vec::new();
        {
            let mut guard = self.hub.lock_stage();
            let state = &mut *guard;
            if state.ddci.devices.contains_key(&usize::from(self.aid)) {
                *buf = ts.buf;
                return;
            }
            let devs: Vec<usize> = state
                .ddci
                .devices
                .iter()
                .filter_map(|(&id, d)| d.enabled.then_some(id))
                .collect();
            state.ddci.now_ms = state.origin.elapsed().as_millis() as u64;
            for dev in devs {
                let Some(mut prepared) =
                    state
                        .ddci
                        .prepare_ts_write(&mut ts, dev, &mut state.programs)
                else {
                    continue;
                };
                let payload = prepared.take_data();
                let writer = state.writers.get(&dev).cloned();
                state
                    .ddci
                    .finish_ts_write_capped(dev, &mut ts, prepared, max_len);
                if !payload.is_empty()
                    && let Some(writer) = writer
                {
                    pending.push((dev, payload, writer));
                }
            }
        }
        for (dev, payload, writer) in pending {
            writer.enqueue(dev, payload);
        }
        if ts.rlen > rlen {
            ms_log::diag::count_batch_growth(i64::from(self.aid), ts.rlen as u64);
        }
        let mut data = ts.buf;
        data.truncate(ts.rlen);
        *buf = data;
    }
}

/// `ddci_read_sec_data`: the CI adapter's batch, after its own PSI pass,
/// goes to the device FIFO the tuner adapters read from.
pub struct DdciCapture {
    hub: DdciHub,
    aid: usize,
}

impl DdciCapture {
    pub fn new(hub: DdciHub, aid: usize) -> Self {
        Self { hub, aid }
    }
}

impl TsStage for DdciCapture {
    fn process(&mut self, buf: &mut [u8]) {
        self.hub.lock_stage().ddci.push_from_cam(self.aid, buf);
    }
}

/// The DDCI `SCA_op` (`ddci_process_pmt`/`ddci_del_pmt`).
pub struct DdciSink {
    pub hub: DdciHub,
}

impl CaSink for DdciSink {
    fn add_pmt(&mut self, service: &CaService, update: bool) -> TablesResult {
        let program = crate::dvbca::program_from_service(service);
        let (res, unpause_hooks) = {
            let mut guard = self.hub.lock();
            let state = &mut *guard;
            let zero_before: Vec<usize> = state
                .ddci
                .devices
                .iter()
                .filter_map(|(&id, d)| (d.loopback && d.channels == 0).then_some(id))
                .collect();
            state.ddci.now_ms = state.origin.elapsed().as_millis() as u64;
            state.programs.insert(program.clone());
            state.ddci.bump_sync_version();
            let res = state
                .ddci
                .process_pmt(service.adapter as u16, &program, update);
            let hooks: Vec<Arc<dyn Fn() + Send + Sync>> = if res == TablesResult::Ok {
                zero_before
                    .into_iter()
                    .filter(|&id| state.ddci.active_channel_count(id) == 1)
                    .filter_map(|id| state.first_channel_hooks.get(&id).cloned())
                    .collect()
            } else {
                Vec::new()
            };
            (res, hooks)
        };
        for hook in unpause_hooks {
            hook();
        }
        res
    }

    fn del_pmt(&mut self, service: &CaService) -> TablesResult {
        let program = crate::dvbca::program_from_service(service);
        let mut hub = self.hub.lock();
        hub.ddci.del_pmt(service.adapter as u16, &program);
        hub.programs.del(service.pmt_id as i32);
        TablesResult::Ok
    }

    fn close_dev(&mut self, aid: usize) {
        let _ = self.hub.close_loopback_device(aid);
    }
}

/// Linux DDCI devices: `/dev/dvb/adapterN/caM` next to `secM` or `ciM`.
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
pub mod linux {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    use ms_ca_drivers::ddci::CiWriter;
    use ms_tuner::{PidSet, SignalStatus, TsBuf, TuneParams, Tuner, TunerError};

    /// One DDCI pair found by `find_ddci_adapter`.
    pub struct DdciNode {
        pub pa: u32,
        pub fe: u32,
    }

    /// `find_ddci_adapter`: CA plus sec (or ci) node of the same number.
    pub fn find() -> Vec<DdciNode> {
        let mut nodes = Vec::new();
        for pa in 0..16u32 {
            for fe in 0..8u32 {
                let base = format!("/dev/dvb/adapter{pa}");
                let ca = Path::new(&format!("{base}/ca{fe}")).exists();
                let sec = Path::new(&format!("{base}/sec{fe}")).exists()
                    || Path::new(&format!("{base}/ci{fe}")).exists();
                if ca && sec {
                    nodes.push(DdciNode { pa, fe });
                }
            }
        }
        nodes
    }

    /// `ddci_open_device`: the write and read handles of the CAM TS interface.
    pub fn open(aid: usize, node: &DdciNode) -> io::Result<(DdciReader, DdciWriter)> {
        ms_log::log!(
            "DDCI opening [{}] adapter {} and frontend {}",
            aid,
            node.pa,
            node.fe
        );
        let open = |path: &str, write: bool| {
            OpenOptions::new()
                .read(!write)
                .write(write)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
        };
        let sec = format!("/dev/dvb/adapter{}/sec{}", node.pa, node.fe);
        let ci = format!("/dev/dvb/adapter{}/ci{}", node.pa, node.fe);
        let (writer, path) = match open(&sec, true) {
            Ok(file) => (file, sec),
            Err(_) => match open(&ci, true) {
                Ok(file) => (file, ci),
                Err(error) => {
                    ms_log::log!(
                        "ddci_open_device: could not open {} in WRONLY mode error {}: {}",
                        ci,
                        ms_log::errno(&error),
                        ms_log::strerror(&error)
                    );
                    return Err(error);
                }
            },
        };
        let reader = match open(&path, false) {
            Ok(file) => file,
            Err(error) => {
                ms_log::log!(
                    "ddci_open_device: could not open {} in RDONLY mode error {}: {}",
                    path,
                    ms_log::errno(&error),
                    ms_log::strerror(&error)
                );
                return Err(error);
            }
        };
        let writer = DdciWriter::new(writer);
        ms_log::log!(
            "opened DDCI adapter {} fe:{} dvr:{}",
            aid,
            CiWriter::fd(&writer),
            reader.as_raw_fd()
        );
        Ok((DdciReader::new(reader), writer))
    }

    /// The CAM output as the CI adapter's tuner (`ad->dvr`).
    pub struct DdciReader {
        file: File,
        scratch: Vec<u8>,
        partial: Vec<u8>,
        wake_fd: Option<i32>,
        #[cfg(test)]
        polls: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    }

    impl DdciReader {
        pub fn new(file: File) -> Self {
            Self {
                file,
                scratch: Vec::new(),
                partial: Vec::new(),
                wake_fd: None,
                #[cfg(test)]
                polls: None,
            }
        }

        #[cfg(test)]
        pub fn with_poll_counter(
            file: File,
            polls: std::sync::Arc<std::sync::atomic::AtomicU64>,
        ) -> Self {
            Self {
                file,
                scratch: Vec::new(),
                partial: Vec::new(),
                wake_fd: None,
                polls: Some(polls),
            }
        }
    }

    impl Tuner for DdciReader {
        fn tune(&mut self, _params: &TuneParams) -> Result<(), TunerError> {
            self.partial.clear();
            Ok(())
        }

        fn set_pids(&mut self, _pids: &PidSet) -> Result<(), TunerError> {
            Ok(())
        }

        fn status(&self) -> SignalStatus {
            SignalStatus::default()
        }

        fn set_wake_fd(&mut self, fd: i32) {
            self.wake_fd = Some(fd);
        }

        fn wait_readable(&mut self, timeout: std::time::Duration) -> ms_tuner::WaitReadable {
            #[cfg(test)]
            if let Some(polls) = &self.polls {
                polls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(wake) = self.wake_fd {
                let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
                return ms_net::sys::poll_wait_readable_or_wake(self.file.as_raw_fd(), wake, ms);
            }
            let ms = timeout.as_millis().min(20) as i32;
            ms_net::sys::poll_wait_readable(self.file.as_raw_fd(), ms)
        }

        fn read(&mut self, buf: &mut TsBuf) -> Result<usize, TunerError> {
            let mut pushed = 0;
            if self.partial.len() >= 188 {
                pushed +=
                    crate::enigma_ddci::linux::push_aligned_stream(&mut self.partial, &[], buf);
                if buf.remaining_bytes() < 188 {
                    return Ok(pushed);
                }
            }
            let want = buf.remaining_bytes();
            if want == 0 {
                return Ok(pushed);
            }
            if self.scratch.len() < want {
                self.scratch.resize(want, 0);
            }
            match self.file.read(&mut self.scratch[..want]) {
                Ok(n) => {
                    pushed += crate::enigma_ddci::linux::push_aligned_stream(
                        &mut self.partial,
                        &self.scratch[..n],
                        buf,
                    );
                    Ok(pushed)
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(pushed),
                Err(e) => Err(TunerError::Io(e)),
            }
        }
    }

    /// `writev` on `ad->fe` of the CI adapter.
    pub struct DdciWriter {
        file: File,
        /// `errno` after a failed write, for the incomplete-write log.
        errno: i32,
        error: String,
    }

    impl DdciWriter {
        pub(crate) fn new(file: File) -> Self {
            Self {
                file,
                errno: 0,
                error: String::new(),
            }
        }
    }

    impl CiWriter for DdciWriter {
        fn writev(&mut self, iov: &[&[u8]]) -> isize {
            let res = if iov.len() == 1 {
                self.file.write(iov[0])
            } else {
                let slices: Vec<io::IoSlice<'_>> =
                    iov.iter().map(|s| io::IoSlice::new(s)).collect();
                self.file.write_vectored(&slices)
            };
            match res {
                Ok(n) => n as isize,
                Err(error) => {
                    self.errno = ms_log::errno(&error);
                    self.error = ms_log::strerror(&error);
                    -1
                }
            }
        }

        fn last_errno(&self) -> i32 {
            self.errno
        }

        fn last_error(&self) -> &str {
            &self.error
        }

        fn fd(&self) -> i32 {
            use std::os::unix::io::AsRawFd;
            self.file.as_raw_fd()
        }
    }
}

#[cfg(test)]
pub(crate) struct NullWriter;

#[cfg(test)]
impl CiWriter for NullWriter {
    fn writev(&mut self, iov: &[&[u8]]) -> isize {
        iov.iter().map(|p| p.len()).sum::<usize>() as isize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ca::CaRuntime;
    use crate::dvbca::{Dvbca, DvbcaSettings};
    use ms_ca_drivers::en50221::link::{CA_CI_LINK, CA_CI_MODULE_PRESENT, CA_CI_MODULE_READY};
    use ms_ca_drivers::en50221::{AdapterInfo, CaLink, CaOpener, SlotInfo, SystemClock};
    use ms_config::Options;
    use ms_fakecam::{CamConfig, FakeCam};
    use ms_net::dataplane::{AdapterHandle, Command, DataPlaneConfig, DataPlaneTuner, Event};
    use ms_net::output::{OutputConfig, StreamOutput, UdpTarget};
    use ms_sched::{AdapterConfig, AdapterType, Scheduler};
    use ms_ts::crc32_mpeg2;
    use ms_tuner::{
        DeliverySystem, FileReplayConfig, FileReplayTuner, Pacing, PidSet, SignalStatus, TsBuf,
        TuneParams, Tuner, TunerError,
    };
    use std::collections::VecDeque;
    use std::io;
    use std::net::UdpSocket;
    use std::time::Duration;

    type Cam = Arc<Mutex<FakeCam>>;

    struct SinkWriter;

    impl CiWriter for SinkWriter {
        fn writev(&mut self, iov: &[&[u8]]) -> isize {
            iov.iter().map(|part| part.len()).sum::<usize>() as isize
        }
    }

    /// One PID-1 CAT section: EMM pids 48, 193, 194 and 49.
    const CAT: [u8; 36] = [
        0x01, 0xb0, 0x21, 0xff, 0xff, 0xc5, 0x00, 0x00, 0x09, 0x04, 0x0b, 0x00, 0xe0, 0x30, 0x09,
        0x04, 0x09, 0x3e, 0xe0, 0xc1, 0x09, 0x04, 0x09, 0x40, 0xe0, 0xc2, 0x09, 0x04, 0x18, 0x8a,
        0xe0, 0x31, 0xd9, 0x66, 0x34, 0x3b,
    ];

    #[test]
    fn disable_cat_skips_cat_for_the_listed_adapter_only() {
        let hub = DdciHub::new();
        hub.open_device(1, Box::new(SinkWriter), true);
        hub.open_device(2, Box::new(SinkWriter), false);
        let mut state = hub.lock();
        state.ddci.process_cat(1, &CAT, 1);
        state.ddci.process_cat(2, &CAT, 2);
        let disabled = &state.ddci.devices[&1];
        assert!(!disabled.cat_processed);
        assert!(disabled.emm_pids.is_empty());
        let enabled = &state.ddci.devices[&2];
        assert!(enabled.cat_processed);
        assert_eq!(enabled.emm_pids.len(), 4);
    }

    /// The CAM's CI slot (EN 50221 TPDUs).
    struct SlotLink {
        cam: Cam,
        rx: VecDeque<Vec<u8>>,
    }

    impl CaLink for SlotLink {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(msg) = self.rx.pop_front() else {
                return Err(io::ErrorKind::WouldBlock.into());
            };
            buf[..msg.len()].copy_from_slice(&msg);
            Ok(msg.len())
        }

        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(reply) = self.cam.lock().unwrap().handle_tpdu(buf) {
                self.rx.push_back(reply);
            }
            Ok(buf.len())
        }

        fn reset(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn slot_info(&mut self) -> io::Result<SlotInfo> {
            Ok(SlotInfo {
                kind: CA_CI_LINK,
                flags: CA_CI_MODULE_PRESENT | CA_CI_MODULE_READY,
            })
        }

        fn sleep_ms(&mut self, _: u32) {}
    }

    struct SlotOpener(Cam);

    impl CaOpener for SlotOpener {
        fn open(&mut self, _: &str) -> io::Result<Box<dyn CaLink>> {
            Ok(Box::new(SlotLink {
                cam: Arc::clone(&self.0),
                rx: VecDeque::new(),
            }))
        }

        fn has_ciplus_root_cert(&self) -> bool {
            false
        }
    }

    /// The CAM's TS input (`sec0` write side).
    struct CamWriter(Cam);

    impl CiWriter for CamWriter {
        fn writev(&mut self, iov: &[&[u8]]) -> isize {
            let mut cam = self.0.lock().unwrap();
            iov.iter()
                .map(|part| {
                    cam.write_ts(part);
                    part.len() as isize
                })
                .sum()
        }
    }

    /// The CAM's TS output (`sec0` read side) as the CI adapter's tuner.
    struct CamReader {
        cam: Cam,
        pending: Vec<u8>,
    }

    impl Tuner for CamReader {
        fn tune(&mut self, _: &TuneParams) -> Result<(), TunerError> {
            Ok(())
        }

        fn set_pids(&mut self, _: &PidSet) -> Result<(), TunerError> {
            Ok(())
        }

        fn status(&self) -> SignalStatus {
            SignalStatus::default()
        }

        fn read(&mut self, buf: &mut TsBuf) -> Result<usize, TunerError> {
            let data = self.cam.lock().unwrap().read_ts();
            self.pending.extend_from_slice(&data);
            let used = buf.push_data(&self.pending);
            self.pending.drain(..used);
            Ok(used)
        }
    }

    const SID: u16 = 0x64;
    const PMT_PID: u16 = 0x100;
    const VIDEO_PID: u16 = 0x101;

    fn section_packet(pid: u16, body: &[u8], cc: u8) -> [u8; 188] {
        let mut section = body.to_vec();
        let len = section.len() + 4 - 3;
        section[1] = 0xB0 | (len >> 8) as u8;
        section[2] = len as u8;
        let crc = crc32_mpeg2(&section);
        section.extend_from_slice(&crc.to_be_bytes());
        let mut packet = [0xFF; 188];
        packet[..5].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10 | cc, 0]);
        packet[5..5 + section.len()].copy_from_slice(&section);
        packet
    }

    /// PAT, a PMT with a CA descriptor, and video with the scrambling bits set.
    fn scrambled_mux(path: &std::path::Path) {
        let pat = [0, 0, 0, 0, 1, 0xC1, 0, 0, 0, SID as u8, 0xE1, PMT_PID as u8];
        let pmt = [
            2,
            0,
            0,
            0,
            SID as u8,
            0xC1,
            0,
            0,
            0xE1,
            VIDEO_PID as u8,
            0xF0,
            6, //
            9,
            4,
            0x0B,
            0x00,
            0xE5,
            0x00, //
            2,
            0xE1,
            VIDEO_PID as u8,
            0xF0,
            0,
        ];
        let mut data = Vec::new();
        for cycle in 0..40u8 {
            data.extend_from_slice(&section_packet(0, &pat, cycle & 0xF));
            data.extend_from_slice(&section_packet(PMT_PID, &pmt, cycle & 0xF));
            for i in 0..20u8 {
                let mut packet = [i; 188];
                packet[..4].copy_from_slice(&[
                    0x47,
                    (VIDEO_PID >> 8) as u8,
                    VIDEO_PID as u8,
                    0x90 | (cycle.wrapping_mul(20).wrapping_add(i) & 0xF),
                ]);
                data.extend_from_slice(&packet);
            }
        }
        std::fs::write(path, data).unwrap();
    }

    /// A client RTP socket plus its RTCP neighbour, both kept bound so no other
    /// test can take the port the server sends RTCP to.
    fn udp_pair() -> (UdpSocket, UdpSocket, u16) {
        loop {
            let first = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
            let port = first.local_addr().unwrap().port();
            if port < u16::MAX
                && let Ok(rtcp) = UdpSocket::bind(("127.0.0.1", port + 1))
            {
                return (first, rtcp, port);
            }
        }
    }

    fn free_server_port() -> u16 {
        loop {
            let probe = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
            let port = probe.local_addr().unwrap().port();
            drop(probe);
            if port < u16::MAX && UdpSocket::bind(("127.0.0.1", port + 1)).is_ok() {
                return port;
            }
        }
    }

    /// The server's RTP/RTCP output to `client_port`. Another test can take the
    /// probed pair before it is bound, so a bind collision picks a new pair.
    fn bind_server_output(client_port: u16) -> StreamOutput {
        for _ in 0..50 {
            let target = UdpTarget {
                local: (std::net::Ipv4Addr::LOCALHOST, free_server_port()).into(),
                dest: (std::net::Ipv4Addr::LOCALHOST, client_port).into(),
                ttl: None,
            };
            let config = OutputConfig {
                ssrc: 1,
                seq: 0,
                fifo_size: 1 << 20,
            };
            match StreamOutput::udp(target, config, 0) {
                Ok(output) => return output,
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => continue,
                Err(error) => panic!("binding the server output: {error}"),
            }
        }
        panic!("no free RTP/RTCP port pair after 50 tries");
    }

    // `-c 1:*1` on the DDCI CA: the CAPMT for the CI-side PMT lists the pids DDCI
    // mapped onto the CI adapter, which sync_ddci mirrors into its pid table.
    #[test]
    fn ddci_multiple_pmt_capmt_lists_the_mapped_pids() {
        let opts = ms_config::parse_args(&["-c".to_owned(), "1:*1".to_owned()])
            .into_options()
            .unwrap();
        let run = run_ddci(opts, "multi");
        let streams: Vec<u16> = {
            let cam = run.cam.lock().unwrap();
            let program = cam
                .programs()
                .programs()
                .iter()
                .find(|p| p.number() == SID)
                .expect("the CAM got no CAPMT");
            program.capmt.streams.iter().map(|s| s.pid).collect()
        };
        assert_eq!(streams, [VIDEO_PID], "the mapped video pid is listed");
        assert!(
            run.clear >= 100,
            "only {} descrambled packets came back",
            run.clear
        );
        assert_eq!(run.scrambled_after_clear, 0);
        for handle in run.handles.into_iter().flatten() {
            handle.stop();
        }
    }

    const AUDIO_PID: u16 = 0x102;
    const AUDIO2_PID: u16 = 0x103;

    /// PAT and a scrambled PMT with video and two audio streams, repeated.
    fn three_stream_mux(path: &std::path::Path) {
        let pat = [0, 0, 0, 0, 1, 0xC1, 0, 0, 0, SID as u8, 0xE1, PMT_PID as u8];
        let pmt = [
            2,
            0,
            0,
            0,
            SID as u8,
            0xC1,
            0,
            0,
            0xE1,
            VIDEO_PID as u8,
            0xF0,
            6, //
            9,
            4,
            0x0B,
            0x00,
            0xE5,
            0x00, //
            2,
            0xE1,
            VIDEO_PID as u8,
            0xF0,
            0, //
            3,
            0xE1,
            AUDIO_PID as u8,
            0xF0,
            0, //
            3,
            0xE1,
            AUDIO2_PID as u8,
            0xF0,
            0,
        ];
        let mut data = Vec::new();
        for cycle in 0..200u8 {
            data.extend_from_slice(&section_packet(0, &pat, cycle & 0xF));
            data.extend_from_slice(&section_packet(PMT_PID, &pmt, cycle & 0xF));
        }
        std::fs::write(path, data).unwrap();
    }

    /// Stream PIDs of the CAPMT the fake CAM holds for `SID`.
    fn capmt_pids(cam: &Cam) -> Option<Vec<u16>> {
        let cam = cam.lock().unwrap();
        let program = cam
            .programs()
            .programs()
            .iter()
            .find(|p| p.number() == SID)?;
        Some(program.capmt.streams.iter().map(|s| s.pid).collect())
    }

    // ca.cpp CAPMT_add_PMT: with multiple PMTs per CAPMT (`-c 0:*1`) only the ES
    // pids in the adapter's pid table are listed (`added_only`); a pid added later
    // invalidates the PMT (dvbca_add_pid), so the CAPMT is sent again with it.
    #[test]
    fn ci_slot_capmt_lists_only_requested_pids() {
        let cam: Cam = Arc::new(Mutex::new(FakeCam::new(
            CamConfig::default(),
            Arc::new(ms_fakecam::ManualClock::new(0)),
        )));
        let dir = std::env::temp_dir().join(format!("ms-capmt-req-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let capture = dir.join("mux.ts");
        three_stream_mux(&capture);

        let opts = ms_config::parse_args(&["-c".to_owned(), "0:*1".to_owned()])
            .into_options()
            .unwrap();
        let mut sched = Scheduler::new();
        let mut ca = CaRuntime::new(&opts);
        let dvbca = Dvbca::spawn(
            DvbcaSettings::from_options(&opts),
            Box::new(SlotOpener(Arc::clone(&cam))),
            Arc::new(SystemClock::default()),
        )
        .unwrap();
        ca.attach_dvbca(&mut sched, dvbca);
        let tuner = FileReplayTuner::open(
            &capture,
            FileReplayConfig {
                looping: true,
                pacing: Pacing::FixedBitrate(2_000_000),
            },
        )
        .unwrap();
        let source = AdapterHandle::spawn_with_stages(
            Box::new(tuner),
            DataPlaneConfig::default(),
            None,
            ca.stages(0),
        )
        .unwrap();
        source.send(Command::KeepReading(true));
        sched.add_adapter(
            0,
            AdapterConfig::new(DeliverySystem::DvbS2),
            Box::new(DataPlaneTuner::from_handle(&source)),
        );
        ca.adapter_added(&mut sched, 0);
        ca.dvbca_init_dev(AdapterInfo::dvb(0, 0, 0));
        let handles = vec![Some(source)];

        // The client asks for video and the first audio only.
        for pid in [0, PMT_PID, VIDEO_PID, AUDIO_PID] {
            sched.mark_pid_add(0, 0, i32::from(pid));
        }
        sched.post_tune_adapter(0);
        ca.after_scheduler(&mut sched, &handles);

        let mut pump = |sched: &mut Scheduler, until: &dyn Fn(&[u16]) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                while let Ok(event) = handles[0].as_ref().unwrap().try_recv_event() {
                    if let Event::TablePackets {
                        generation,
                        packets,
                    } = event
                    {
                        ca.on_table_packets(sched, &handles, 0, generation, &packets);
                    }
                }
                ca.tick(sched, &handles);
                if capmt_pids(&cam).is_some_and(|pids| until(&pids)) {
                    return capmt_pids(&cam);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            capmt_pids(&cam)
        };
        let pids = pump(&mut sched, &|pids| !pids.is_empty()).expect("the CAM got no CAPMT");
        assert_eq!(
            pids,
            [VIDEO_PID, AUDIO_PID],
            "the unrequested audio is left out"
        );

        sched.mark_pid_add(0, 0, i32::from(AUDIO2_PID));
        sched.update_adapter_pids(0);
        let pids = pump(&mut sched, &|pids| pids.contains(&AUDIO2_PID)).unwrap();
        assert_eq!(
            pids,
            [VIDEO_PID, AUDIO_PID, AUDIO2_PID],
            "a requested pid is sent again"
        );
        for handle in handles.into_iter().flatten() {
            handle.stop();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Result of [`run_ddci`]: the CAM and the runtime after the loop.
    struct DdciRun {
        cam: Cam,
        sched: Scheduler,
        ca: CaRuntime,
        hub: DdciHub,
        handles: Vec<Option<AdapterHandle>>,
        clear: usize,
        scrambled_after_clear: usize,
    }

    /// A tuner (adapter 0) streaming a scrambled service through DDCI (adapter 1).
    fn run_ddci(opts: Options, tag: &str) -> DdciRun {
        let cam: Cam = Arc::new(Mutex::new(FakeCam::new(
            CamConfig::default(),
            Arc::new(ms_fakecam::ManualClock::new(0)),
        )));
        let dir = std::env::temp_dir().join(format!("ms-ddci-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let capture = dir.join("mux.ts");
        scrambled_mux(&capture);

        let mut sched = Scheduler::new();
        let mut ca = CaRuntime::new(&opts);
        let dvbca = Dvbca::spawn(
            DvbcaSettings::from_options(&opts),
            Box::new(SlotOpener(Arc::clone(&cam))),
            Arc::new(SystemClock::default()),
        )
        .unwrap();
        ca.attach_dvbca(&mut sched, dvbca);
        let hub = DdciHub::new();
        ca.attach_ddci(&mut sched, hub.clone());

        // Adapter 0: the tuner; adapter 1: the DDCI device.
        let tuner = FileReplayTuner::open(
            &capture,
            FileReplayConfig {
                looping: true,
                pacing: Pacing::FixedBitrate(2_000_000),
            },
        )
        .unwrap();
        let config = |id| DataPlaneConfig {
            adapter_id: id,
            ..DataPlaneConfig::default()
        };
        let source =
            AdapterHandle::spawn_with_stages(Box::new(tuner), config(0), None, ca.stages(0))
                .unwrap();
        sched.add_adapter(
            0,
            AdapterConfig::new(DeliverySystem::DvbS2),
            Box::new(DataPlaneTuner::from_handle(&source)),
        );
        ca.adapter_added(&mut sched, 0);

        hub.open_device(1, Box::new(CamWriter(Arc::clone(&cam))), false);
        let reader = CamReader {
            cam: Arc::clone(&cam),
            pending: Vec::new(),
        };
        let ci =
            AdapterHandle::spawn_with_stages(Box::new(reader), config(1), None, ca.ci_stages(1))
                .unwrap();
        ci.send(Command::KeepReading(true));
        sched.add_adapter(
            1,
            AdapterConfig {
                enabled: true,
                adapter_type: AdapterType::Ci,
                ..AdapterConfig::default()
            },
            Box::new(DataPlaneTuner::from_handle(&ci)),
        );
        sched.post_tune_adapter(1);
        ca.adapter_added(&mut sched, 1);
        ca.dvbca_init_dev(AdapterInfo::ci(1, 0, 0));
        let handles = vec![Some(source), Some(ci)];

        // A client stream on the tuner asks for the service.
        for pid in [0, i32::from(PMT_PID), i32::from(VIDEO_PID)] {
            sched.mark_pid_add(0, 0, pid);
        }
        sched.post_tune_adapter(0);
        let (client, _client_rtcp, client_port) = udp_pair();
        client
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let output = bind_server_output(client_port);
        let pids = PidSet::from_pids([0, PMT_PID, VIDEO_PID]);
        handles[0].as_ref().unwrap().start_output(0, output, pids);
        ca.after_scheduler(&mut sched, &handles);

        let mut clear = 0;
        let mut scrambled_after_clear = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut buf = [0u8; 2048];
        while clear < 100 && Instant::now() < deadline {
            for (aid, handle) in handles.iter().enumerate() {
                let handle = handle.as_ref().unwrap();
                while let Ok(event) = handle.try_recv_event() {
                    if let Event::TablePackets {
                        generation,
                        packets,
                    } = event
                    {
                        ca.on_table_packets(&mut sched, &handles, aid, generation, &packets);
                    }
                }
            }
            ca.tick(&mut sched, &handles);
            while let Ok(len) = client.recv(&mut buf) {
                for packet in buf[12..len].chunks(188) {
                    let pid = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
                    if pid != VIDEO_PID {
                        continue;
                    }
                    if packet[3] & 0xC0 == 0 {
                        assert!(packet[5..].iter().all(|b| *b == packet[4]), "payload kept");
                        clear += 1;
                    } else if clear > 0 {
                        scrambled_after_clear += 1;
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        DdciRun {
            cam,
            sched,
            ca,
            hub,
            handles,
            clear,
            scrambled_after_clear,
        }
    }

    #[test]
    fn ddci_cam_descrambles_the_tuner_service() {
        let DdciRun {
            cam,
            mut sched,
            mut ca,
            hub,
            handles,
            clear,
            scrambled_after_clear,
        } = run_ddci(Options::default(), "plain");
        let programs: Vec<u16> = cam
            .lock()
            .unwrap()
            .programs()
            .programs()
            .iter()
            .map(|p| p.number())
            .collect();
        assert!(!programs.is_empty(), "the CAM got no CAPMT");
        assert!(clear >= 100, "only {clear} descrambled packets came back");
        assert_eq!(scrambled_after_clear, 0);
        assert!(cam.lock().unwrap().ts_stats().descrambled > 0);

        // An SDT name arriving after the offer reaches DDCI's copy and the
        // CI-side PMT (ddci_update_pmt_name, ddci.cpp:1020).
        let source = sched.get_all_pmt_for_sid(0, i32::from(SID)).unwrap().id as i32;
        sched.name_pmt_for_sid(0, i32::from(SID), -1, "Test Channel", "Test");
        ca.tick(&mut sched, &handles);
        assert_eq!(
            hub.lock().programs.get(source).unwrap().name,
            "Test Channel"
        );
        let ci_side = sched
            .get_all_pmt_for_sid(1, i32::from(SID))
            .expect("CI-side PMT");
        assert_eq!(ci_side.name, "Test Channel");
        assert_eq!(ci_side.provider, "Test");
        // The CI adapter's descrambler knows the CI-side PMT, so a CW the
        // CAM sends for it (send_cw_to_all_pmts) has a service to land on.
        let ci_pmt = ci_side.id;
        assert!(
            sched.adapter_ca_mask(1) != 0,
            "decrypt runs on the CI adapter"
        );
        assert!(
            ca.descrambler_services(1).contains(&ci_pmt),
            "CI adapter services {:?} lack PMT {ci_pmt}",
            ca.descrambler_services(1)
        );
    }

    // send_cw_to_all_pmts on DDCI: a CI+ key for the CI-side PMT goes to the CI
    // adapter's descrambler, which then decrypts a CAM packet with its IV.
    #[test]
    fn ddci_ciplus_key_reaches_the_ci_adapter_descrambler() {
        use crate::dvbca::Notice;
        use ms_ca_drivers::descramble::aes::Aes128;
        use ms_ca_drivers::en50221::device::CcKeyBytes;

        let DdciRun {
            cam,
            mut sched,
            mut ca,
            hub,
            // The adapters' data-plane threads stop when the handles drop.
            handles: _handles,
            ..
        } = run_ddci(Options::default(), "ciplus-key");
        let ci_pmt = sched
            .get_all_pmt_for_sid(1, i32::from(SID))
            .expect("CI-side PMT")
            .id;
        let ci_generation = sched.pmt(ci_pmt as i32).expect("CI-side PMT").generation;

        // Key routing only: the PMT pid gets an ES claim so packets on it decrypt;
        // ES-pid mapping is covered by ca.rs `ci_adapter_decrypts_before_the_fifo`.
        sched
            .find_pid_mut(1, i32::from(PMT_PID))
            .expect("the CI adapter reads the PMT pid")
            .pmt = ci_pmt as i32;

        // The same path `dvbca_notices` uses for `send_cw_to_all_pmts`.
        const PARITY: u8 = 0;
        let key = [0x42u8; 16];
        let iv = [0xA5u8; 16];
        ca.handle_notice_for_test(
            &mut sched,
            Notice::CcKey {
                pmt_ids: vec![(ci_pmt, ci_generation)],
                parity: PARITY,
                key: CcKeyBytes(key),
                iv: CcKeyBytes(iv),
                expiry_s: 3720,
            },
        );

        // A scrambled PES packet on the PMT pid: not a CAPMT stream, so the CAM
        // hands it to the CI adapter untouched. The PES start lets the
        // descrambler validate the CW.
        let mut plain = vec![0u8, 0, 1];
        plain.extend((3..176u8).map(|i| i ^ 0x5A));
        let mut packet = [0xFFu8; 188];
        packet[0] = 0x47;
        packet[1] = 0x40 | (PMT_PID >> 8) as u8; // payload unit start
        packet[2] = PMT_PID as u8;
        packet[3] = 0x80; // scrambled, even key, no adaptation field
        packet[4..4 + plain.len()].copy_from_slice(&plain);
        Aes128::new(&key).encrypt_cbc(&iv, &mut packet[4..4 + plain.len()]);

        let mut read = hub.lock().ddci.devices[&1].fifo.write_index;
        let mut captured = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let decrypted = loop {
            cam.lock().unwrap().write_ts(&packet);
            std::thread::sleep(Duration::from_millis(20));
            {
                let state = hub.lock();
                let fifo = &state.ddci.devices[&1].fifo;
                let mut bytes = vec![0u8; (fifo.write_index - read) as usize];
                let n = fifo.pop_offset(&mut bytes, &mut read, 0);
                captured.extend_from_slice(&bytes[..n]);
            }
            let pid = |p: &[u8]| (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
            if let Some(p) = captured.as_chunks::<188>().0.iter().copied().find(|p| {
                p[0] == 0x47 && pid(p) == PMT_PID && p[3] & 0xC0 == 0 && p[4..180] == plain[..]
            }) {
                break p.to_vec();
            }
            assert!(
                Instant::now() < deadline,
                "the CI adapter never decrypted the PMT packet"
            );
        };
        assert_eq!(&decrypted[4..180], &plain[..], "the payload is clear again");

        let stats = ca
            .descrambler_stats(1)
            .expect("the CI adapter's descrambler answers");
        let service = stats
            .services
            .iter()
            .find(|service| service.pmt_id == ci_pmt)
            .expect("the CI-side PMT is a descrambler service");
        assert_eq!(service.parity, PARITY as i8);
        assert!(
            service.cw.is_some(),
            "the descrambler stored the forwarded CwWithIv"
        );
        assert!(
            service.last_decrypt_ok > 0,
            "the descrambler decrypted with it"
        );
    }
}

#[cfg(test)]
mod growth_tests {
    use super::*;
    use ms_ca_drivers::ddci::{pid_from_ts, set_pid_ts};

    /// The CI side: records what the stage writes, for the CAM to send back later.
    struct Loopback(Arc<Mutex<Vec<u8>>>);

    impl CiWriter for Loopback {
        fn writev(&mut self, iov: &[&[u8]]) -> isize {
            let mut sent = self.0.lock().unwrap();
            for part in iov {
                sent.extend_from_slice(part);
            }
            iov.iter().map(|part| part.len()).sum::<usize>() as isize
        }
    }

    // ddci.cpp:1105: CAM output may grow the batch up to the adapter buffer, so
    // a stream fully routed through the CAM loses nothing and builds no backlog.
    #[test]
    fn cam_output_grows_the_batch_instead_of_backing_up() {
        const BATCH: usize = 50;
        const BATCHES: usize = 200;
        let hub = DdciHub::new();
        let sent = Arc::new(Mutex::new(Vec::new()));
        hub.open_device(1, Box::new(Loopback(Arc::clone(&sent))), false);
        let mut stage = DdciStage::new(hub.clone(), 0);
        hub.lock().ddci.add_pid_mapping_table(0, 1000, 0, 1, false);
        let mut delivered = 0;
        for _ in 0..BATCHES {
            // The CAM returns the previous batch's packets, PSI and null tail excluded.
            let echoed: Vec<u8> = std::mem::take(&mut *sent.lock().unwrap())
                .chunks(188)
                .filter(|p| pid_from_ts(p) == 1000)
                .flatten()
                .copied()
                .collect();
            hub.lock().ddci.push_from_cam(1, &echoed);
            let mut batch = vec![0u8; BATCH * 188];
            for p in batch.chunks_mut(188) {
                p[0] = 0x47;
                p[3] = 0x10;
                set_pid_ts(p, 1000);
            }
            stage.process_buf(&mut batch, 2000 * 188);
            hub.flush_writers();
            assert_eq!(batch.len() % 188, 0);
            delivered += batch.chunks(188).filter(|p| pid_from_ts(p) == 1000).count();
        }
        let state = hub.lock();
        let d = &state.ddci.devices[&1];
        assert_eq!(
            d.fifo.write_index - d.read_index[0],
            0,
            "CAM output left in the FIFO"
        );
        // Startup batch 0 (`write_index` 0 -> N) is delivered too; only the last batch is at the CAM.
        assert_eq!(delivered, BATCH * (BATCHES - 1));
    }

    #[test]
    fn first_cam_output_batch_after_startup_is_not_discarded() {
        let hub = DdciHub::new();
        hub.open_device(
            1,
            Box::new(Loopback(Arc::new(Mutex::new(Vec::new())))),
            true,
        );
        let mut stage = DdciStage::new(hub.clone(), 0);
        hub.lock().ddci.devices.get_mut(&1).unwrap().enabled = true;
        hub.lock().ddci.add_pid_mapping_table(0, 1000, 1, 1, false);

        // First input batch warms `read_index_init` at `write_index == 0`; CAM reply starts at 0.
        let mut tx = vec![0xFFu8; 188];
        tx[0] = 0x47;
        tx[3] = 0x10;
        set_pid_ts(&mut tx, 1000);
        stage.process_buf(&mut tx, 16 * 188);

        let mut cam_reply = vec![0x5Au8; 188];
        cam_reply[0] = 0x47;
        cam_reply[3] = 0x10;
        set_pid_ts(&mut cam_reply, 1000);
        hub.lock().ddci.push_from_cam(1, &cam_reply);

        let mut next = vec![0x11u8; 188];
        next[0] = 0x47;
        next[3] = 0x10;
        set_pid_ts(&mut next, 500);
        stage.process_buf(&mut next, 16 * 188);
        assert!(
            next.chunks(188).any(|p| p == cam_reply.as_slice()),
            "startup CAM batch at write_index 0..188 must reach adapter buffer"
        );
    }

    #[test]
    fn unmap_then_remap_does_not_replay_old_cam_packets_and_grows_without_nulls() {
        let hub = DdciHub::new();
        hub.open_device(
            1,
            Box::new(Loopback(Arc::new(Mutex::new(Vec::new())))),
            true,
        );
        let mut stage = DdciStage::new(hub.clone(), 0);
        hub.lock().ddci.devices.get_mut(&1).unwrap().enabled = true;

        // Map pid 1000 on adapter 0 -> device 1, seed read_index, and push stale CAM packet (marker 0xAA).
        let ddci_pid = hub.lock().ddci.add_pid_mapping_table(0, 1000, 7, 1, false) as u16;
        let mut seed_batch = vec![0u8; 188];
        seed_batch[0] = 0x47;
        seed_batch[3] = 0x10;
        set_pid_ts(&mut seed_batch, 1000);
        stage.process_buf(&mut seed_batch, 4 * 188);

        let mut stale = vec![0xAAu8; 188];
        stale[0] = 0x47;
        stale[3] = 0x11;
        set_pid_ts(&mut stale, ddci_pid);
        hub.lock().ddci.push_from_cam(1, &stale);

        // Unmap adapter 0 completely, then run an unmapped batch: `process_ts` must still reset `read_index`.
        {
            let mut state = hub.lock();
            state.ddci.devices.get_mut(&1).unwrap().mapping.clear();
        }
        let mut fta = vec![0x11u8; 188];
        fta[0] = 0x47;
        fta[3] = 0x10;
        set_pid_ts(&mut fta, 500);
        let fta_cap = 16 * 188;
        fta.reserve_exact(188);
        stage.process_buf(&mut fta, fta_cap);
        assert_eq!(
            fta.len(),
            188,
            "unmapped batch does not append stale CAM data"
        );
        assert_eq!(
            hub.lock().ddci.devices[&1].read_index[0],
            0,
            "process_ts reset read_index on unmap"
        );

        // Remap pid 1000: first batch with NO null packets seeds read_index without replaying `stale`.
        let ddci_pid = hub.lock().ddci.add_pid_mapping_table(0, 1000, 8, 1, false) as u16;
        let mut first = vec![0x22u8; 188];
        first[0] = 0x47;
        first[3] = 0x10;
        set_pid_ts(&mut first, 1000);
        stage.process_buf(&mut first, 8 * 188);
        assert!(
            !first.chunks(188).any(|p| p[4] == 0xAA),
            "stale packet from before unmap was not replayed"
        );

        // Push fresh CAM packet (marker 0xBB) and feed a batch with zero null slots: output grows past rlen.
        let mut fresh = vec![0xBBu8; 188];
        fresh[0] = 0x47;
        fresh[3] = 0x12;
        set_pid_ts(&mut fresh, ddci_pid);
        hub.lock().ddci.push_from_cam(1, &fresh);

        let mut no_nulls = vec![0x33u8; 188];
        no_nulls[0] = 0x47;
        no_nulls[3] = 0x10;
        set_pid_ts(&mut no_nulls, 500);
        stage.process_buf(&mut no_nulls, 8 * 188);
        assert_eq!(
            no_nulls.len(),
            2 * 188,
            "CAM output appended past rlen even with no null packets"
        );
        assert_eq!(pid_from_ts(&no_nulls[188..376]), 1000);
        assert_eq!(no_nulls[188 + 4], 0xBB);
    }

    #[cfg(all(feature = "linux-dvb", target_os = "linux"))]
    #[test]
    fn ddci_reader_keeps_reading_across_cam_reset_and_backs_off_on_pollhup() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        use std::time::{Duration, Instant};

        use ms_net::dataplane::{AdapterHandle, Command, DataPlaneConfig};
        use ms_tuner::{Tuner, WaitReadable};

        let (rx_sock, mut writer_sock) = UnixStream::pair().unwrap();
        rx_sock.set_nonblocking(true).unwrap();
        let reader_file = std::fs::File::from(OwnedFd::from(rx_sock));

        let hub = DdciHub::new();
        hub.open_device(
            1,
            Box::new(Loopback(Arc::new(Mutex::new(Vec::new())))),
            true,
        );
        let stage = Box::new(DdciCapture::new(hub.clone(), 1));
        let handle = AdapterHandle::spawn_with_stages(
            Box::new(super::linux::DdciReader::new(reader_file)),
            DataPlaneConfig::default(),
            None,
            vec![stage],
        )
        .expect("spawn ddci reader");
        handle.send(Command::KeepReading(true));

        let mut pkt = [0x47u8; 188];
        pkt[1] = 0x01;
        pkt[2] = 0x00;
        pkt[3] = 0x10;
        std::io::Write::write_all(&mut writer_sock, &pkt).unwrap();

        let deadline = Instant::now() + Duration::from_millis(250);
        while hub.lock().ddci.devices[&1].fifo.write_index < 188 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(hub.lock().ddci.devices[&1].fifo.write_index, 188);

        // Simulate CAM teardown + re-init without resending KeepReading: reader still captures packets.
        hub.lock().ddci.devices.get_mut(&1).unwrap().clear_slots();
        std::io::Write::write_all(&mut writer_sock, &pkt).unwrap();
        let deadline = Instant::now() + Duration::from_millis(250);
        while hub.lock().ddci.devices[&1].fifo.write_index < 376 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            hub.lock().ddci.devices[&1].fifo.write_index,
            376,
            "reading continues after CAM reset without toggling KeepReading"
        );
        drop(handle);
        drop(writer_sock);

        // Closed pipe writer causes immediate POLLHUP (`ErrOrHup`) and backs off on `DdciReader`.
        let (rx_pipe, tx_pipe) = std::io::pipe().unwrap();
        drop(tx_pipe);
        let mut reader = super::linux::DdciReader::new(std::fs::File::from(OwnedFd::from(rx_pipe)));
        assert_eq!(
            reader.wait_readable(Duration::from_millis(20)),
            WaitReadable::ErrOrHup
        );

        let (rx_hup, tx_hup) = std::io::pipe().unwrap();
        drop(tx_hup);
        let polls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let hup_reader = super::linux::DdciReader::with_poll_counter(
            std::fs::File::from(OwnedFd::from(rx_hup)),
            Arc::clone(&polls),
        );
        let hup_handle = AdapterHandle::spawn_with_stages(
            Box::new(hup_reader),
            DataPlaneConfig::default(),
            None,
            vec![Box::new(DdciCapture::new(hub.clone(), 1))],
        )
        .expect("spawn hup reader");
        hup_handle.send(Command::KeepReading(true));
        std::thread::sleep(Duration::from_millis(55));
        drop(hup_handle);
        let poll_cnt = polls.load(std::sync::atomic::Ordering::Relaxed);
        assert!(poll_cnt >= 2, "DdciReader polled closed pipe ({poll_cnt})");
        assert!(
            poll_cnt <= 25,
            "DdciReader backed off on persistent POLLHUP ({poll_cnt} polls in 55 ms)"
        );
    }

    #[test]
    fn unmapped_stage_skips_stalled_ci_writer_and_hub_is_free_during_writev() {
        use std::sync::Condvar;
        use std::time::Duration;

        struct BlockingWriter {
            entered: Arc<(Mutex<bool>, Condvar)>,
            release: Arc<(Mutex<bool>, Condvar)>,
            writes: usize,
        }
        impl CiWriter for BlockingWriter {
            fn writev(&mut self, iov: &[&[u8]]) -> isize {
                {
                    let (lock, cvar) = &*self.entered;
                    *lock.lock().unwrap() = true;
                    cvar.notify_all();
                }
                let (lock, cvar) = &*self.release;
                let mut go = lock.lock().unwrap();
                while !*go {
                    let (guard, wait) = cvar.wait_timeout(go, Duration::from_secs(3)).unwrap();
                    go = guard;
                    if wait.timed_out() {
                        break;
                    }
                }
                self.writes += 1;
                iov.iter().map(|s| s.len() as isize).sum()
            }
        }

        let hub = DdciHub::new();
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        hub.open_device(
            1,
            Box::new(BlockingWriter {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                writes: 0,
            }),
            false,
        );
        // Map adapter 0 PID 0x100 onto CI 1, leaving adapter 2 completely unmapped.
        let _ddci_pid = hub.lock().ddci.add_pid_mapping_table(0, 0x100, 1, 1, false);
        assert!(hub.is_mapped_adapter(0));
        assert!(!hub.is_mapped_adapter(2));

        let mut mapped = DdciStage::new(hub.clone(), 0);
        let mut unmapped = DdciStage::new(hub.clone(), 2);

        let worker = std::thread::spawn(move || {
            let mut pkt = vec![0xFFu8; 188];
            pkt[0] = 0x47;
            pkt[1] = 0x01;
            pkt[2] = 0x00;
            pkt[3] = 0x10;
            mapped.process_buf(&mut pkt, 188 * 4);
        });

        // Wait until mapped adapter enters CiWriter::writev on CI 1.
        {
            let (lock, cvar) = &*entered;
            let mut inside = lock.lock().unwrap();
            while !*inside {
                let (guard, wait) = cvar.wait_timeout(inside, Duration::from_secs(2)).unwrap();
                inside = guard;
                assert!(!wait.timed_out(), "writev did not start");
            }
        }

        // Hub lock is free while CI 1 writev blocks, and unmapped adapter 2 does not stall.
        let t0 = Instant::now();
        {
            let _hub = hub.lock();
        }
        let mut unmapped_pkt = vec![0x47u8; 188];
        unmapped.process_buf(&mut unmapped_pkt, 188 * 4);
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "hub or unmapped stage blocked on stalled CI writer: {:?}",
            t0.elapsed()
        );

        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
        worker.join().unwrap();
    }

    #[test]
    fn ci_writer_coalesces_small_batches_and_emits_single_idle_edge_null() {
        type RecordedWrites = Arc<Mutex<Vec<(usize, Vec<u8>)>>>;
        struct RecordingWriter {
            calls: RecordedWrites,
        }
        impl CiWriter for RecordingWriter {
            fn writev(&mut self, iov: &[&[u8]]) -> isize {
                let mut flat = Vec::new();
                for part in iov {
                    flat.extend_from_slice(part);
                }
                let n = flat.len();
                self.calls.lock().unwrap().push((iov.len(), flat));
                n as isize
            }
        }

        let hub = DdciHub::new();
        let calls: RecordedWrites = Arc::new(Mutex::new(Vec::new()));
        hub.open_device_with_coalesce(
            1,
            Box::new(RecordingWriter {
                calls: Arc::clone(&calls),
            }),
            true,
            Duration::from_millis(25),
        );
        let ddci_pid = hub.lock().ddci.add_pid_mapping_table(0, 1000, 1, 1, false) as u16;
        let mut stage = DdciStage::new(hub.clone(), 0);

        // Push 5 tiny 4-packet batches (20 packets < 32-packet quantum) back-to-back.
        for batch_idx in 0..5u8 {
            let mut batch = vec![batch_idx; 4 * 188];
            for (k, pkt) in batch.as_chunks_mut::<188>().0.iter_mut().enumerate() {
                pkt[0] = 0x47;
                pkt[3] = 0x10 | (k as u8);
                set_pid_ts(pkt, 1000);
            }
            stage.process_buf(&mut batch, 8 * 188);
        }
        hub.flush_writers();

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1, "5 small batches coalesce into 1 write");
        assert_eq!(recorded[0].0, 1, "written as one contiguous slice");
        let (pkts, rem) = recorded[0].1.as_chunks::<188>();
        assert!(rem.is_empty());
        assert_eq!(pkts.len(), 21, "20 real packets + 1 idle-edge null packet");
        assert!(
            pkts[..20].iter().all(|p| pid_from_ts(p) == ddci_pid),
            "zero intermediate null packets before the idle edge"
        );
        assert_eq!(pid_from_ts(&pkts[20]), 0x1FFF);
        assert_eq!(pkts[20][3], 0x10);
        let stats = hub.writer_stats(1);
        assert_eq!(stats.writes, 1);
        assert_eq!(stats.null_flushes, 1);
        assert_eq!(stats.payload_bytes, 20 * 188);
        assert_eq!(stats.dropped_batches, 0);
    }

    #[test]
    fn ci_writer_emits_zero_intermediate_nulls_across_chained_chunks() {
        struct GatedRecorder {
            gate_first: bool,
            entered: Arc<(Mutex<bool>, Condvar)>,
            release: Arc<(Mutex<bool>, Condvar)>,
            calls: Arc<Mutex<Vec<Vec<u8>>>>,
        }
        impl CiWriter for GatedRecorder {
            fn writev(&mut self, iov: &[&[u8]]) -> isize {
                assert_eq!(iov.len(), 1, "contiguous single-slice write");
                let data = iov[0].to_vec();
                self.calls.lock().unwrap().push(data.clone());
                if self.gate_first {
                    self.gate_first = false;
                    let (lock, cvar) = &*self.entered;
                    *lock.lock().unwrap() = true;
                    cvar.notify_all();
                    let (lock, cvar) = &*self.release;
                    let mut go = lock.lock().unwrap();
                    while !*go {
                        let (guard, wait) = cvar.wait_timeout(go, Duration::from_secs(3)).unwrap();
                        go = guard;
                        if wait.timed_out() {
                            break;
                        }
                    }
                }
                data.len() as isize
            }
        }

        let hub = DdciHub::new();
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        hub.open_device_with_coalesce(
            1,
            Box::new(GatedRecorder {
                gate_first: true,
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                calls: Arc::clone(&calls),
            }),
            true,
            Duration::ZERO,
        );
        let ddci_pid = hub.lock().ddci.add_pid_mapping_table(0, 1000, 1, 1, false) as u16;
        let mut stage = DdciStage::new(hub.clone(), 0);

        let make_batch = |pkts: usize| -> Vec<u8> {
            let mut batch = vec![0xAAu8; pkts * 188];
            for pkt in batch.as_chunks_mut::<188>().0 {
                pkt[0] = 0x47;
                pkt[3] = 0x10;
                set_pid_ts(pkt, 1000);
            }
            batch
        };

        // Sentinel batch holds the writer open so subsequent batches queue up behind it.
        let mut sentinel = make_batch(1);
        stage.process_buf(&mut sentinel, 4 * 188);
        {
            let (lock, cvar) = &*entered;
            let mut inside = lock.lock().unwrap();
            while !*inside {
                let (guard, wait) = cvar.wait_timeout(inside, Duration::from_secs(2)).unwrap();
                inside = guard;
                assert!(!wait.timed_out(), "sentinel writev did not start");
            }
        }

        // Enqueue 300 packets (100 * 3 > 256-packet MAX_WRITE_CHUNK_BYTES) while writer is busy.
        for _ in 0..3 {
            let mut b = make_batch(100);
            stage.process_buf(&mut b, 128 * 188);
        }

        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        hub.flush_writers();

        let recorded = calls.lock().unwrap();
        // Call 0: sentinel (1 + 1 null); Call 1: 200 real pkts (0 nulls, queue non-empty); Call 2: 100 + 1 null.
        assert_eq!(recorded.len(), 3, "sentinel + 2 chained chunks");
        let (chunk1, rem1) = recorded[1].as_chunks::<188>();
        assert!(rem1.is_empty());
        assert_eq!(
            chunk1.len(),
            200,
            "first chained chunk fits 200 <= 256 pkts"
        );
        assert!(
            chunk1.iter().all(|p| pid_from_ts(p) == ddci_pid),
            "zero null packets emitted while queue remained non-empty"
        );
        let (chunk2, rem2) = recorded[2].as_chunks::<188>();
        assert!(rem2.is_empty());
        assert_eq!(
            chunk2.len(),
            101,
            "final chunk emits 100 real + 1 idle-edge null"
        );
        assert!(chunk2[..100].iter().all(|p| pid_from_ts(p) == ddci_pid));
        assert_eq!(pid_from_ts(&chunk2[100]), 0x1FFF);
        let stats = hub.writer_stats(1);
        assert_eq!(stats.writes, 3);
        assert_eq!(stats.null_flushes, 2);
    }

    #[test]
    fn ci_writer_retries_eagain_and_partial_writes_without_dropping_packets() {
        struct FlakyWriter {
            step: usize,
            errno: i32,
            received: Arc<Mutex<Vec<u8>>>,
        }
        impl CiWriter for FlakyWriter {
            fn writev(&mut self, iov: &[&[u8]]) -> isize {
                assert_eq!(iov.len(), 1);
                let buf = iov[0];
                self.step += 1;
                match self.step {
                    1 | 2 => {
                        self.errno = libc::EAGAIN;
                        -1
                    }
                    3 => {
                        let half = (buf.len() / 2).max(1);
                        self.received
                            .lock()
                            .unwrap()
                            .extend_from_slice(&buf[..half]);
                        self.errno = 0;
                        half as isize
                    }
                    4 => {
                        self.errno = libc::EAGAIN;
                        -1
                    }
                    _ => {
                        self.received.lock().unwrap().extend_from_slice(buf);
                        self.errno = 0;
                        buf.len() as isize
                    }
                }
            }

            fn last_errno(&self) -> i32 {
                self.errno
            }

            fn last_error(&self) -> &str {
                "Resource temporarily unavailable"
            }
        }

        let hub = DdciHub::new();
        let received = Arc::new(Mutex::new(Vec::new()));
        hub.open_device_with_coalesce(
            1,
            Box::new(FlakyWriter {
                step: 0,
                errno: 0,
                received: Arc::clone(&received),
            }),
            true,
            Duration::ZERO,
        );
        let ddci_pid = hub.lock().ddci.add_pid_mapping_table(0, 1000, 1, 1, false) as u16;
        let mut stage = DdciStage::new(hub.clone(), 0);

        let mut batch = vec![0u8; 8 * 188];
        for (i, pkt) in batch.as_chunks_mut::<188>().0.iter_mut().enumerate() {
            pkt[0] = 0x47;
            pkt[3] = 0x10 | (i as u8);
            pkt[4] = i as u8;
            set_pid_ts(pkt, 1000);
        }
        stage.process_buf(&mut batch, 16 * 188);
        hub.flush_writers();

        let got = received.lock().unwrap();
        assert_eq!(
            got.len(),
            9 * 188,
            "all 8 real packets + 1 idle-edge null delivered"
        );
        for (i, pkt) in got[..8 * 188].as_chunks::<188>().0.iter().enumerate() {
            assert_eq!(pid_from_ts(pkt), ddci_pid);
            assert_eq!(pkt[4], i as u8, "packet {i} intact across partial write");
        }
        assert_eq!(pid_from_ts(&got[8 * 188..]), 0x1FFF);
    }

    #[test]
    fn ci_writer_bounds_queue_and_keeps_mapped_tuner_nonblocking_while_stalled() {
        struct StalledWriter {
            entered: Arc<(Mutex<bool>, Condvar)>,
            release: Arc<(Mutex<bool>, Condvar)>,
            received_bytes: Arc<Mutex<usize>>,
        }
        impl CiWriter for StalledWriter {
            fn writev(&mut self, iov: &[&[u8]]) -> isize {
                {
                    let (lock, cvar) = &*self.entered;
                    let mut inside = lock.lock().unwrap();
                    if !*inside {
                        *inside = true;
                        cvar.notify_all();
                    }
                }
                let (lock, cvar) = &*self.release;
                let mut go = lock.lock().unwrap();
                while !*go {
                    let (guard, wait) = cvar.wait_timeout(go, Duration::from_secs(3)).unwrap();
                    go = guard;
                    if wait.timed_out() {
                        break;
                    }
                }
                let n: usize = iov.iter().map(|p| p.len()).sum();
                assert_eq!(n % 188, 0, "eviction preserves 188-byte packet framing");
                *self.received_bytes.lock().unwrap() += n;
                n as isize
            }
        }

        let hub = DdciHub::new();
        let entered = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let received_bytes = Arc::new(Mutex::new(0usize));
        hub.open_device_with_coalesce(
            1,
            Box::new(StalledWriter {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                received_bytes: Arc::clone(&received_bytes),
            }),
            true,
            Duration::ZERO,
        );
        let _ddci_pid = hub.lock().ddci.add_pid_mapping_table(0, 1000, 1, 1, false);
        let mut mapped = DdciStage::new(hub.clone(), 0);

        let mut first = vec![0x11u8; 188];
        first[0] = 0x47;
        first[3] = 0x10;
        set_pid_ts(&mut first, 1000);
        mapped.process_buf(&mut first, 4 * 188);

        {
            let (lock, cvar) = &*entered;
            let mut inside = lock.lock().unwrap();
            while !*inside {
                let (guard, wait) = cvar.wait_timeout(inside, Duration::from_secs(2)).unwrap();
                inside = guard;
                assert!(!wait.timed_out(), "writer did not stall");
            }
        }

        // Push > 1 MiB through the MAPPED tuner stage while CI writev is blocked: must stay non-blocking & capped.
        let t0 = Instant::now();
        for _ in 0..40 {
            let mut batch = vec![0x22u8; 200 * 188];
            for pkt in batch.as_chunks_mut::<188>().0 {
                pkt[0] = 0x47;
                pkt[3] = 0x10;
                set_pid_ts(pkt, 1000);
            }
            mapped.process_buf(&mut batch, 256 * 188);
        }
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "mapped tuner stage stalled on blocked CI writer: {:?}",
            t0.elapsed()
        );
        let stats = hub.writer_stats(1);
        assert!(
            stats.queued_bytes <= MAX_CI_QUEUE_BYTES,
            "queue exceeded cap: {}",
            stats.queued_bytes
        );
        assert!(stats.dropped_batches > 0, "oldest batches evicted at cap");

        {
            let (lock, cvar) = &*release;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        hub.flush_writers();
        assert!(*received_bytes.lock().unwrap() > 0);
    }

    #[test]
    fn write_chunk_loopback_backs_off_on_eagain_and_resumes() {
        struct EagainWriter {
            eagains_left: usize,
            calls: usize,
            received: Vec<u8>,
        }
        impl CiWriter for EagainWriter {
            fn writev(&mut self, iov: &[&[u8]]) -> isize {
                self.calls += 1;
                if self.eagains_left > 0 {
                    self.eagains_left -= 1;
                    return -1;
                }
                let slice = iov[0];
                let take = slice.len().min(188);
                self.received.extend_from_slice(&slice[..take]);
                take as isize
            }

            fn last_errno(&self) -> i32 {
                libc::EAGAIN
            }
        }

        let shared = Arc::new(CiWriteShared::new());
        let mut writer = EagainWriter {
            eagains_left: 6,
            calls: 0,
            received: Vec::new(),
        };
        let payload = vec![0x47u8; 2 * 188];
        let t0 = Instant::now();
        write_chunk_loopback(&mut writer, 1, &payload, &shared);
        // 100 + 200 + 400 + 800 + 1600 + 2000 us = 5.1 ms minimum backoff.
        assert!(t0.elapsed() >= Duration::from_millis(4));
        assert_eq!(writer.calls, 8);
        assert_eq!(writer.received, payload);
    }

    #[cfg(all(feature = "linux-dvb", target_os = "linux"))]
    #[test]
    fn ddci_reader_carries_partial_packets_across_reads() {
        use ms_tuner::{TsBuf, Tuner};
        use std::fs::File;
        use std::io::Write;
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;

        let (mut tx, rx) = UnixStream::pair().unwrap();
        rx.set_nonblocking(true).unwrap();
        let mut reader = linux::DdciReader::new(File::from(OwnedFd::from(rx)));

        let mut pkt = [0x5Au8; 188];
        pkt[0] = 0x47;
        tx.write_all(&pkt[..100]).unwrap();
        let mut buf = TsBuf::with_packets(2);
        assert_eq!(reader.read(&mut buf).unwrap(), 0);

        tx.write_all(&pkt[100..]).unwrap();
        assert_eq!(reader.read(&mut buf).unwrap(), 188);
        assert_eq!(buf.as_bytes(), &pkt[..]);

        // Unaligned junk + partial tail resets on tune() and resyncs to 0x47.
        tx.write_all(&pkt[..40]).unwrap();
        buf.clear();
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
        reader.tune(&ms_tuner::TuneParams::default()).unwrap();
        let mut junk_then_pkt = vec![0xAAu8; 5];
        junk_then_pkt.extend_from_slice(&pkt);
        tx.write_all(&junk_then_pkt).unwrap();
        assert_eq!(reader.read(&mut buf).unwrap(), 188);
        assert_eq!(buf.as_bytes(), &pkt[..]);
    }
}
