//! Per-adapter data plane: one thread reads a tuner, batches like `read_dmx` and
//! routes packets by PID to its outputs. It is driven only by messages.

use crate::bandwidth::Bandwidth;
use crate::describe::{DescribeInput, describe_adapter};
use crate::handler::{StreamId, StreamType};
use crate::output::{OutputStats, STREAM_TIMER_MS, StreamOutput};
use crate::rtp::DVB_FRAME;
use ms_sched::{AdapterTuner, TuneError};
use ms_ts::TsStage;
use ms_tuner::{PID_ALL, PidSet, SignalStatus, TsBuf, TuneParams, Tuner, TunerError, WaitReadable};
use std::collections::BTreeMap;
use std::io;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

/// Rust-side thread ids for the C++ `tid` in `select_and_execute` messages.
/// `AtomicUsize` rather than `AtomicU64`, which 32-bit MIPS lacks.
static NEXT_THREAD_ID: AtomicUsize = AtomicUsize::new(0);

/// Adapter buffer size (`ADAPTER_BUFFER`, `-B` default).
pub const ADAPTER_BUFFER: usize = 2000 * DVB_FRAME;
/// Longest wait before a batch is forced out (the PCR interval).
pub const FORCE_SEND_MS: i64 = 40;
/// Time after a tune during which data is dropped until a new PAT appears
/// (`read_dmx`, stream.cpp:1223-1244).
pub const NEW_TRANSPONDER_WINDOW_MS: i64 = 200;
/// Minimum interval between continuity-error reports to the control plane.
const CC_REPORT_MS: i64 = 1000;
/// Signal change that triggers a `signal` event (5% of the 0..255 range).
const DIAG_SIGNAL_STEP: u16 = 13;
/// Minimum interval between `signal` events for one adapter.
const DIAG_SIGNAL_PERIOD_MS: i64 = 10_000;
/// Period of the `diag-log` idle PID snapshot while an adapter has no streams.
#[cfg(feature = "diag-log")]
const IDLE_PID_LOG_MS: i64 = 60_000;
/// DVB frontend status bit the tuner abstraction can report.
const DIAG_FE_HAS_LOCK: i64 = 0x10;
/// Minimum interval between `Event::Signal` reports for one adapter.
const SIGNAL_REPORT_MS: i64 = 1000;
/// Command poll interval while the tuner has no data.
const IDLE_POLL: Duration = Duration::from_millis(5);
/// Upper bound on active DVB partial-read pacing (ms); matches `udp_threshold` + 1 ms.
const ACTIVE_PACE_MAX_MS: i64 = 26;
/// Window after a tune or PID/filter change where `TablePackets` wakes `main` immediately.
const FAST_TABLE_WAKE_MS: i64 = 3_000;
/// Command wait for completely idle DVB adapters (no outputs, no `keep_reading`).
const IDLE_ADAPTER_POLL: Duration = Duration::from_millis(1000);
/// `poll(2)` cap for idle `keep_reading` adapters (e.g. empty CI slot); wakes on `WakeFd`.
const IDLE_CI_WAIT_MS: i64 = 1000;
/// Minimum interval between process-wide bandwidth counter folds (ms).
const BW_SYNC_MS: i64 = 200;
/// Null-packet PID skipped by `check_cc` (stream.cpp:905).
const PID_NULL: u16 = 8191;
/// Upper bound the control plane waits for a tune result.
///
/// C++ tunes synchronously in the request path, so SETUP/PLAY cannot answer
/// before the frontend ioctls finish. The bound only guards against a wedged
/// adapter thread: expiry is reported as a hardware failure (`-500`).
pub const TUNE_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound `AdapterHandle::query` waits before falling back to cached stats.
pub const QUERY_REPLY_TIMEOUT: Duration = Duration::from_millis(50);
/// Upper bound `AdapterHandle::shutdown` waits before detaching a wedged thread.
pub const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Cap on queued control commands per adapter so a wedged thread cannot OOM.
const MAX_PENDING_COMMANDS: usize = 4096;
/// Cap on unread `Event::TablePackets` batches per adapter.
const MAX_PENDING_TABLE_BATCHES: usize = 64;

/// Locks shared state; a `Mutex` because 32-bit MIPS lacks `AtomicU64`.
fn lock_counter<T>(counter: &Mutex<T>) -> MutexGuard<'_, T> {
    counter.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Host-adapter RF lock and continuity counters sampled non-destructively by `CaRuntime`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputHealthSnapshot {
    /// Latest post-tune frontend lock state; `None` before the first poll after tune/standby.
    pub current_locked: Option<bool>,
    /// Increments on every tune, idle standby, or transition to an unlocked frontend reading.
    pub unlock_seq: u64,
    /// Monotonic continuity-error total (`ContinuityCounter::errors`).
    pub cc_errors: u64,
}

/// Atomically increments `a` if strictly below `cap`.
fn atomic_inc_below(a: &AtomicUsize, cap: usize) -> bool {
    let mut cur = a.load(Ordering::SeqCst);
    loop {
        if cur >= cap {
            return false;
        }
        match a.compare_exchange_weak(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

/// Atomically decrements `a` saturating at zero.
fn atomic_dec_sat(a: &AtomicUsize) {
    let mut cur = a.load(Ordering::Relaxed);
    while cur > 0 {
        match a.compare_exchange_weak(cur, cur - 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

/// Clamps a threshold to `1..200` ms, with 200 for out-of-range values.
pub fn clamp_threshold(threshold: i32) -> i64 {
    if threshold <= 0 || threshold >= 200 {
        200
    } else {
        i64::from(threshold)
    }
}

/// Port of `adapter_update_threshold`; `any_live_udp` covers every stream, not one adapter.
pub fn adapter_threshold(
    udp_threshold: i32,
    tcp_threshold: i32,
    sid_cnt: usize,
    master_type: Option<StreamType>,
    any_live_udp: bool,
) -> i64 {
    let mut threshold = udp_threshold;
    if sid_cnt == 1 && master_type.is_some() {
        if matches!(master_type, Some(StreamType::RtspTcp | StreamType::Http)) {
            threshold = tcp_threshold;
        }
    } else if sid_cnt > 0 && !any_live_udp {
        threshold = tcp_threshold;
    }
    clamp_threshold(threshold)
}

/// Data-plane settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataPlaneConfig {
    /// Adapter index used in descriptions (`aid`).
    pub adapter_id: i32,
    /// Adapter buffer in bytes (`opts.adapter_buffer`).
    pub adapter_buffer: usize,
    /// Initial send threshold in ms (`ad->threshold`).
    pub threshold_ms: i64,
    /// `-k`: a `pids=all` output never opens pid 8192 on the tuner.
    pub emulate_pids_all: bool,
}

impl Default for DataPlaneConfig {
    fn default() -> Self {
        Self {
            adapter_id: 0,
            adapter_buffer: ADAPTER_BUFFER,
            threshold_ms: clamp_threshold(25),
            emulate_pids_all: false,
        }
    }
}

/// Finds the start of the first PAT carrying a transponder id other than
/// `wait_transponder_id`, updating the remembered id (`check_new_transponder`,
/// stream.cpp:864-889). Returns the offset of that PAT in `data`, if any.
pub fn check_new_transponder(data: &[u8], wait_transponder_id: &mut i32) -> Option<usize> {
    check_new_transponder_elapsed(data, wait_transponder_id, 0)
}

/// [`check_new_transponder`] with the time since the tune for the C++ logs
/// (stream.cpp:877,883).
fn check_new_transponder_elapsed(
    data: &[u8],
    wait_transponder_id: &mut i32,
    elapsed_ms: i64,
) -> Option<usize> {
    for offset in (0..data.len()).step_by(DVB_FRAME) {
        let packet = &data[offset..];
        if packet.len() < 10 {
            break;
        }
        // PAT: payload-unit start, PID 0.
        if packet[0] == 0x47 && packet[1] == 0x40 && packet[2] == 0 {
            let tid = i32::from(packet[8]) * 256 + i32::from(packet[9]);
            if tid != *wait_transponder_id {
                *wait_transponder_id = tid;
                // stream.cpp:877 (`LOG`, general module).
                ms_log::log!(
                    "Got the new transponder {:04X} {}, position {}, {} ms after tune",
                    tid,
                    tid,
                    offset,
                    elapsed_ms
                );
                return Some(offset);
            // stream.cpp:883.
            } else {
                ms_log::logl!(
                    ms_log::LOG_DMX,
                    "Got old transponder id {:04X} {}, position {}, {} ms after tune",
                    tid,
                    tid,
                    offset,
                    elapsed_ms
                );
            }
        }
    }
    None
}

/// Applies the post-tune window to one read buffer (`read_dmx`,
/// stream.cpp:1223-1244).
///
/// Within [`NEW_TRANSPONDER_WINDOW_MS`] of the tune the buffer is kept only
/// from the first PAT carrying a new transponder id; `None` means no such PAT
/// was present and the whole read is dropped. After the window the buffer is
/// used unchanged (`Some(0)`).
pub fn post_tune_filter(
    data: &[u8],
    wait_transponder_id: &mut i32,
    elapsed_ms: i64,
) -> Option<usize> {
    if elapsed_ms >= NEW_TRANSPONDER_WINDOW_MS {
        return Some(0);
    }
    check_new_transponder_elapsed(data, wait_transponder_id, elapsed_ms)
}

/// Per-PID continuity counters (`check_cc`, stream.cpp:891-974).
///
/// Only the parts that feed the web UI are kept: counters per active PID and
/// the number of packets whose continuity counter was out of sequence. The
/// missing-PID accounting of C++ is not reproduced because the tuner only
/// delivers active PIDs (DEV-112).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CcPid {
    packets: u64,
    errors: u64,
    last_cc: i8,
    tracked: bool,
}

#[cold]
#[inline(never)]
fn alloc_cc_entries() -> Box<[CcPid; 8192]> {
    vec![CcPid::default(); 8192]
        .into_boxed_slice()
        .try_into()
        .expect("8192 cc entries")
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ContinuityCounter {
    entries: Option<Box<[CcPid; 8192]>>,
    active: Vec<u16>,
    packets: u64,
    errors: u64,
    /// Adapter index printed by the continuity-error log (`ad->id`).
    adapter_id: i32,
}

impl ContinuityCounter {
    /// Creates an empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the adapter index used in log lines (stream.cpp:937).
    pub fn with_adapter(mut self, adapter_id: i32) -> Self {
        self.adapter_id = adapter_id;
        self
    }

    /// Total packets checked for an active PID (`p->packets`).
    pub fn packets(&self) -> u64 {
        self.packets
    }

    /// Packets with an unexpected continuity counter (`p->cc_err`).
    pub fn errors(&self) -> u64 {
        self.errors
    }

    /// `get_adapter_ccerrs`: sum of `cc_err` for the two busiest PIDs.
    pub fn adapter_ccerr(&self) -> u64 {
        let Some(entries) = self.entries.as_deref() else {
            return 0;
        };
        let mut pids: Vec<(u16, u64, u64)> = self
            .active
            .iter()
            .map(|&pid| {
                let e = &entries[usize::from(pid)];
                (pid, e.packets, e.errors)
            })
            .collect();
        pids.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        pids.iter().take(2).map(|&(_, _, errs)| errs).sum()
    }

    /// Checks one 188-byte packet; `true` when its counter was out of sequence.
    pub fn check_packet(&mut self, packet: &[u8]) -> bool {
        self.check_packet_at(packet, 0)
    }

    /// [`Self::check_packet`] with the packet position for the C++ log.
    fn check_packet_at(&mut self, packet: &[u8], position: i64) -> bool {
        if let Some(pid) = self.check_packet_inner(packet, position) {
            ms_log::diag::count_cc(i64::from(self.adapter_id), pid);
            true
        } else {
            false
        }
    }

    #[inline]
    fn check_packet_inner(&mut self, packet: &[u8], position: i64) -> Option<u16> {
        if packet.len() < DVB_FRAME || packet[1] & 0x80 != 0 {
            return None;
        }
        let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
        if pid == PID_NULL {
            return None;
        }
        self.packets += 1;
        let entries = self.entries.get_or_insert_with(alloc_cc_entries);
        let slot = &mut entries[usize::from(pid)];
        if !slot.tracked {
            slot.tracked = true;
            slot.last_cc = -1;
            self.active.push(pid);
        }
        slot.packets += 1;
        if packet[3] & 0x10 == 0 {
            return None;
        }
        let cc = (packet[3] & 0x0f) as i8;
        let cc_before = slot.last_cc;
        let expected = if cc_before < 0 {
            cc
        } else {
            (cc_before + 1) & 0x0f
        };
        let error = expected != cc;
        if error {
            self.errors += 1;
            slot.errors += 1;
            // stream.cpp:937 (`LOG`, general module).
            ms_log::log!(
                "PID Continuity error (adapter {}, pos {}): pid: {:03}, Expected CC: {:X}, Actual CC: {:X}, CC Before {:X} {}",
                self.adapter_id,
                position,
                pid,
                expected,
                cc,
                cc_before,
                if packet[3] & 0x80 != 0 {
                    "encrypted"
                } else {
                    ""
                }
            );
        }
        slot.last_cc = cc;
        error.then_some(pid)
    }

    /// Checks every complete packet in `data` whose PID is in `pids`.
    ///
    /// Like C++, checking is skipped entirely while `PID_ALL` is active.
    pub fn check_buffer(&mut self, data: &[u8], pids: &PidSet) {
        self.check_buffer_from(data, pids, 0);
    }

    /// [`Self::check_buffer`] for a slice that starts `offset` bytes into the
    /// adapter buffer, so `pos` and `_dump_packets` keep the C++ offsets.
    fn check_buffer_from(&mut self, data: &[u8], pids: &PidSet, offset: usize) {
        if pids.is_all() {
            return;
        }
        let debug_dmx = ms_log::debug_enabled(ms_log::LOG_DMX);
        let mut cc_errors: Option<BTreeMap<u16, u64>> = None;
        for (index, packet) in data.as_chunks::<DVB_FRAME>().0.iter().enumerate() {
            // stream.cpp:912: `_dump_packets("check_cc -> ", b, 188, i)`.
            if packet[1] & 0x80 != 0 {
                continue;
            }
            let pid = (u16::from(packet[1] & 0x1f) << 8) | u16::from(packet[2]);
            if pid == PID_NULL {
                continue;
            }
            if debug_dmx {
                ms_log::dump_packets("check_cc -> ", packet, (offset + index * DVB_FRAME) as i64);
            }
            if pids.contains(pid)
                && let Some(err_pid) = self
                    .check_packet_inner(packet, ((offset + index * DVB_FRAME) / DVB_FRAME) as i64)
            {
                *cc_errors
                    .get_or_insert_with(BTreeMap::new)
                    .entry(err_pid)
                    .or_default() += 1;
            }
        }
        if let Some(errs) = cc_errors {
            let batch: Vec<(u16, u64)> = errs.into_iter().collect();
            ms_log::diag::count_cc_batch(i64::from(self.adapter_id), &batch);
        }
    }

    /// Drops state for PIDs no longer routed (`update_pids` resets a re-added PID).
    pub fn retain_pids(&mut self, pids: &PidSet) {
        if pids.is_all() {
            return;
        }
        let Some(entries) = self.entries.as_deref_mut() else {
            return;
        };
        self.active.retain(|&pid| {
            if pids.contains(pid) {
                true
            } else {
                entries[usize::from(pid)] = CcPid::default();
                false
            }
        });
    }

    /// Forgets every PID's counter.
    pub fn reset(&mut self) {
        if let Some(entries) = self.entries.as_deref_mut() {
            for &pid in &self.active {
                entries[usize::from(pid)] = CcPid::default();
            }
        }
        self.active.clear();
    }
}

/// Messages from the control plane.
pub enum Command {
    /// Tunes the tuner; the parameters also feed the RTCP description.
    Tune {
        /// Tuning parameters.
        params: Box<TuneParams>,
        /// When set, the thread reports the backend result before continuing.
        reply: Option<Sender<Result<(), TunerError>>>,
        /// Monotonic issue sequence checked against `issued_tune_seq` before execution.
        seq: Option<usize>,
        /// Set when a synchronous waiter timed out so stale tunes are skipped.
        cancelled: Arc<AtomicBool>,
    },
    /// Notifies the tuner backend when the scheduler releases the last stream.
    Standby,
    /// Starts sending `pids` to a new output.
    StartOutput {
        /// Stream that owns the output.
        stream_id: StreamId,
        /// Generation reported back in output events.
        epoch: u64,
        /// The output.
        output: Box<StreamOutput>,
        /// PIDs routed to it.
        pids: PidSet,
        /// Milliseconds between SETUP (`streams_add`) and PLAY.
        setup_age_ms: i64,
    },
    /// Updates the RTP SSRC (`sid->ssrc = id`, stream.cpp:1409-1416).
    SetSsrc {
        /// Target stream.
        stream_id: StreamId,
        /// New SSRC.
        ssrc: u32,
    },
    /// Replaces an output's PID set.
    SetPids {
        /// Target stream.
        stream_id: StreamId,
        /// New PIDs.
        pids: PidSet,
    },
    /// Replaces the PID set owned by the scheduler (adapter table, defaults
    /// included). The tuner filters the union of this set and the outputs.
    SetBasePids(PidSet),
    /// Removes an output; its final stats are reported as [`Event::OutputStopped`].
    StopOutput(StreamId),
    /// Queues an RTSP reply on an interleaved output's priority lane.
    WritePriority {
        /// Target stream.
        stream_id: StreamId,
        /// Reply bytes.
        data: Vec<u8>,
    },
    /// Moves a UDP output onto the sockets of a new transport (re-SETUP).
    ReplaceUdpSockets {
        /// Target stream.
        stream_id: StreamId,
        /// New RTP socket, connected to the new client port.
        rtp: UdpSocket,
        /// New RTCP socket.
        rtcp: UdpSocket,
        /// `--output-buffer` for the new sockets.
        send_buffer: i32,
    },
    /// Replaces the send threshold (see [`adapter_threshold`]).
    SetThreshold(i64),
    /// PIDs with section filters; their packets are reported as [`Event::TablePackets`].
    SetSectionPids(PidSet),
    /// PIDs the tuner opens as PSI (`dvb_is_psi`), sent by `update_pids`
    /// ahead of [`Command::SetBasePids`].
    SetPsiPids(PidSet),
    /// Reads the tuner even without outputs (a DDCI adapter feeding its CAM FIFO).
    KeepReading(bool),
    /// Always wake the control loop immediately on `Event::TablePackets` (e.g. DVBAPI ECMs).
    SetFastTableWake(bool),
    /// Replies with an output's counters.
    Query {
        /// Target stream.
        stream_id: StreamId,
        /// Reply channel.
        reply: Sender<Option<OutputStats>>,
    },
    /// Ends the thread.
    Stop,
}

/// Notifications to the control plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// An RTCP packet arrived from the client (`rtcp_confirm`).
    RtcpReceived(StreamId),
    /// A write failed; the output was removed (C++ closes the stream).
    OutputClosed(StreamId, u64),
    /// An output was removed by [`Command::StopOutput`].
    OutputStopped(StreamId, OutputStats, u64),
    /// Total continuity errors seen by this adapter (`ad->ccerr`).
    ContinuityErrors(u64),
    /// The tuner failed to tune or read.
    TunerError(String),
    /// The frontend reading after a tune (`ad->strength`, `snr`, `db`, `ber`,
    /// `status`); `None` when a new tune clears the previous reading.
    Signal(Option<SignalStatus>),
    /// Packets of a batch on section PIDs, before the stages ran (`process_filters`).
    TablePackets {
        /// Tunes handled before this batch; older batches belong to a previous mux.
        generation: u64,
        /// Whole TS packets in stream order.
        packets: Vec<u8>,
    },
}

struct ExitGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ExitGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut exited = lock.lock().unwrap_or_else(PoisonError::into_inner);
        *exited = true;
        cvar.notify_all();
    }
}

/// Callback invoked when a data-plane thread enqueues an [`Event`] for the runtime.
pub type EventWake = Arc<dyn Fn() + Send + Sync>;

fn emit_event(events: &Sender<Event>, wake: &Option<EventWake>, event: Event) -> bool {
    if events.send(event).is_ok() {
        if let Some(wake) = wake {
            wake();
        }
        true
    } else {
        false
    }
}

/// Interrupts a data-plane thread blocked in `Tuner::wait_readable` when a command arrives.
struct CommandWake {
    #[cfg(target_os = "linux")]
    fd: crate::sys::WakeFd,
    sleeping: AtomicBool,
}

impl CommandWake {
    fn new() -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            crate::sys::WakeFd::new().ok().map(|fd| Self {
                fd,
                sleeping: AtomicBool::new(false),
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn raw_fd(&self) -> Option<i32> {
        #[cfg(target_os = "linux")]
        {
            Some(self.fd.raw_fd())
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }

    fn notify_if_sleeping(&self) {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.sleeping.load(Ordering::SeqCst) {
            #[cfg(target_os = "linux")]
            self.fd.notify();
        }
    }

    fn drain(&self) {
        #[cfg(target_os = "linux")]
        self.fd.drain();
    }
}

/// Control-plane handle to one adapter's data-plane thread.
pub struct AdapterHandle {
    adapter_id: i32,
    commands: Sender<Command>,
    events: Receiver<Event>,
    // A mutex rather than `AtomicU64`, which 32-bit MIPS does not provide.
    epoch: Mutex<u64>,
    tune_generation: Arc<Mutex<u64>>,
    input_health: Arc<Mutex<InputHealthSnapshot>>,
    issued_tune_seq: Arc<AtomicUsize>,
    pending_commands: Arc<AtomicUsize>,
    pending_table_batches: Arc<AtomicUsize>,
    latest_stats: Arc<Mutex<BTreeMap<StreamId, OutputStats>>>,
    cmd_wake: Option<Arc<CommandWake>>,
    exited: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl AdapterHandle {
    /// Spawns the data-plane thread for `tuner`.
    pub fn spawn(tuner: Box<dyn Tuner + Send>, config: DataPlaneConfig) -> io::Result<Self> {
        Self::spawn_with_bandwidth(tuner, config, None)
    }

    /// Spawns the data-plane thread, feeding process-wide bandwidth counters.
    pub fn spawn_with_bandwidth(
        tuner: Box<dyn Tuner + Send>,
        config: DataPlaneConfig,
        bandwidth: Option<Arc<Bandwidth>>,
    ) -> io::Result<Self> {
        Self::spawn_with_stages(tuner, config, bandwidth, Vec::new())
    }

    /// Spawns the data-plane thread with in-place stages run on every batch
    /// before the outputs (`pmt_process_stream`: DDCI, decrypt, null marking).
    pub fn spawn_with_stages(
        tuner: Box<dyn Tuner + Send>,
        config: DataPlaneConfig,
        bandwidth: Option<Arc<Bandwidth>>,
        stages: Vec<Box<dyn TsStage>>,
    ) -> io::Result<Self> {
        Self::spawn_with_stages_and_wake(tuner, config, bandwidth, stages, None)
    }

    /// Spawns the data-plane thread with in-place stages and an optional runtime event wake.
    pub fn spawn_with_stages_and_wake(
        mut tuner: Box<dyn Tuner + Send>,
        config: DataPlaneConfig,
        bandwidth: Option<Arc<Bandwidth>>,
        stages: Vec<Box<dyn TsStage>>,
        event_wake: Option<EventWake>,
    ) -> io::Result<Self> {
        let (commands, command_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::channel();
        let tune_generation = Arc::new(Mutex::new(0));
        let input_health = Arc::new(Mutex::new(InputHealthSnapshot::default()));
        let issued_tune_seq = Arc::new(AtomicUsize::new(0));
        let pending_commands = Arc::new(AtomicUsize::new(0));
        let pending_table_batches = Arc::new(AtomicUsize::new(0));
        let latest_stats = Arc::new(Mutex::new(BTreeMap::new()));
        let cmd_wake = CommandWake::new().map(Arc::new);
        if let Some(fd) = cmd_wake.as_deref().and_then(CommandWake::raw_fd) {
            tuner.set_wake_fd(fd);
        }
        let exited = Arc::new((Mutex::new(false), Condvar::new()));

        let generation = Arc::clone(&tune_generation);
        let health = Arc::clone(&input_health);
        let plane_seq = Arc::clone(&issued_tune_seq);
        let plane_pending = Arc::clone(&pending_commands);
        let plane_tables = Arc::clone(&pending_table_batches);
        let plane_stats = Arc::clone(&latest_stats);
        let plane_wake = cmd_wake.clone();
        let plane_exited = Arc::clone(&exited);
        let adapter_id = config.adapter_id;
        let thread = thread::Builder::new()
            // adapter.cpp:341: the data-plane thread is `AD%d`.
            .name(format!("AD{adapter_id}"))
            .spawn(move || {
                let _exit_guard = ExitGuard(plane_exited);
                let thread_name = format!("AD{adapter_id}");
                ms_log::set_thread_name(&thread_name);
                let thread_id = NEXT_THREAD_ID.fetch_add(1, Ordering::Relaxed);
                // socketworks.cpp:769-770.
                ms_log::log!(
                    "Starting select_and_execute on thread ID {thread_id:x}, \
                     thread_name {thread_name}"
                );
                let mut plane = DataPlane::new(tuner, config, command_rx, event_tx, bandwidth);
                plane.stages = stages;
                plane.tune_generation = generation;
                plane.input_health = health;
                plane.issued_tune_seq = plane_seq;
                plane.pending_commands = plane_pending;
                plane.pending_table_batches = plane_tables;
                plane.latest_stats = plane_stats;
                plane.cmd_wake = plane_wake;
                plane.event_wake = event_wake;
                plane.run()
            })?;
        Ok(Self {
            adapter_id,
            commands,
            events,
            epoch: Mutex::new(0),
            tune_generation,
            input_health,
            issued_tune_seq,
            pending_commands,
            pending_table_batches,
            latest_stats,
            cmd_wake,
            exited,
            thread: Some(thread),
        })
    }

    /// Sends a raw command; `false` when the queue is full or the thread has exited.
    pub fn send(&self, command: Command) -> bool {
        let ok = send_budgeted_command(&self.commands, Some(&self.pending_commands), command);
        if ok && let Some(wake) = &self.cmd_wake {
            wake.notify_if_sleeping();
        }
        ok
    }

    /// Clone of the command sender, e.g. for an [`ms_sched::AdapterTuner`] bridge.
    pub fn command_sender(&self) -> Sender<Command> {
        self.commands.clone()
    }

    /// Tunes the adapter without waiting for the backend result.
    pub fn tune(&self, params: TuneParams) -> bool {
        let seq = self.issued_tune_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.send(Command::Tune {
            params: Box::new(params),
            reply: None,
            seq: Some(seq),
            cancelled: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Tunes the adapter and waits up to `timeout` for the backend result.
    ///
    /// The C++ request path tunes synchronously; the control plane uses this to
    /// turn a failing `FE_SET_PROPERTY` into the matching RTSP error. A
    /// stopped thread or timeout is reported as a hardware failure and cancels
    /// execution if not yet dequeued.
    pub fn tune_wait(&self, params: TuneParams, timeout: Duration) -> Result<(), TunerError> {
        let (reply, rx) = mpsc::channel();
        let seq = self.issued_tune_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let cancelled = Arc::new(AtomicBool::new(false));
        if !self.send(Command::Tune {
            params: Box::new(params),
            reply: Some(reply),
            seq: Some(seq),
            cancelled: Arc::clone(&cancelled),
        }) {
            return Err(TunerError::Backend(-500));
        }
        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(_) => {
                cancelled.store(true, Ordering::SeqCst);
                Err(TunerError::Backend(-500))
            }
        }
    }

    /// Starts an output for `stream_id`, returning its generation.
    pub fn start_output(
        &self,
        stream_id: StreamId,
        output: StreamOutput,
        pids: PidSet,
    ) -> Option<u64> {
        self.start_output_with_age(stream_id, output, pids, 0)
    }

    /// Starts an output whose SETUP happened `setup_age_ms` ago.
    pub fn start_output_with_age(
        &self,
        stream_id: StreamId,
        output: StreamOutput,
        pids: PidSet,
        setup_age_ms: i64,
    ) -> Option<u64> {
        let epoch = {
            let mut epoch = lock_counter(&self.epoch);
            *epoch = epoch.wrapping_add(1);
            *epoch
        };
        self.send(Command::StartOutput {
            stream_id,
            epoch,
            output: Box::new(output),
            pids,
            setup_age_ms,
        })
        .then_some(epoch)
    }

    /// Replaces the PIDs of `stream_id`.
    pub fn set_pids(&self, stream_id: StreamId, pids: PidSet) -> bool {
        self.send(Command::SetPids { stream_id, pids })
    }

    /// Replaces the scheduler-owned (adapter table) PID set.
    pub fn set_base_pids(&self, pids: PidSet) -> bool {
        self.send(Command::SetBasePids(pids))
    }

    /// Stops the output of `stream_id`.
    pub fn stop_output(&self, stream_id: StreamId) -> bool {
        self.send(Command::StopOutput(stream_id))
    }

    /// Returns the most recently published stats for `stream_id` without blocking on the thread.
    pub fn cached_stats(&self, stream_id: StreamId) -> Option<OutputStats> {
        self.latest_stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&stream_id)
            .copied()
    }

    /// Queries counters; waits up to [`QUERY_REPLY_TIMEOUT`] and falls back to cached stats.
    pub fn query(&self, stream_id: StreamId) -> Option<OutputStats> {
        let (reply, rx) = mpsc::channel();
        if !self.send(Command::Query { stream_id, reply }) {
            return self.cached_stats(stream_id);
        }
        match rx.recv_timeout(QUERY_REPLY_TIMEOUT) {
            Ok(stats) => stats,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                self.cached_stats(stream_id)
            }
        }
    }

    /// Tunes the thread has handled; it is raised before the tune is answered.
    pub fn tune_generation(&self) -> u64 {
        *lock_counter(&self.tune_generation)
    }

    /// Non-destructive RF lock and continuity snapshot of this adapter.
    pub fn input_health(&self) -> InputHealthSnapshot {
        *lock_counter(&self.input_health)
    }

    /// Receives one event within `timeout` and releases table-batch backpressure.
    pub fn recv_event_timeout(&self, timeout: Duration) -> Result<Event, RecvTimeoutError> {
        let event = self.events.recv_timeout(timeout)?;
        if matches!(event, Event::TablePackets { .. }) {
            atomic_dec_sat(&self.pending_table_batches);
        }
        Ok(event)
    }

    /// Receives one event non-blockingly and releases table-batch backpressure.
    pub fn try_recv_event(&self) -> Result<Event, TryRecvError> {
        let event = self.events.try_recv()?;
        if matches!(event, Event::TablePackets { .. }) {
            atomic_dec_sat(&self.pending_table_batches);
        }
        Ok(event)
    }

    /// Stops the thread and waits up to [`SHUTDOWN_JOIN_TIMEOUT`] for it.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let _ = self.send(Command::Stop);
        let Some(thread) = self.thread.take() else {
            return;
        };
        let (lock, cvar) = &*self.exited;
        let mut exited = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let deadline = Instant::now() + SHUTDOWN_JOIN_TIMEOUT;
        while !*exited {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, wait) = cvar
                .wait_timeout(exited, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            exited = guard;
            if wait.timed_out() {
                break;
            }
        }
        if *exited {
            drop(exited);
            let _ = thread.join();
        } else {
            ms_log::log!(
                "adapter {} data-plane thread did not exit within {} ms, detaching",
                self.adapter_id,
                SHUTDOWN_JOIN_TIMEOUT.as_millis()
            );
        }
    }
}

impl Drop for AdapterHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn send_budgeted_command(
    commands: &Sender<Command>,
    pending: Option<&AtomicUsize>,
    command: Command,
) -> bool {
    let exempt = matches!(
        command,
        Command::Stop
            | Command::StopOutput(_)
            | Command::StartOutput { .. }
            | Command::ReplaceUdpSockets { .. }
            | Command::SetSsrc { .. }
            | Command::SetPids { .. }
            | Command::SetBasePids(_)
    );
    if let Some(pending) = pending {
        if exempt {
            pending.fetch_add(1, Ordering::SeqCst);
        } else if !atomic_inc_below(pending, MAX_PENDING_COMMANDS) {
            return false;
        }
    }
    if commands.send(command).is_ok() {
        true
    } else {
        if let Some(pending) = pending {
            atomic_dec_sat(pending);
        }
        false
    }
}

fn fold_stream_bandwidth(
    bandwidth: &Bandwidth,
    mark: &mut (u32, u32, u32, u64, u64),
    stats: &OutputStats,
) {
    // `bw`/`writes` advance with `sid->sb`/`sid->sp` (`u32` wraparound).
    bandwidth.record_writes(
        u64::from(stats.octets.wrapping_sub(mark.0)),
        stats.packets.wrapping_sub(mark.1),
    );
    bandwidth.record_failed_writes(stats.failed_writes.wrapping_sub(mark.2));
    bandwidth.record_buffered(stats.fifo_written.wrapping_sub(mark.3));
    bandwidth.record_dropped(stats.fifo_dropped.wrapping_sub(mark.4));
    *mark = (
        stats.octets,
        stats.packets,
        stats.failed_writes,
        stats.fifo_written,
        stats.fifo_dropped,
    );
}

/// [`AdapterTuner`] that forwards to an adapter's data-plane thread.
///
/// Tuning blocks until the thread reports the backend result, matching the
/// synchronous C++ request path; the other commands stay asynchronous.
pub struct DataPlaneTuner {
    commands: Sender<Command>,
    pending_commands: Option<Arc<AtomicUsize>>,
    issued_tune_seq: Option<Arc<AtomicUsize>>,
    cmd_wake: Option<Arc<CommandWake>>,
    timeout: Duration,
}

impl DataPlaneTuner {
    /// Creates a bridge that waits up to [`TUNE_REPLY_TIMEOUT`].
    pub fn new(commands: Sender<Command>) -> Self {
        Self {
            commands,
            pending_commands: None,
            issued_tune_seq: None,
            cmd_wake: None,
            timeout: TUNE_REPLY_TIMEOUT,
        }
    }

    /// Creates a bridge wired to `handle`'s command budget and tune sequence.
    pub fn from_handle(handle: &AdapterHandle) -> Self {
        Self {
            commands: handle.commands.clone(),
            pending_commands: Some(Arc::clone(&handle.pending_commands)),
            issued_tune_seq: Some(Arc::clone(&handle.issued_tune_seq)),
            cmd_wake: handle.cmd_wake.clone(),
            timeout: TUNE_REPLY_TIMEOUT,
        }
    }

    /// Creates a bridge with an explicit reply timeout.
    pub fn with_timeout(commands: Sender<Command>, timeout: Duration) -> Self {
        Self {
            commands,
            pending_commands: None,
            issued_tune_seq: None,
            cmd_wake: None,
            timeout,
        }
    }

    fn send_command(&self, command: Command) -> bool {
        let ok = send_budgeted_command(&self.commands, self.pending_commands.as_deref(), command);
        if ok && let Some(wake) = &self.cmd_wake {
            wake.notify_if_sleeping();
        }
        ok
    }
}

impl AdapterTuner for DataPlaneTuner {
    fn tune(&mut self, params: &TuneParams) -> Result<(), TuneError> {
        let (reply, rx) = mpsc::channel();
        let seq = self
            .issued_tune_seq
            .as_ref()
            .map(|issued| issued.fetch_add(1, Ordering::SeqCst) + 1);
        let cancelled = Arc::new(AtomicBool::new(false));
        if !self.send_command(Command::Tune {
            params: Box::new(params.clone()),
            reply: Some(reply),
            seq,
            cancelled: Arc::clone(&cancelled),
        }) {
            return Err(TuneError::Hardware);
        }
        match rx.recv_timeout(self.timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(TunerError::Backend(-403))) => Err(TuneError::OutOfRange),
            Ok(Err(TunerError::Backend(-503))) => Err(TuneError::Pids),
            Ok(Err(_)) => Err(TuneError::Hardware),
            Err(_) => {
                cancelled.store(true, Ordering::SeqCst);
                Err(TuneError::Hardware)
            }
        }
    }

    fn set_pids(&mut self, pids: &PidSet) -> Result<(), TuneError> {
        if self.send_command(Command::SetBasePids(pids.clone())) {
            Ok(())
        } else {
            Err(TuneError::Pids)
        }
    }

    fn set_section_pids(&mut self, pids: &PidSet) {
        let _ = self.send_command(Command::SetPsiPids(pids.clone()));
    }

    fn standby(&mut self) {
        if let Some(issued) = &self.issued_tune_seq {
            issued.fetch_add(1, Ordering::SeqCst);
        }
        let _ = self.send_command(Command::Standby);
    }
}

struct Subscriber {
    epoch: u64,
    output: StreamOutput,
    pids: PidSet,
    last_timer_ms: i64,
}

struct DataPlane {
    tuner: Box<dyn Tuner + Send>,
    config: DataPlaneConfig,
    commands: Receiver<Command>,
    events: Sender<Event>,
    outputs: BTreeMap<StreamId, Subscriber>,
    base_pids: PidSet,
    tune: TuneParams,
    buf: TsBuf,
    /// Bytes of `buf` already fed to the continuity checker.
    cc_checked: usize,
    active_pids: PidSet,
    continuity: ContinuityCounter,
    reported_cc_errors: u64,
    last_cc_report_ms: i64,
    wait_new_stream: bool,
    /// Start of the 200 ms new-transponder window; `None` when it is not
    /// running yet.
    tune_time_ms: Option<i64>,
    wait_transponder_id: i32,
    threshold_ms: i64,
    last_send_ms: i64,
    /// Consecutive full-buffer reads (`read_dmx`'s static `cnt`).
    full_reads: i32,
    origin: Instant,
    running: bool,
    bandwidth: Option<Arc<Bandwidth>>,
    /// Last octets/packets/failed writes/FIFO-copied/FIFO-dropped per output.
    bandwidth_marks: BTreeMap<StreamId, (u32, u32, u32, u64, u64)>,
    stages: Vec<Box<dyn TsStage>>,
    section_pids: PidSet,
    tune_generation: Arc<Mutex<u64>>,
    input_health: Arc<Mutex<InputHealthSnapshot>>,
    last_health_cc: u64,
    issued_tune_seq: Arc<AtomicUsize>,
    pending_commands: Arc<AtomicUsize>,
    pending_table_batches: Arc<AtomicUsize>,
    latest_stats: Arc<Mutex<BTreeMap<StreamId, OutputStats>>>,
    cmd_wake: Option<Arc<CommandWake>>,
    event_wake: Option<EventWake>,
    last_health_locked: Option<bool>,
    last_bw_sync_ms: i64,
    fast_table_wake_until_ms: i64,
    always_fast_table_wake: bool,
    keep_reading: bool,
    poll_backoff: bool,
    /// Whether a tune was applied; lock events start after it.
    diag_tuned: bool,
    /// A tuner read has succeeded since the last tune, so `status()` is a real reading.
    signal_read: bool,
    /// Last reading sent as `Event::Signal`; `None` after a tune.
    reported_signal: Option<SignalStatus>,
    /// When the last `Event::Signal` was sent.
    last_signal_ms: Option<i64>,
    /// Last reported lock state (`None` before the first poll after a tune).
    diag_lock: Option<bool>,
    /// Last reported signal values.
    diag_signal: Option<(u16, u16, u32)>,
    /// Time of the last `signal` event.
    diag_signal_ms: i64,
    #[cfg(feature = "diag-log")]
    last_idle_pids_ms: i64,
}

impl DataPlane {
    fn new(
        tuner: Box<dyn Tuner + Send>,
        config: DataPlaneConfig,
        commands: Receiver<Command>,
        events: Sender<Event>,
        bandwidth: Option<Arc<Bandwidth>>,
    ) -> Self {
        Self {
            tuner,
            config,
            commands,
            events,
            outputs: BTreeMap::new(),
            base_pids: PidSet::new(),
            tune: TuneParams::default(),
            buf: TsBuf::new(config.adapter_buffer),
            cc_checked: 0,
            active_pids: PidSet::new(),
            continuity: ContinuityCounter::new().with_adapter(config.adapter_id),
            reported_cc_errors: 0,
            last_cc_report_ms: 0,
            wait_new_stream: false,
            tune_time_ms: None,
            wait_transponder_id: 0,
            threshold_ms: config.threshold_ms,
            last_send_ms: 0,
            full_reads: 0,
            origin: Instant::now(),
            running: true,
            bandwidth,
            bandwidth_marks: BTreeMap::new(),
            stages: Vec::new(),
            section_pids: PidSet::new(),
            tune_generation: Arc::new(Mutex::new(0)),
            input_health: Arc::new(Mutex::new(InputHealthSnapshot::default())),
            last_health_cc: 0,
            issued_tune_seq: Arc::new(AtomicUsize::new(0)),
            pending_commands: Arc::new(AtomicUsize::new(0)),
            pending_table_batches: Arc::new(AtomicUsize::new(0)),
            latest_stats: Arc::new(Mutex::new(BTreeMap::new())),
            cmd_wake: None,
            event_wake: None,
            last_health_locked: None,
            last_bw_sync_ms: -BW_SYNC_MS,
            fast_table_wake_until_ms: FAST_TABLE_WAKE_MS,
            always_fast_table_wake: false,
            keep_reading: false,
            poll_backoff: false,
            diag_tuned: false,
            diag_lock: None,
            diag_signal: None,
            diag_signal_ms: 0,
            #[cfg(feature = "diag-log")]
            last_idle_pids_ms: 0,
            signal_read: false,
            reported_signal: None,
            last_signal_ms: None,
        }
    }

    /// Sends `Event::Signal` for a reading that changed. Untuned adapters and
    /// readings not yet taken after a tune stay silent (the default status
    /// is not a measurement), and reports are at most one per
    /// [`SIGNAL_REPORT_MS`]. A pending change is sent by a later poll.
    fn send_event(&self, event: Event) -> bool {
        emit_event(&self.events, &self.event_wake, event)
    }

    fn report_signal(&mut self, signal: SignalStatus, now: i64) {
        if !self.diag_tuned || !self.signal_read || self.reported_signal == Some(signal) {
            return;
        }
        if self
            .last_signal_ms
            .is_some_and(|last| now - last < SIGNAL_REPORT_MS)
        {
            return;
        }
        self.reported_signal = Some(signal);
        self.last_signal_ms = Some(now);
        self.send_event(Event::Signal(Some(signal)));
    }

    /// Emits `lock` on a change and `signal` beyond the threshold, at most
    /// once per adapter per 10 s.
    fn diag_status(&mut self, signal: &SignalStatus, now: i64) {
        let adapter = i64::from(self.config.adapter_id);
        if self.diag_tuned && self.diag_lock != Some(signal.locked) {
            self.diag_lock = Some(signal.locked);
            // Only the lock bit is known to the tuner abstraction.
            let status = if signal.locked { DIAG_FE_HAS_LOCK } else { 0 };
            ms_log::diag::events::lock(adapter, signal.locked, status);
        }
        let current = (signal.strength, signal.snr, signal.ber);
        let Some(previous) = self.diag_signal else {
            self.diag_signal = Some(current);
            return;
        };
        let changed = previous.0.abs_diff(current.0) >= DIAG_SIGNAL_STEP
            || previous.1.abs_diff(current.1) >= DIAG_SIGNAL_STEP
            || previous.2 != current.2;
        if changed && now - self.diag_signal_ms >= DIAG_SIGNAL_PERIOD_MS {
            self.diag_signal = Some(current);
            self.diag_signal_ms = now;
            ms_log::diag::events::signal(adapter, current.0, current.1, current.2);
        }
    }

    #[cfg(feature = "diag-log")]
    fn log_idle_pids(&mut self, reason: &str, now: i64) {
        let active: Vec<u16> = self.active_pids.iter().collect();
        let demux = self.tuner.open_demux_fds();
        ms_log::log!(
            "adapter {} idle_pids ({}): outputs={} active_pids={:?} open_demux_fds={:?}",
            self.config.adapter_id,
            reason,
            self.outputs.len(),
            active,
            demux
        );
        self.last_idle_pids_ms = now;
    }

    fn mono_us(&self) -> i64 {
        self.origin.elapsed().as_micros() as i64
    }

    fn wait_when_idle(&mut self) {
        if self.outputs.is_empty() && !self.keep_reading {
            self.poll_backoff = false;
            self.wait_commands(IDLE_ADAPTER_POLL);
            return;
        }
        // Back off after POLLERR/POLLHUP or an empty read after Ready so persistent errors never spin.
        if std::mem::take(&mut self.poll_backoff) {
            self.wait_commands(IDLE_POLL);
            return;
        }
        let mut cap_ms = if self.outputs.is_empty() {
            IDLE_CI_WAIT_MS
        } else {
            STREAM_TIMER_MS
        };
        if !self.buf.is_empty() && !self.wait_new_stream {
            cap_ms = cap_ms.min(FORCE_SEND_MS);
        }
        let wait_result = if let Some(wake) = self.cmd_wake.as_ref() {
            wake.sleeping.store(true, Ordering::SeqCst);
            if self.pending_commands.load(Ordering::SeqCst) > 0 {
                wake.sleeping.store(false, Ordering::SeqCst);
                return;
            }
            let res = self
                .tuner
                .wait_readable(Duration::from_millis(cap_ms as u64));
            wake.sleeping.store(false, Ordering::SeqCst);
            wake.drain();
            res
        } else {
            self.tuner
                .wait_readable(Duration::from_millis(cap_ms as u64))
        };
        match wait_result {
            WaitReadable::Unsupported => self.wait_commands(IDLE_POLL),
            WaitReadable::TimedOut => {}
            // Run the next read immediately (clears dvr overflow on POLLERR), then back off if still empty.
            WaitReadable::Ready | WaitReadable::ErrOrHup => self.poll_backoff = true,
        }
    }

    fn dec_pending_commands(&self) {
        atomic_dec_sat(&self.pending_commands);
    }

    fn sync_latest_stats(&self) {
        let mut latest = self
            .latest_stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        latest.retain(|stream_id, _| self.outputs.contains_key(stream_id));
        for (&stream_id, subscriber) in &self.outputs {
            latest.insert(stream_id, subscriber.output.stats());
        }
    }

    fn wait_commands(&mut self, wait: Duration) {
        match self.commands.recv_timeout(wait) {
            Ok(command) => {
                self.dec_pending_commands();
                self.handle(command);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => self.running = false,
        }
    }

    fn pace_duration(&self) -> Duration {
        let min_ms = IDLE_POLL.as_millis() as i64;
        if self.keep_reading
            || self.wait_new_stream
            || self.threshold_ms <= min_ms
            || self.buf.len() >= self.buf.capacity_packets() * DVB_FRAME / 2
        {
            return IDLE_POLL;
        }
        let now = self.mono_us() / 1000;
        let deadline = self.threshold_ms.min(FORCE_SEND_MS);
        let rem = (self.last_send_ms + deadline + 1 - now).clamp(min_ms, ACTIVE_PACE_MAX_MS);
        Duration::from_millis(rem as u64)
    }

    fn arm_fast_table_wake(&mut self) {
        self.fast_table_wake_until_ms = self.mono_us() / 1000 + FAST_TABLE_WAKE_MS;
    }

    fn wait_after_read(&mut self, got_data: bool, pace_wait: &mut bool) {
        if got_data {
            if self.full_reads == 0
                && self.tuner.drained_on_partial()
                && (self.keep_reading || !self.outputs.is_empty())
            {
                // Non-full Linux DVR read already hit EAGAIN; pace directly without a wasted retry.
                self.poll_backoff = false;
                *pace_wait = false;
                self.wait_commands(self.pace_duration());
                return;
            }
            // Pace the first empty-read wait after a partial-buffer burst via IDLE_POLL.
            *pace_wait = self.full_reads == 0;
        } else if std::mem::take(pace_wait) && (self.keep_reading || !self.outputs.is_empty()) {
            self.poll_backoff = false;
            self.wait_commands(self.pace_duration());
        } else {
            self.wait_when_idle();
        }
    }

    fn run(mut self) {
        let mut pace_wait = false;
        while self.running {
            while let Ok(command) = self.commands.try_recv() {
                self.dec_pending_commands();
                self.handle(command);
            }
            if !self.running {
                break;
            }
            let got_data = (self.keep_reading || !self.outputs.is_empty()) && self.read_once();
            self.timers();
            self.flush_queues();
            self.sync_bandwidth();
            self.wait_after_read(got_data, &mut pace_wait);
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Tune {
                params,
                reply,
                seq,
                cancelled,
            } => {
                let stale = cancelled.load(Ordering::SeqCst)
                    || seq.is_some_and(|s| s != self.issued_tune_seq.load(Ordering::SeqCst));
                if stale {
                    ms_log::log!(
                        "adapter {} skipping stale/cancelled tune",
                        self.config.adapter_id
                    );
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(TunerError::Backend(-500)));
                    }
                    return;
                }
                {
                    let mut generation = lock_counter(&self.tune_generation);
                    *generation = generation.wrapping_add(1);
                }
                let result = self.tuner.tune(&params);
                match reply {
                    Some(reply) => {
                        let _ = reply.send(result);
                    }
                    None => {
                        if let Err(error) = result {
                            self.send_event(Event::TunerError(error.to_string()));
                        }
                    }
                }
                self.tune = *params;
                // adapter.cpp:1074-1135: a tune restarts the new-transponder wait.
                self.buf.clear();
                self.cc_checked = 0;
                self.wait_new_stream = true;
                self.tune_time_ms = Some(self.mono_us() / 1000);
                // The first poll after a tune reports the lock state.
                self.diag_tuned = true;
                self.diag_lock = None;
                // adapter.cpp:1092-1097: a tune resets status, strength, snr and db
                // until the next reading; the session drops its stored reading too.
                self.signal_read = false;
                self.reported_signal = None;
                self.last_signal_ms = None;
                {
                    let cc = self.continuity.errors();
                    self.last_health_cc = cc;
                    self.last_health_locked = None;
                    let mut health = lock_counter(&self.input_health);
                    health.current_locked = None;
                    health.unlock_seq = health.unlock_seq.wrapping_add(1);
                    health.cc_errors = cc;
                }
                self.send_event(Event::Signal(None));
                self.update_tuner_pids();
            }
            Command::Standby => self.standby_if_idle(),
            Command::StartOutput {
                stream_id,
                epoch,
                mut output,
                pids,
                setup_age_ms,
            } => {
                let now = self.mono_us() / 1000;
                // streams_add set `wtime`/`rtcp_wtime` at SETUP
                // (stream.cpp:630-636); the output starts at PLAY.
                output.set_clocks(now.saturating_sub(setup_age_ms));
                // Log lines use `sid->sid` (stream.cpp:785,838,845,...).
                output.set_stream_id(stream_id);
                let stats = output.stats();
                if let Some(prev) = self.outputs.insert(
                    stream_id,
                    Subscriber {
                        epoch,
                        output: *output,
                        pids,
                        last_timer_ms: now,
                    },
                ) {
                    self.fold_removed_output_bandwidth(stream_id, &prev.output.stats());
                }
                self.bandwidth_marks.remove(&stream_id);
                self.latest_stats
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(stream_id, stats);
                self.update_tuner_pids();
            }
            Command::SetSsrc { stream_id, ssrc } => {
                if let Some(subscriber) = self.outputs.get_mut(&stream_id) {
                    subscriber.output.set_ssrc(ssrc);
                    self.latest_stats
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(stream_id, subscriber.output.stats());
                }
            }
            Command::SetPids { stream_id, pids } => {
                if let Some(subscriber) = self.outputs.get_mut(&stream_id) {
                    subscriber.pids = pids;
                    self.update_tuner_pids();
                }
            }
            Command::SetBasePids(pids) => {
                self.base_pids = pids;
                self.update_tuner_pids();
            }
            Command::StopOutput(stream_id) => {
                if let Some(subscriber) = self.outputs.remove(&stream_id) {
                    self.latest_stats
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&stream_id);
                    let mut output = subscriber.output;
                    // stream.cpp:376,385: the UDP sockets close_stream forces
                    // shut. (StopOutput also runs for a transport change.)
                    output.log_closing_sockets();
                    // close_stream drops queued bytes up to the next RTSP
                    // header before the pending reply (stream.cpp:374).
                    output.set_flush_enqueued_data();
                    let _ = output.flush_queue();
                    let stats = output.stats();
                    self.fold_removed_output_bandwidth(stream_id, &stats);
                    let _ =
                        self.events
                            .send(Event::OutputStopped(stream_id, stats, subscriber.epoch));
                    self.update_tuner_pids();
                    self.standby_if_idle();
                    #[cfg(feature = "diag-log")]
                    {
                        let now = self.mono_us() / 1000;
                        self.log_idle_pids("stream_stop", now);
                    }
                }
            }
            Command::WritePriority { stream_id, data } => {
                let failed = self
                    .outputs
                    .get_mut(&stream_id)
                    .is_some_and(|subscriber| subscriber.output.write_priority(&data).is_err());
                if failed {
                    self.close(stream_id);
                }
            }
            Command::ReplaceUdpSockets {
                stream_id,
                rtp,
                rtcp,
                send_buffer,
            } => {
                if let Some(subscriber) = self.outputs.get_mut(&stream_id) {
                    if let Err(error) =
                        subscriber
                            .output
                            .replace_udp_sockets(rtp, rtcp, send_buffer)
                    {
                        ms_log::log!(
                            "cannot change the transport of sid {}: {}",
                            stream_id,
                            error
                        );
                    } else {
                        self.latest_stats
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(stream_id, subscriber.output.stats());
                    }
                }
            }
            Command::SetThreshold(threshold) => self.threshold_ms = threshold,
            Command::SetSectionPids(pids) => {
                self.section_pids = pids;
                self.arm_fast_table_wake();
            }
            Command::SetPsiPids(pids) => {
                self.tuner.set_section_pids(&pids);
                self.arm_fast_table_wake();
            }
            Command::KeepReading(on) => self.keep_reading = on,
            Command::SetFastTableWake(on) => self.always_fast_table_wake = on,
            Command::Query { stream_id, reply } => {
                let stats = self
                    .outputs
                    .get(&stream_id)
                    .map(|subscriber| subscriber.output.stats());
                if let Some(stats) = stats {
                    self.latest_stats
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(stream_id, stats);
                }
                let _ = reply.send(stats);
            }
            Command::Stop => {
                self.force_sync_bandwidth();
                self.running = false;
            }
        }
    }

    fn fold_removed_output_bandwidth(&mut self, stream_id: StreamId, stats: &OutputStats) {
        if let Some(mut mark) = self.bandwidth_marks.remove(&stream_id)
            && let Some(bandwidth) = &self.bandwidth
        {
            fold_stream_bandwidth(bandwidth, &mut mark, stats);
        }
    }

    /// Folds output counters into the process-wide bandwidth window at most every [`BW_SYNC_MS`].
    fn sync_bandwidth(&mut self) {
        if self.bandwidth.is_none() {
            return;
        }
        let now = self.mono_us() / 1000;
        if now - self.last_bw_sync_ms < BW_SYNC_MS {
            return;
        }
        self.last_bw_sync_ms = now;
        self.force_sync_bandwidth();
    }

    fn force_sync_bandwidth(&mut self) {
        let Some(bandwidth) = self.bandwidth.clone() else {
            return;
        };
        for (stream_id, subscriber) in &self.outputs {
            let stats = subscriber.output.stats();
            let mark = self
                .bandwidth_marks
                .entry(*stream_id)
                .or_insert((0, 0, 0, 0, 0));
            fold_stream_bandwidth(&bandwidth, mark, &stats);
        }
        self.bandwidth_marks
            .retain(|stream_id, _| self.outputs.contains_key(stream_id));
        bandwidth.calculate();
    }

    fn update_tuner_pids(&mut self) {
        self.arm_fast_table_wake();
        // The scheduler owns the adapter table (defaults included); outputs add
        // their own PIDs so a START between two scheduler updates keeps them.
        let mut pids = self.base_pids.clone();
        for subscriber in self.outputs.values() {
            pids.extend(subscriber.pids.iter());
        }
        // adapter.cpp:997: the scheduler opens the emulated pids instead; the
        // data plane keeps PID_ALL, so check_cc stays off as in stream.cpp:899.
        let mut tuner_pids = pids.clone();
        if self.config.emulate_pids_all {
            tuner_pids.remove(PID_ALL);
        }
        if let Err(error) = self.tuner.set_pids(&tuner_pids) {
            self.send_event(Event::TunerError(error.to_string()));
            return;
        }
        self.continuity.retain_pids(&pids);
        self.active_pids = pids;
    }

    fn read_once(&mut self) -> bool {
        let started = Instant::now();
        // The satipc driver raises this when PLAY follows a tune
        // (src_satipc.cpp:211-216); read_dmx's new-stream flush follows.
        if self.tuner.take_wait_new_stream() {
            self.wait_new_stream = true;
        }
        let read = match self.tuner.read(&mut self.buf) {
            Ok(read) => {
                if self.tuner.take_status_refreshed() {
                    self.signal_read = true;
                }
                read
            }
            Err(error) => {
                self.poll_backoff = true;
                self.send_event(Event::TunerError(error.to_string()));
                return false;
            }
        };
        if read > 0 {
            self.poll_backoff = false;
        }
        // stream.cpp:1172,1193-1194: `bw_dmx += rlen`, `nsecs += ...`, `reads++`.
        if read > 0
            && !self.keep_reading
            && let Some(bandwidth) = &self.bandwidth
        {
            bandwidth.record_read(read, started.elapsed().as_micros() as i64);
        }
        let now = self.mono_us() / 1000;
        if read == 0 {
            // A replay at EOF never reads again, so a pending batch leaves after 40 ms.
            if !self.wait_new_stream
                && !self.buf.is_empty()
                && now - self.last_send_ms > FORCE_SEND_MS
            {
                self.process(now);
            }
            return false;
        }
        // stream.cpp:1216-1219: `cnt` counts consecutive full-buffer reads.
        if read == self.buf.capacity_packets() * DVB_FRAME {
            self.full_reads += 1;
        } else {
            self.full_reads = 0;
        }
        // read_dmx's new-stream flush (src_stream.cpp:1241-1259).
        if !self.after_read(now) {
            return true;
        }
        let since = now - self.last_send_ms;
        let send = since > self.threshold_ms;
        let force = since > FORCE_SEND_MS
            || since > 4 * self.threshold_ms
            || self.buf.remaining_bytes() <= 7 * DVB_FRAME;
        // stream.cpp:1269 (`LOGM` under `#define DEFAULT_LOG LOG_DMX`).
        ms_log::logl!(
            ms_log::LOG_DMX,
            "read_dmx send={}, force_send={}, cnt {} called for adapter {} -> {} out of {} bytes read, {} ms ago ({} {})",
            u8::from(send),
            u8::from(force),
            self.full_reads,
            self.config.adapter_id,
            read,
            self.buf.capacity_packets() * DVB_FRAME,
            since,
            now,
            self.last_send_ms
        );
        if send || force {
            self.process(now);
        }
        true
    }

    /// Applies the post-tune filter and continuity check to freshly read data
    /// (`read_dmx`, stream.cpp:1205-1245). Returns `false` when the whole read
    /// was dropped while waiting for the new transponder.
    fn after_read(&mut self, now_ms: i64) -> bool {
        if self.wait_new_stream {
            // The window starts at the tune, or at the first read when the
            // tuner raised the hook (src_stream.cpp:1241-1259).
            let tune_time = *self.tune_time_ms.get_or_insert(now_ms);
            let elapsed = now_ms - tune_time;
            match post_tune_filter(self.buf.as_bytes(), &mut self.wait_transponder_id, elapsed) {
                Some(offset) => {
                    self.buf.discard_front(offset);
                    self.cc_checked = self.cc_checked.saturating_sub(offset);
                }
                None => {
                    // stream.cpp:1249 (`LOGM` under `#define DEFAULT_LOG LOG_DMX`).
                    ms_log::logl!(
                        ms_log::LOG_DMX,
                        "Flushing adapter {} buffer of {} bytes after the tune {} ms ago",
                        self.config.adapter_id,
                        self.buf.len(),
                        elapsed
                    );
                    self.buf.clear();
                    self.cc_checked = 0;
                    return false;
                }
            }
            self.tune_time_ms = None;
            self.wait_new_stream = false;
        }
        let checked = self.cc_checked.min(self.buf.len()) / DVB_FRAME * DVB_FRAME;
        self.continuity
            .check_buffer(&self.buf.as_bytes()[checked..], &self.active_pids);
        self.cc_checked = self.buf.len();
        let cc = self.continuity.errors();
        if cc != self.last_health_cc {
            self.last_health_cc = cc;
            lock_counter(&self.input_health).cc_errors = cc;
        }
        true
    }

    fn process(&mut self, now_ms: i64) {
        // stream.cpp:1167-1177: `ms_ago` is relative to the previous
        // process_dmx, which `last_send_ms` tracks.
        let ms_ago = now_ms - self.last_send_ms;
        ms_log::logl!(
            ms_log::LOG_DMX,
            "process_dmx start called for adapter {} -> {} out of {} bytes read, {} ms ago",
            self.config.adapter_id,
            self.buf.len(),
            self.buf.capacity_packets() * DVB_FRAME,
            ms_ago
        );
        self.last_send_ms = now_ms;
        self.tap_sections(now_ms);
        for stage in &mut self.stages {
            self.buf
                .with_vec(|buf, capacity| stage.process_buf(buf, capacity));
        }
        let mono = self.mono_us();
        let mut closed = Vec::new();
        for (stream_id, subscriber) in &mut self.outputs {
            let result =
                subscriber
                    .output
                    .process(self.buf.as_bytes(), &subscriber.pids, now_ms, mono);
            if result.is_err() {
                closed.push(*stream_id);
            }
        }
        self.buf.clear();
        self.cc_checked = 0;
        for stream_id in closed {
            self.close(stream_id);
        }
        if !self.outputs.is_empty() {
            self.sync_latest_stats();
        }
    }

    /// Copies packets on filtered PIDs for the control plane's section filters.
    fn tap_sections(&mut self, now_ms: i64) {
        if self.section_pids.is_empty() {
            return;
        }
        let mut tapped = Vec::new();
        for packet in self.buf.packets() {
            let pid = (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
            if packet[0] == 0x47 && self.section_pids.contains_exact(pid) {
                tapped.extend_from_slice(packet);
            }
        }
        if !tapped.is_empty()
            && atomic_inc_below(&self.pending_table_batches, MAX_PENDING_TABLE_BATCHES)
        {
            let generation = *lock_counter(&self.tune_generation);
            let event = Event::TablePackets {
                generation,
                packets: tapped,
            };
            // Steady-state PAT/PMT/SDT rides the control tick; zaps and DVBAPI wake immediately.
            let sent = if self.always_fast_table_wake || now_ms <= self.fast_table_wake_until_ms {
                self.send_event(event)
            } else {
                self.events.send(event).is_ok()
            };
            if !sent {
                atomic_dec_sat(&self.pending_table_batches);
            }
        }
    }

    fn timers(&mut self) {
        for stage in &mut self.stages {
            stage.tick();
        }
        let mono = self.mono_us();
        let now = mono / 1000;
        let signal = self.tuner.status();
        if self.signal_read {
            self.diag_status(&signal, now);
            if self.diag_tuned {
                let cc = self.continuity.errors();
                if self.last_health_locked != Some(signal.locked) || cc != self.last_health_cc {
                    let unlock = !signal.locked && self.last_health_locked != Some(false);
                    self.last_health_locked = Some(signal.locked);
                    self.last_health_cc = cc;
                    let mut health = lock_counter(&self.input_health);
                    if unlock {
                        health.unlock_seq = health.unlock_seq.wrapping_add(1);
                    }
                    health.current_locked = Some(signal.locked);
                    health.cc_errors = cc;
                }
            }
        }
        self.report_signal(signal, now);
        #[cfg(feature = "diag-log")]
        if self.outputs.is_empty()
            && !self.keep_reading
            && now - self.last_idle_pids_ms >= IDLE_PID_LOG_MS
        {
            self.log_idle_pids("idle", now);
        }
        let mut closed = Vec::new();
        let mut wall: Option<SystemTime> = None;
        let mut any_timer_fired = false;
        for (stream_id, subscriber) in &mut self.outputs {
            // stream.cpp:1337-1340: a failed send (`sid->timeout = 1`) closes now.
            if subscriber.output.forced_close() {
                closed.push(*stream_id);
                continue;
            }
            if now - subscriber.last_timer_ms <= STREAM_TIMER_MS {
                continue;
            }
            any_timer_fired = true;
            subscriber.last_timer_ms = now;
            if subscriber.output.poll_rtcp() {
                // stream.cpp:1455,1459: `rtcp_confirm` logs once per callback.
                match subscriber.output.remote_addr() {
                    Some(addr) => ms_log::log!(
                        "rtcp_confirm: called for stream sid {} from {}:{}",
                        stream_id,
                        addr.ip(),
                        u32::from(addr.port()) + 1
                    ),
                    None => {
                        ms_log::log!("rtcp_confirm: called for stream sid {} from :1", stream_id)
                    }
                }
                ms_log::logl!(
                    ms_log::LOG_STREAM,
                    "Acknowledging stream sid {} via rtcp packet",
                    stream_id
                );
                emit_event(
                    &self.events,
                    &self.event_wake,
                    Event::RtcpReceived(*stream_id),
                );
            }
            let input = DescribeInput {
                adapter_id: self.config.adapter_id,
                tune: &self.tune,
                signal: Some(signal),
                use_adapter: true,
                pids: &subscriber.pids,
            };
            let wall_now = *wall.get_or_insert_with(SystemTime::now);
            let result = subscriber.output.on_timer(now, mono, wall_now, || {
                let description = describe_adapter(&input);
                ms_log::logl!(
                    ms_log::LOG_ADAPTER,
                    "describe_adapter: sid {} aid {} => {}",
                    *stream_id,
                    input.adapter_id,
                    description
                );
                description
            });
            if result.is_err() {
                closed.push(*stream_id);
            }
        }
        for stream_id in &closed {
            self.close(*stream_id);
        }
        self.report_continuity(now);
        if (any_timer_fired || !closed.is_empty()) && !self.outputs.is_empty() {
            self.sync_latest_stats();
        }
    }

    /// Publishes the continuity error count at most once per second.
    fn report_continuity(&mut self, now_ms: i64) {
        let errors = self.continuity.adapter_ccerr();
        if errors == self.reported_cc_errors {
            return;
        }
        if self.last_cc_report_ms != 0 && now_ms - self.last_cc_report_ms < CC_REPORT_MS {
            return;
        }
        self.last_cc_report_ms = now_ms;
        self.reported_cc_errors = errors;
        self.send_event(Event::ContinuityErrors(errors));
    }

    fn flush_queues(&mut self) {
        let mut closed = Vec::new();
        let mut flushed_any = false;
        for (stream_id, subscriber) in &mut self.outputs {
            if subscriber.output.has_pending() {
                flushed_any = true;
                if subscriber.output.flush_queue().is_err() {
                    closed.push(*stream_id);
                }
            }
        }
        for stream_id in closed {
            self.close(stream_id);
        }
        if flushed_any && !self.outputs.is_empty() {
            self.sync_latest_stats();
        }
    }

    fn close(&mut self, stream_id: StreamId) {
        if let Some(subscriber) = self.outputs.remove(&stream_id) {
            self.fold_removed_output_bandwidth(stream_id, &subscriber.output.stats());
            self.latest_stats
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&stream_id);
            // The output-initiated closures below all lead to `close_stream`
            // (stream.cpp:376,385).
            subscriber.output.log_closing_sockets();
            self.send_event(Event::OutputClosed(stream_id, subscriber.epoch));
            self.update_tuner_pids();
            self.standby_if_idle();
            #[cfg(feature = "diag-log")]
            {
                let now = self.mono_us() / 1000;
                self.log_idle_pids("stream_stop", now);
            }
        }
    }

    fn standby_if_idle(&mut self) {
        if self.outputs.is_empty() && !self.keep_reading {
            self.buf.clear();
            self.buf.release_if_empty();
            self.tuner.standby();
            let cc = self.continuity.errors();
            self.last_health_cc = cc;
            self.last_health_locked = None;
            let mut health = lock_counter(&self.input_health);
            health.current_locked = None;
            health.unlock_seq = health.unlock_seq.wrapping_add(1);
            health.cc_errors = cc;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_tuner::Result as TunerResult;

    struct LockTuner;

    impl Tuner for LockTuner {
        fn tune(&mut self, _params: &TuneParams) -> TunerResult<()> {
            Ok(())
        }

        fn set_pids(&mut self, _pids: &PidSet) -> TunerResult<()> {
            Ok(())
        }

        fn status(&self) -> SignalStatus {
            SignalStatus::default()
        }

        fn read(&mut self, _buf: &mut TsBuf) -> TunerResult<usize> {
            Ok(0)
        }
    }

    fn data_plane() -> DataPlane {
        let (_commands_tx, commands) = mpsc::channel::<Command>();
        let (events, _events_rx) = mpsc::channel::<Event>();
        DataPlane::new(
            Box::new(LockTuner),
            DataPlaneConfig::default(),
            commands,
            events,
            None,
        )
    }

    #[test]
    fn lock_events_start_with_the_first_poll_after_a_tune() {
        let mut plane = data_plane();
        let unlocked = SignalStatus {
            locked: false,
            strength: 0,
            snr: 0,
            ber: 0,
            db: SignalStatus::DB_UNKNOWN,
            status_valid: true,
        };
        // No tune yet: the poll is not reported.
        plane.diag_status(&unlocked, 0);
        plane.diag_status(&unlocked, 10);
        assert_eq!(plane.diag_lock, None, "untuned adapters stay quiet");

        // The first poll after a tune reports the state, even unlocked.
        plane.handle(Command::Tune {
            params: Box::new(TuneParams::default()),
            reply: None,
            seq: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        plane.diag_status(&unlocked, 20);
        assert_eq!(plane.diag_lock, Some(false));

        // Then only a change emits.
        let locked = SignalStatus {
            locked: true,
            ..unlocked
        };
        plane.diag_status(&locked, 30);
        assert_eq!(plane.diag_lock, Some(true));
        plane.diag_status(&locked, 40);
        assert_eq!(plane.diag_lock, Some(true));
    }

    fn signal_plane() -> (DataPlane, mpsc::Receiver<Event>) {
        let (_commands_tx, commands) = mpsc::channel::<Command>();
        let (events, events_rx) = mpsc::channel::<Event>();
        let plane = DataPlane::new(
            Box::new(LockTuner),
            DataPlaneConfig::default(),
            commands,
            events,
            None,
        );
        (plane, events_rx)
    }

    // ad->strength etc. are reported only from a reading taken after a tune, at
    // most once per second, and a tune clears the previous reading.
    #[test]
    fn signal_events_follow_tunes_and_are_rate_limited() {
        let (mut plane, events) = signal_plane();
        let locked = SignalStatus {
            locked: true,
            strength: 200,
            snr: 120,
            ber: 3,
            db: 1234,
            status_valid: true,
        };
        let changed = SignalStatus {
            strength: 90,
            ..locked
        };

        // Untuned: a read happens but the status is not a measurement yet.
        plane.read_once();
        plane.report_signal(locked, 0);
        assert!(events.try_recv().is_err(), "no report before a tune");

        plane.handle(Command::Tune {
            params: Box::new(TuneParams::default()),
            reply: None,
            seq: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        assert_eq!(events.try_recv(), Ok(Event::Signal(None)), "a tune clears");

        // Tuned but no read since the tune: the cached status is still the default.
        plane.report_signal(locked, 100);
        assert!(events.try_recv().is_err(), "no report before a read");

        plane.read_once();
        plane.report_signal(locked, 100);
        assert_eq!(events.try_recv(), Ok(Event::Signal(Some(locked))));
        plane.report_signal(locked, 200);
        assert!(
            events.try_recv().is_err(),
            "an unchanged reading is not repeated"
        );

        plane.report_signal(changed, 500);
        assert!(
            events.try_recv().is_err(),
            "a change inside one second waits"
        );
        plane.report_signal(changed, 1_100);
        assert_eq!(events.try_recv(), Ok(Event::Signal(Some(changed))));
    }

    fn pat(tsid: u16) -> [u8; DVB_FRAME] {
        let mut packet = [0xff; DVB_FRAME];
        packet[0] = 0x47;
        packet[1] = 0x40;
        packet[2] = 0x00;
        packet[8] = (tsid >> 8) as u8;
        packet[9] = tsid as u8;
        packet
    }

    #[test]
    fn new_transponder_keeps_its_suffix() {
        let mut data = Vec::new();
        data.extend_from_slice(&pat(1));
        data.extend_from_slice(&pat(1));
        data.extend_from_slice(&pat(2));
        data.extend_from_slice(&pat(2));
        let mut id: i32 = 1;
        let position = check_new_transponder(&data, &mut id).expect("new transponder");
        assert_eq!(position, 2 * DVB_FRAME);
        assert_eq!(id, 2);
        // The caller drops the prefix and keeps the matching PAT and its suffix.
        let suffix = &data[position..];
        assert_eq!(suffix.len(), 2 * DVB_FRAME);
        assert_eq!(u16::from(suffix[8]) * 256 + u16::from(suffix[9]), 2);
        // An already-recorded transponder is not new.
        assert_eq!(check_new_transponder(suffix, &mut id), None);
    }

    struct DeferredStatusTuner {
        reads: std::sync::Arc<Mutex<u64>>,
        refresh_on_read: u64,
        status: SignalStatus,
        refreshed: bool,
        polls: std::sync::Arc<Mutex<u64>>,
        poll_mode: WaitReadable,
        error_on_read: Option<u64>,
        scripted_reads: Vec<usize>,
        alternate_small_reads: bool,
        poll_sleep: Duration,
        poll_reads: std::sync::Arc<Mutex<Vec<u64>>>,
        read_notify: Option<Sender<u64>>,
        poll_notify: Option<Sender<u64>>,
    }

    impl DeferredStatusTuner {
        fn new(
            reads: std::sync::Arc<Mutex<u64>>,
            polls: std::sync::Arc<Mutex<u64>>,
            poll_mode: WaitReadable,
        ) -> Self {
            Self {
                reads,
                refresh_on_read: 1,
                status: SignalStatus::default(),
                refreshed: false,
                polls,
                poll_mode,
                error_on_read: None,
                scripted_reads: Vec::new(),
                alternate_small_reads: false,
                poll_sleep: Duration::ZERO,
                poll_reads: std::sync::Arc::new(Mutex::new(Vec::new())),
                read_notify: None,
                poll_notify: None,
            }
        }
    }

    impl Tuner for DeferredStatusTuner {
        fn tune(&mut self, _params: &TuneParams) -> TunerResult<()> {
            self.status = SignalStatus {
                locked: false,
                status_valid: false,
                ..SignalStatus::default()
            };
            self.refreshed = false;
            Ok(())
        }

        fn set_pids(&mut self, _pids: &PidSet) -> TunerResult<()> {
            Ok(())
        }

        fn status(&self) -> SignalStatus {
            self.status
        }

        fn take_status_refreshed(&mut self) -> bool {
            std::mem::take(&mut self.refreshed)
        }

        fn wait_readable(&mut self, _timeout: Duration) -> WaitReadable {
            let poll_count = {
                let mut p = lock_counter(&self.polls);
                *p += 1;
                *p
            };
            let current_reads = *lock_counter(&self.reads);
            self.poll_reads
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(current_reads);
            if let Some(tx) = &self.poll_notify {
                let _ = tx.send(poll_count);
            }
            if !self.poll_sleep.is_zero() {
                thread::sleep(self.poll_sleep);
            }
            self.poll_mode
        }

        fn read(&mut self, buf: &mut TsBuf) -> TunerResult<usize> {
            let count = {
                let mut r = lock_counter(&self.reads);
                *r += 1;
                *r
            };
            if let Some(tx) = &self.read_notify {
                let _ = tx.send(count);
            }
            if self.error_on_read == Some(count) {
                return Err(TunerError::Io(io::Error::from_raw_os_error(75)));
            }
            if count >= self.refresh_on_read {
                self.status = SignalStatus::locked(210, 180);
                self.refreshed = true;
            }
            let idx = (count - 1) as usize;
            let packets = if idx < self.scripted_reads.len() {
                self.scripted_reads[idx]
            } else if self.alternate_small_reads && count % 2 == 1 {
                1
            } else {
                0
            };
            let mut written = 0;
            for _ in 0..packets {
                written += buf.push_data(&pat(1));
            }
            Ok(written)
        }
    }

    #[test]
    fn no_signal_or_lock_report_before_first_refresh_and_no_read_without_session() {
        // Spawn a real DataPlane thread with no outputs and `!keep_reading` to exercise the `:892` guard.
        let spawn_reads = std::sync::Arc::new(Mutex::new(0u64));
        let spawn_polls = std::sync::Arc::new(Mutex::new(0u64));
        let spawn_tuner = DeferredStatusTuner::new(
            std::sync::Arc::clone(&spawn_reads),
            std::sync::Arc::clone(&spawn_polls),
            WaitReadable::Ready,
        );
        let idle_handle = AdapterHandle::spawn(Box::new(spawn_tuner), DataPlaneConfig::default())
            .expect("spawn idle");
        let (reply_tx, reply_rx) = mpsc::channel();
        idle_handle.send(Command::Tune {
            params: Box::new(TuneParams::default()),
            reply: Some(reply_tx),
            seq: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        assert!(
            reply_rx
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .is_ok()
        );
        thread::sleep(Duration::from_millis(65));
        drop(idle_handle);
        assert_eq!(
            *lock_counter(&spawn_reads),
            0,
            "DataPlane::run skips read() without outputs or keep_reading"
        );
        assert_eq!(
            *lock_counter(&spawn_polls),
            0,
            "DataPlane::run skips wait_readable() without outputs or keep_reading"
        );

        let (_cmd_tx, commands) = mpsc::channel::<Command>();
        let (events_tx, events_rx) = mpsc::channel::<Event>();
        let reads = std::sync::Arc::new(Mutex::new(0u64));
        let polls = std::sync::Arc::new(Mutex::new(0u64));
        let mut tuner = DeferredStatusTuner::new(
            std::sync::Arc::clone(&reads),
            std::sync::Arc::clone(&polls),
            WaitReadable::TimedOut,
        );
        tuner.refresh_on_read = 2;
        let mut plane = DataPlane::new(
            Box::new(tuner),
            DataPlaneConfig::default(),
            commands,
            events_tx,
            None,
        );
        plane.handle(Command::Tune {
            params: Box::new(TuneParams::default()),
            reply: None,
            seq: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        assert!(matches!(events_rx.try_recv(), Ok(Event::Signal(None))));

        // First active read skips status refresh: neither `diag_lock` nor `Event::Signal` fires.
        plane.read_once();
        plane.timers();
        assert_eq!(plane.diag_lock, None, "no false lock loss on skipped tick");
        assert!(events_rx.try_recv().is_err());

        // Second active read refreshes status even with 0 TS bytes: both report now.
        plane.read_once();
        plane.timers();
        assert_eq!(plane.diag_lock, Some(true));
        assert!(matches!(
            events_rx.try_recv(),
            Ok(Event::Signal(Some(s))) if s.locked && s.strength == 210
        ));
    }

    #[test]
    fn repeated_small_reads_with_ready_tuner_pace_without_wait_readable() {
        let reads = std::sync::Arc::new(Mutex::new(0u64));
        let polls = std::sync::Arc::new(Mutex::new(0u64));
        let (read_tx, read_rx) = mpsc::channel();
        let mut tuner = DeferredStatusTuner::new(
            std::sync::Arc::clone(&reads),
            std::sync::Arc::clone(&polls),
            WaitReadable::Ready,
        );
        tuner.alternate_small_reads = true;
        tuner.read_notify = Some(read_tx);
        let handle =
            AdapterHandle::spawn(Box::new(tuner), DataPlaneConfig::default()).expect("spawn");
        let started = Instant::now();
        handle.send(Command::KeepReading(true));
        while read_rx.recv_timeout(Duration::from_secs(2)).unwrap() < 6 {}
        thread::sleep(Duration::from_millis(40));
        drop(handle);
        let elapsed = started.elapsed();

        let poll_cnt = *lock_counter(&polls);
        let paced_waits = *lock_counter(&reads) / 2;
        let max_waits = (elapsed.as_millis() as u64 / IDLE_POLL.as_millis() as u64) + 5;
        assert_eq!(poll_cnt, 0, "small-read bursts must not call wait_readable");
        assert!(
            (3..=max_waits).contains(&paced_waits),
            "paced waits bounded by elapsed time ({paced_waits} in {elapsed:?}, max {max_waits})"
        );
    }

    #[test]
    fn full_buffer_read_uses_wait_readable_without_paced_wait() {
        let reads = std::sync::Arc::new(Mutex::new(0u64));
        let polls = std::sync::Arc::new(Mutex::new(0u64));
        let (poll_tx, poll_rx) = mpsc::channel();
        let mut tuner = DeferredStatusTuner::new(
            std::sync::Arc::clone(&reads),
            std::sync::Arc::clone(&polls),
            WaitReadable::TimedOut,
        );
        tuner.scripted_reads = vec![4];
        tuner.poll_sleep = Duration::from_millis(10);
        tuner.poll_notify = Some(poll_tx);
        let poll_reads = std::sync::Arc::clone(&tuner.poll_reads);
        let cfg = DataPlaneConfig {
            adapter_buffer: 4 * DVB_FRAME,
            ..DataPlaneConfig::default()
        };
        let handle = AdapterHandle::spawn(Box::new(tuner), cfg).expect("spawn");
        handle.send(Command::KeepReading(true));
        assert!(poll_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        drop(handle);

        let recorded = poll_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(!recorded.is_empty(), "wait_readable must be called");
        assert_eq!(
            recorded[0], 2,
            "wait_readable runs immediately on the empty read after a full-buffer read"
        );
    }

    #[test]
    fn silence_after_data_paces_once_then_uses_wait_readable() {
        let reads = std::sync::Arc::new(Mutex::new(0u64));
        let polls = std::sync::Arc::new(Mutex::new(0u64));
        let (poll_tx, poll_rx) = mpsc::channel();
        let mut tuner = DeferredStatusTuner::new(
            std::sync::Arc::clone(&reads),
            std::sync::Arc::clone(&polls),
            WaitReadable::TimedOut,
        );
        tuner.scripted_reads = vec![1];
        tuner.poll_sleep = Duration::from_millis(10);
        tuner.poll_notify = Some(poll_tx);
        let poll_reads = std::sync::Arc::clone(&tuner.poll_reads);
        let handle =
            AdapterHandle::spawn(Box::new(tuner), DataPlaneConfig::default()).expect("spawn");
        handle.send(Command::KeepReading(true));
        while poll_rx.recv_timeout(Duration::from_secs(2)).unwrap() < 2 {}
        drop(handle);

        let recorded = poll_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(
            recorded.len() >= 2,
            "expected at least two wait_readable calls: {recorded:?}"
        );
        assert_eq!(
            recorded[0], 3,
            "read 2 paced via IDLE_POLL; read 3 was the first to call wait_readable"
        );
        assert_eq!(recorded[1], 4, "subsequent silent reads use wait_readable");
    }

    #[test]
    fn silence_from_start_uses_wait_readable_only() {
        let reads = std::sync::Arc::new(Mutex::new(0u64));
        let polls = std::sync::Arc::new(Mutex::new(0u64));
        let (poll_tx, poll_rx) = mpsc::channel();
        let mut tuner = DeferredStatusTuner::new(
            std::sync::Arc::clone(&reads),
            std::sync::Arc::clone(&polls),
            WaitReadable::TimedOut,
        );
        tuner.poll_sleep = Duration::from_millis(10);
        tuner.poll_notify = Some(poll_tx);
        let poll_reads = std::sync::Arc::clone(&tuner.poll_reads);
        let handle =
            AdapterHandle::spawn(Box::new(tuner), DataPlaneConfig::default()).expect("spawn");
        handle.send(Command::KeepReading(true));
        while poll_rx.recv_timeout(Duration::from_secs(2)).unwrap() < 2 {}
        drop(handle);

        let recorded = poll_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(
            recorded.len() >= 2,
            "expected wait_readable calls: {recorded:?}"
        );
        assert_eq!(recorded[0], 1, "first empty read calls wait_readable");
        assert_eq!(recorded[1], 2, "second empty read calls wait_readable");
    }

    #[test]
    fn pollerr_backs_off_and_runs_next_read_on_mock_tuner() {
        let reads = std::sync::Arc::new(Mutex::new(0u64));
        let polls = std::sync::Arc::new(Mutex::new(0u64));
        let (poll_tx, poll_rx) = mpsc::channel();
        let mut tuner = DeferredStatusTuner::new(
            std::sync::Arc::clone(&reads),
            std::sync::Arc::clone(&polls),
            WaitReadable::ErrOrHup,
        );
        tuner.error_on_read = Some(1);
        tuner.poll_notify = Some(poll_tx);
        let poll_reads = std::sync::Arc::clone(&tuner.poll_reads);
        let handle =
            AdapterHandle::spawn(Box::new(tuner), DataPlaneConfig::default()).expect("spawn");
        let started = Instant::now();
        handle.send(Command::KeepReading(true));
        while poll_rx.recv_timeout(Duration::from_secs(2)).unwrap() < 2 {}
        thread::sleep(Duration::from_millis(30));
        drop(handle);
        let elapsed = started.elapsed();

        let read_cnt = *lock_counter(&reads);
        let poll_cnt = *lock_counter(&polls);
        let max_polls = (elapsed.as_millis() as u64 / IDLE_POLL.as_millis() as u64) + 5;
        let recorded = poll_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(read_cnt >= 3, "next read after ErrOrHup ran ({read_cnt})");
        assert!(
            (2..=max_polls).contains(&poll_cnt),
            "ErrOrHup backed off via IDLE_POLL ({poll_cnt} polls in {elapsed:?}, max {max_polls})"
        );
        assert_eq!(recorded[0], 2, "read 1 overflow backed off before polling");
        assert_eq!(
            recorded[1], 4,
            "read 3 ran immediately after ErrOrHup and backed off before read 4 polled"
        );
    }

    #[test]
    fn read_err_while_pacing_pending_waits_one_idle_poll_and_does_not_spin() {
        let reads = std::sync::Arc::new(Mutex::new(0u64));
        let polls = std::sync::Arc::new(Mutex::new(0u64));
        let (poll_tx, poll_rx) = mpsc::channel();
        let mut tuner = DeferredStatusTuner::new(
            std::sync::Arc::clone(&reads),
            std::sync::Arc::clone(&polls),
            WaitReadable::Ready,
        );
        tuner.scripted_reads = vec![1];
        tuner.error_on_read = Some(2);
        tuner.poll_notify = Some(poll_tx);
        let poll_reads = std::sync::Arc::clone(&tuner.poll_reads);
        let handle =
            AdapterHandle::spawn(Box::new(tuner), DataPlaneConfig::default()).expect("spawn");
        let started = Instant::now();
        handle.send(Command::KeepReading(true));
        while poll_rx.recv_timeout(Duration::from_secs(2)).unwrap() < 2 {}
        thread::sleep(Duration::from_millis(30));
        drop(handle);
        let elapsed = started.elapsed();

        let read_cnt = *lock_counter(&reads);
        let poll_cnt = *lock_counter(&polls);
        let max_polls = (elapsed.as_millis() as u64 / IDLE_POLL.as_millis() as u64) + 5;
        let recorded = poll_reads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert!(read_cnt >= 4, "next read after error ran ({read_cnt})");
        assert!(
            (2..=max_polls).contains(&poll_cnt),
            "loop did not spin ({poll_cnt} polls in {elapsed:?}, max {max_polls})"
        );
        assert_eq!(
            recorded[0], 3,
            "error on read 2 waited one IDLE_POLL, then read 3 ran and called wait_readable"
        );
        assert_eq!(
            recorded[1], 5,
            "read 4 ran after Ready and backed off before read 5 polled"
        );
    }

    #[test]
    fn command_sent_during_paced_wait_is_handled_in_that_wait() {
        let (cmd_tx, commands) = mpsc::channel::<Command>();
        let (events_tx, _events_rx) = mpsc::channel::<Event>();
        let reads = std::sync::Arc::new(Mutex::new(0u64));
        let polls = std::sync::Arc::new(Mutex::new(0u64));
        let mut tuner = DeferredStatusTuner::new(
            std::sync::Arc::clone(&reads),
            std::sync::Arc::clone(&polls),
            WaitReadable::Ready,
        );
        tuner.scripted_reads = vec![1];
        let mut plane = DataPlane::new(
            Box::new(tuner),
            DataPlaneConfig::default(),
            commands,
            events_tx,
            None,
        );
        plane.keep_reading = true;
        let mut pace_wait = false;
        assert!(plane.read_once());
        plane.wait_after_read(true, &mut pace_wait);
        assert!(pace_wait, "partial read arms pacing");
        assert_eq!(*lock_counter(&reads), 1);

        let (reply_tx, reply_rx) = mpsc::channel();
        cmd_tx
            .send(Command::Tune {
                params: Box::new(TuneParams::default()),
                reply: Some(reply_tx),
                seq: None,
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap();
        plane.wait_after_read(false, &mut pace_wait);

        assert!(!pace_wait, "paced wait consumed");
        assert!(
            matches!(reply_rx.try_recv(), Ok(Ok(()))),
            "command handled inside the paced wait"
        );
        assert_eq!(*lock_counter(&reads), 1, "tuner saw no further read");
        assert_eq!(*lock_counter(&polls), 0, "wait_readable was not called");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pollerr_runs_immediate_read_then_backs_off_on_linux_dvb_tuner() {
        use ms_tuner::linux_dvb::{
            AdapterState, DemuxFd, DtvProperty, DtvStat, DvbDevice, FrontendInfo, LinuxDvbTuner,
            MiniCmd, PesOutput, SecDevice, Tone, Voltage,
        };

        struct ErrLoopDevice {
            polls: std::sync::Arc<Mutex<u64>>,
            reads: std::sync::Arc<Mutex<u64>>,
            overflow_first: bool,
        }

        impl SecDevice for ErrLoopDevice {
            fn set_tone(&mut self, _: Tone) -> io::Result<()> {
                Ok(())
            }
            fn set_voltage(&mut self, _: Voltage) -> io::Result<()> {
                Ok(())
            }
            fn send_master_cmd(
                &mut self,
                _: &ms_tuner::linux_dvb::DiseqcMessage,
            ) -> io::Result<()> {
                Ok(())
            }
            fn send_burst(&mut self, _: MiniCmd) -> io::Result<()> {
                Ok(())
            }
            fn sleep_ms(&mut self, _: i32) {}
        }

        impl DvbDevice for ErrLoopDevice {
            fn frontend_open(&self) -> bool {
                true
            }
            fn set_properties(&mut self, _: &[DtvProperty]) -> io::Result<()> {
                Ok(())
            }
            fn get_stats(&mut self) -> io::Result<[DtvStat; 3]> {
                Err(io::ErrorKind::Unsupported.into())
            }
            fn enum_delsys(&mut self) -> io::Result<Vec<u32>> {
                Ok(vec![])
            }
            fn get_info(&mut self) -> io::Result<FrontendInfo> {
                Err(io::ErrorKind::Unsupported.into())
            }
            fn get_event(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::WouldBlock.into())
            }
            fn read_status(&mut self) -> io::Result<i32> {
                Ok(0)
            }
            fn read_ber(&mut self) -> io::Result<u32> {
                Ok(0)
            }
            fn read_signal_strength(&mut self) -> io::Result<u16> {
                Ok(0)
            }
            fn read_snr(&mut self) -> io::Result<u16> {
                Ok(0)
            }
            fn stream_fd(&self) -> DemuxFd {
                DemuxFd(7)
            }
            fn open_demux(&mut self) -> io::Result<DemuxFd> {
                Ok(DemuxFd(8))
            }
            fn close_demux(&mut self, _: DemuxFd) {}
            fn set_pes_filter(&mut self, _: DemuxFd, _: u16, _: PesOutput) -> io::Result<()> {
                Ok(())
            }
            fn set_section_filter(&mut self, _: DemuxFd, _: u16) -> io::Result<()> {
                Ok(())
            }
            fn read_demux(&mut self, _: DemuxFd, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::WouldBlock.into())
            }
            fn add_pid(&mut self, _: DemuxFd, _: u16) -> io::Result<()> {
                Ok(())
            }
            fn remove_pid(&mut self, _: DemuxFd, _: u16) -> io::Result<()> {
                Ok(())
            }
            fn demux_stop(&mut self, _: DemuxFd) -> io::Result<()> {
                Ok(())
            }
            fn set_buffer_size(&mut self, _: DemuxFd, _: i32) -> io::Result<()> {
                Ok(())
            }
            fn set_demux_source(&mut self, _: DemuxFd, _: i32) -> io::Result<()> {
                Ok(())
            }
            fn set_proc_data(&mut self, _: i32, _: &str, _: i32) -> io::Result<()> {
                Ok(())
            }
            fn read_stream(&mut self, _: &mut [u8]) -> io::Result<usize> {
                *lock_counter(&self.reads) += 1;
                if self.overflow_first {
                    self.overflow_first = false;
                    return Err(io::Error::from_raw_os_error(75));
                }
                Err(io::ErrorKind::WouldBlock.into())
            }
            fn now_ms(&self) -> i64 {
                0
            }
            fn poll_fds(&mut self, _: &[DemuxFd], _: i32) -> WaitReadable {
                *lock_counter(&self.polls) += 1;
                WaitReadable::ErrOrHup
            }
        }

        let polls = std::sync::Arc::new(Mutex::new(0u64));
        let reads = std::sync::Arc::new(Mutex::new(0u64));
        let dev = ErrLoopDevice {
            polls: std::sync::Arc::clone(&polls),
            reads: std::sync::Arc::clone(&reads),
            overflow_first: true,
        };
        let tuner = LinuxDvbTuner::with_device(dev, AdapterState::alloc());
        let handle =
            AdapterHandle::spawn(Box::new(tuner), DataPlaneConfig::default()).expect("spawn");
        handle.send(Command::KeepReading(true));
        thread::sleep(Duration::from_millis(55));
        drop(handle);

        let poll_cnt = *lock_counter(&polls);
        let read_cnt = *lock_counter(&reads);
        assert!(read_cnt >= 2, "next read after POLLERR ran ({read_cnt})");
        assert!(
            poll_cnt <= 25,
            "persistent POLLERR backed off instead of spinning ({poll_cnt} polls in 55 ms)"
        );
    }

    #[cfg(feature = "diag-log")]
    #[test]
    fn periodic_idle_pids_log_emits_once_per_minute_when_idle() {
        use std::sync::OnceLock;

        struct LogCapture(std::sync::Arc<Mutex<Vec<String>>>);
        impl ms_log::Backend for LogCapture {
            fn timestamp(&self) -> ms_log::Timestamp {
                ms_log::Timestamp::new(1, 1, 0, 0, 0, 0)
            }
            fn syslog(&self, _: &str) {}
            fn stdout(&self, line: &str) {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(line.to_owned());
            }
        }

        static LINES: OnceLock<std::sync::Arc<Mutex<Vec<String>>>> = OnceLock::new();
        let lines = LINES.get_or_init(|| {
            let buf = std::sync::Arc::new(Mutex::new(Vec::new()));
            ms_log::init(ms_log::Config {
                log: ms_log::ALL_LOG_MODULES | ms_log::LOG_GENERAL,
                debug: 0,
                slog: 0,
                file_line: false,
                backend: Box::new(LogCapture(std::sync::Arc::clone(&buf))),
            });
            buf
        });

        struct IdleDemuxTuner(Vec<u16>);
        impl Tuner for IdleDemuxTuner {
            fn tune(&mut self, _: &TuneParams) -> TunerResult<()> {
                Ok(())
            }
            fn set_pids(&mut self, pids: &PidSet) -> TunerResult<()> {
                self.0 = pids.iter().collect();
                Ok(())
            }
            fn status(&self) -> SignalStatus {
                SignalStatus::default()
            }
            fn read(&mut self, _: &mut TsBuf) -> TunerResult<usize> {
                Ok(0)
            }
            fn open_demux_fds(&self) -> Option<Vec<(u16, u32)>> {
                Some(self.0.iter().map(|&p| (p, u32::from(p) + 300)).collect())
            }
        }

        let (_cmd_tx, commands) = mpsc::channel::<Command>();
        let (events_tx, _events_rx) = mpsc::channel::<Event>();
        let cfg = DataPlaneConfig {
            adapter_id: 6,
            ..DataPlaneConfig::default()
        };
        let mut plane = DataPlane::new(
            Box::new(IdleDemuxTuner(Vec::new())),
            cfg,
            commands,
            events_tx,
            None,
        );
        plane.handle(Command::SetBasePids(PidSet::from_pids([0u16, 17])));

        let count_idle = || {
            lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|l| l.contains("adapter 6 idle_pids (idle):"))
                .count()
        };

        // Before 60 s or while `keep_reading` is set, `timers()` does not emit the periodic idle log.
        plane.timers();
        assert_eq!(count_idle(), 0);
        plane.last_idle_pids_ms = -IDLE_PID_LOG_MS;
        plane.keep_reading = true;
        plane.timers();
        assert_eq!(count_idle(), 0);

        // Once truly idle (`outputs` empty, `!keep_reading`) and 60 s elapsed, it logs once and rate-limits.
        plane.keep_reading = false;
        plane.timers();
        assert_eq!(count_idle(), 1);
        plane.timers();
        assert_eq!(count_idle(), 1, "suppressed until another 60 s pass");

        let logged = lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .rev()
            .find(|l| l.contains("adapter 6 idle_pids (idle):"))
            .cloned()
            .unwrap();
        assert!(logged.contains("outputs=0"), "{logged}");
        assert!(logged.contains("active_pids=[0, 17]"), "{logged}");
        assert!(
            logged.contains("open_demux_fds=Some([(0, 300), (17, 317)])"),
            "{logged}"
        );
    }

    #[test]
    fn input_health_tracks_tune_lock_unlock_standby_and_continuity() {
        struct StatusTuner {
            locked: Arc<Mutex<bool>>,
        }
        impl Tuner for StatusTuner {
            fn tune(&mut self, _params: &TuneParams) -> TunerResult<()> {
                Ok(())
            }
            fn set_pids(&mut self, _pids: &PidSet) -> TunerResult<()> {
                Ok(())
            }
            fn status(&self) -> SignalStatus {
                let locked = *lock_counter(&self.locked);
                SignalStatus {
                    locked,
                    status_valid: true,
                    ..SignalStatus::default()
                }
            }
            fn read(&mut self, _buf: &mut TsBuf) -> TunerResult<usize> {
                Ok(0)
            }
        }

        let locked = Arc::new(Mutex::new(true));
        let (_cmd_tx, commands) = mpsc::channel::<Command>();
        let (events_tx, _events_rx) = mpsc::channel::<Event>();
        let mut plane = DataPlane::new(
            Box::new(StatusTuner {
                locked: Arc::clone(&locked),
            }),
            DataPlaneConfig::default(),
            commands,
            events_tx,
            None,
        );
        assert_eq!(
            *lock_counter(&plane.input_health),
            InputHealthSnapshot::default()
        );

        // Tune clears lock and advances unlock_seq once; first locked poll keeps unlock_seq.
        plane.handle(Command::Tune {
            params: Box::new(TuneParams::default()),
            reply: None,
            seq: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        assert_eq!(
            *lock_counter(&plane.input_health),
            InputHealthSnapshot {
                current_locked: None,
                unlock_seq: 1,
                cc_errors: 0,
            }
        );
        plane.read_once();
        plane.timers();
        assert_eq!(
            *lock_counter(&plane.input_health),
            InputHealthSnapshot {
                current_locked: Some(true),
                unlock_seq: 1,
                cc_errors: 0,
            }
        );

        // A cancelled/stale Tune must not clear current_locked or advance unlock_seq.
        plane.handle(Command::Tune {
            params: Box::new(TuneParams::default()),
            reply: None,
            seq: None,
            cancelled: Arc::new(AtomicBool::new(true)),
        });
        assert_eq!(
            *lock_counter(&plane.input_health),
            InputHealthSnapshot {
                current_locked: Some(true),
                unlock_seq: 1,
                cc_errors: 0,
            }
        );

        // Continuity discontinuity updates cc_errors immediately on after_read.
        plane.wait_new_stream = false;
        plane.active_pids = PidSet::from_pids([0x100u16]);
        let mut p1 = [0xFFu8; DVB_FRAME];
        p1[0] = 0x47;
        p1[1] = 0x01;
        p1[2] = 0x00;
        p1[3] = 0x10;
        let mut p2 = p1;
        p2[3] = 0x15;
        plane.buf.push_data(&p1);
        plane.buf.push_data(&p2);
        assert!(plane.after_read(50));
        assert_eq!(lock_counter(&plane.input_health).cc_errors, 1);

        // Unlock poll bumps unlock_seq once while unlocked; re-lock preserves unlock_seq.
        *lock_counter(&locked) = false;
        plane.timers();
        plane.timers();
        assert_eq!(
            *lock_counter(&plane.input_health),
            InputHealthSnapshot {
                current_locked: Some(false),
                unlock_seq: 2,
                cc_errors: 1,
            }
        );
        *lock_counter(&locked) = true;
        plane.timers();
        assert_eq!(
            *lock_counter(&plane.input_health),
            InputHealthSnapshot {
                current_locked: Some(true),
                unlock_seq: 2,
                cc_errors: 1,
            }
        );

        // Idle standby (`Command::Standby`) clears current_locked and bumps unlock_seq.
        plane.handle(Command::Standby);
        assert_eq!(
            *lock_counter(&plane.input_health),
            InputHealthSnapshot {
                current_locked: None,
                unlock_seq: 3,
                cc_errors: 1,
            }
        );
    }

    #[test]
    fn exempt_commands_bypass_pending_cap_while_thresholds_are_bounded() {
        let (tx, _rx) = mpsc::channel();
        let pending = Arc::new(AtomicUsize::new(MAX_PENDING_COMMANDS));
        assert!(!send_budgeted_command(
            &tx,
            Some(&pending),
            Command::SetThreshold(10)
        ));
        assert!(send_budgeted_command(&tx, Some(&pending), Command::Stop));
        assert!(send_budgeted_command(
            &tx,
            Some(&pending),
            Command::StopOutput(0)
        ));
        assert!(send_budgeted_command(
            &tx,
            Some(&pending),
            Command::SetPids {
                stream_id: 0,
                pids: PidSet::new()
            }
        ));
        assert!(send_budgeted_command(
            &tx,
            Some(&pending),
            Command::SetBasePids(PidSet::new())
        ));
        assert!(send_budgeted_command(
            &tx,
            Some(&pending),
            Command::SetSsrc {
                stream_id: 0,
                ssrc: 1
            }
        ));
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(send_budgeted_command(
            &tx,
            Some(&pending),
            Command::ReplaceUdpSockets {
                stream_id: 0,
                rtp: a,
                rtcp: b,
                send_buffer: 0,
            }
        ));
        assert_eq!(pending.load(Ordering::Relaxed), MAX_PENDING_COMMANDS + 6);
    }

    #[test]
    fn fold_stream_bandwidth_handles_u32_wraps_and_stop_output_folds_tail() {
        use crate::output::OutputConfig;

        let bw = Arc::new(Bandwidth::new());
        let mut mark = (u32::MAX - 9, u32::MAX - 1, 0, 100, 10);
        let stats = OutputStats {
            stream_type: StreamType::Http,
            seq: 0,
            ssrc: 0,
            packets: 3,
            octets: 15,
            failed_writes: 2,
            overflow: 0,
            buffered: 0,
            fifo_written: 150,
            fifo_dropped: 12,
            remote: None,
            started: true,
        };
        fold_stream_bandwidth(&bw, &mut mark, &stats);
        assert_eq!(mark, (15, 3, 2, 150, 12));

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, _evt_rx) = mpsc::channel();
        drop(cmd_tx);
        let mut plane = DataPlane::new(
            Box::new(LockTuner),
            DataPlaneConfig::default(),
            cmd_rx,
            evt_tx,
            Some(Arc::clone(&bw)),
        );
        let out = StreamOutput::http(
            Box::new(io::sink()),
            None,
            OutputConfig {
                ssrc: 0,
                seq: 0,
                fifo_size: 4096,
            },
            0,
        );
        plane.handle(Command::StartOutput {
            stream_id: 4,
            epoch: 1,
            output: Box::new(out),
            pids: PidSet::new(),
            setup_age_ms: 0,
        });
        plane.bandwidth_marks.insert(4, (10, 1, 0, 0, 0));
        plane.handle(Command::StopOutput(4));
        assert!(!plane.bandwidth_marks.contains_key(&4));
    }

    struct StandbyRecordingTuner {
        reads: usize,
        standby_calls: Arc<AtomicUsize>,
    }

    impl Tuner for StandbyRecordingTuner {
        fn tune(&mut self, _params: &TuneParams) -> TunerResult<()> {
            Ok(())
        }

        fn set_pids(&mut self, _pids: &PidSet) -> TunerResult<()> {
            Ok(())
        }

        fn status(&self) -> SignalStatus {
            SignalStatus::default()
        }

        fn read(&mut self, buf: &mut TsBuf) -> TunerResult<usize> {
            self.reads += 1;
            if self.reads == 1 {
                let mut pkt = [0u8; DVB_FRAME];
                pkt[0] = 0x47;
                pkt[1] = 0x01;
                buf.with_vec(|v, _| v.extend_from_slice(&pkt));
                Ok(DVB_FRAME)
            } else {
                Ok(0)
            }
        }

        fn standby(&mut self) {
            self.standby_calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn keep_reading_skips_standby_and_bandwidth_record_read() {
        let bw = Arc::new(Bandwidth::new());
        let standby_calls = Arc::new(AtomicUsize::new(0));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, _evt_rx) = mpsc::channel();
        drop(cmd_tx);
        let mut plane = DataPlane::new(
            Box::new(StandbyRecordingTuner {
                reads: 0,
                standby_calls: Arc::clone(&standby_calls),
            }),
            DataPlaneConfig::default(),
            cmd_rx,
            evt_tx,
            Some(Arc::clone(&bw)),
        );
        plane.handle(Command::KeepReading(true));
        plane.standby_if_idle();
        assert_eq!(standby_calls.load(Ordering::Relaxed), 0);

        plane.read_once();
        assert_eq!(bw.snapshot().reads, 0);

        plane.handle(Command::KeepReading(false));
        plane.read_once();
        assert_eq!(bw.snapshot().reads, 0, "zero-byte read does not record");
        plane.standby_if_idle();
        assert_eq!(standby_calls.load(Ordering::Relaxed), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn command_wake_interrupts_sleeping_wait_readable_immediately() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;

        struct PollWakeTuner {
            rx: UnixStream,
            wake_fd: Option<i32>,
            wait_calls: Arc<AtomicUsize>,
        }

        impl Tuner for PollWakeTuner {
            fn tune(&mut self, _params: &TuneParams) -> TunerResult<()> {
                Ok(())
            }
            fn set_pids(&mut self, _pids: &PidSet) -> TunerResult<()> {
                Ok(())
            }
            fn status(&self) -> SignalStatus {
                SignalStatus::default()
            }
            fn read(&mut self, _buf: &mut TsBuf) -> TunerResult<usize> {
                Ok(0)
            }
            fn set_wake_fd(&mut self, fd: i32) {
                self.wake_fd = Some(fd);
            }
            fn wait_readable(&mut self, timeout: Duration) -> WaitReadable {
                self.wait_calls.fetch_add(1, Ordering::SeqCst);
                let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
                match self.wake_fd {
                    Some(wake_fd) => {
                        crate::sys::poll_wait_readable_or_wake(self.rx.as_raw_fd(), wake_fd, ms)
                    }
                    None => crate::sys::poll_wait_readable(self.rx.as_raw_fd(), ms),
                }
            }
        }

        let (_tx, rx) = UnixStream::pair().unwrap();
        rx.set_nonblocking(true).unwrap();
        let wait_calls = Arc::new(AtomicUsize::new(0));
        let handle = AdapterHandle::spawn(
            Box::new(PollWakeTuner {
                rx,
                wake_fd: None,
                wait_calls: Arc::clone(&wait_calls),
            }),
            DataPlaneConfig::default(),
        )
        .unwrap();
        assert!(handle.send(Command::KeepReading(true)));

        let deadline = Instant::now() + Duration::from_secs(2);
        while wait_calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(wait_calls.load(Ordering::SeqCst) >= 1);
        thread::sleep(Duration::from_millis(120));
        let calls_after_idle = wait_calls.load(Ordering::SeqCst);
        assert!(
            calls_after_idle <= 3,
            "idle CI wait should not busy-poll (got {calls_after_idle} waits)"
        );

        let t0 = Instant::now();
        handle.stop();
        assert!(
            t0.elapsed() < Duration::from_millis(250),
            "CommandWake must interrupt 1000 ms wait_readable immediately, took {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn drained_on_partial_skips_redundant_empty_read_while_pacing() {
        struct DrainedTuner;

        impl Tuner for DrainedTuner {
            fn tune(&mut self, _params: &TuneParams) -> TunerResult<()> {
                Ok(())
            }
            fn set_pids(&mut self, _pids: &PidSet) -> TunerResult<()> {
                Ok(())
            }
            fn status(&self) -> SignalStatus {
                SignalStatus::default()
            }
            fn read(&mut self, _buf: &mut TsBuf) -> TunerResult<usize> {
                Ok(0)
            }
            fn drained_on_partial(&self) -> bool {
                true
            }
        }

        let (_cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, _evt_rx) = mpsc::channel();
        let mut plane = DataPlane::new(
            Box::new(DrainedTuner),
            DataPlaneConfig {
                threshold_ms: 25,
                ..DataPlaneConfig::default()
            },
            cmd_rx,
            evt_tx,
            None,
        );
        plane.last_send_ms = plane.mono_us() / 1000;
        let pace = plane.pace_duration();
        assert!(
            pace >= IDLE_POLL && pace <= Duration::from_millis(ACTIVE_PACE_MAX_MS as u64),
            "active DVB pace should clamp to 5..={ACTIVE_PACE_MAX_MS} ms, got {pace:?}"
        );
        plane.wait_new_stream = true;
        assert_eq!(plane.pace_duration(), IDLE_POLL);
        plane.wait_new_stream = false;

        plane.handle(Command::KeepReading(true));
        assert_eq!(plane.pace_duration(), IDLE_POLL);

        // Partial read on a drained-on-partial tuner paces directly without arming pace_wait.
        let mut pace_wait = true;
        plane.full_reads = 0;
        plane.wait_after_read(true, &mut pace_wait);
        assert!(!pace_wait);
    }

    #[test]
    fn table_packets_coalesce_wake_in_steady_state_but_wake_on_zap_and_dvbapi() {
        let (_cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let wakes = Arc::new(AtomicUsize::new(0));
        let mut plane = DataPlane::new(
            Box::new(StandbyRecordingTuner {
                reads: 0,
                standby_calls: Arc::new(AtomicUsize::new(0)),
            }),
            DataPlaneConfig::default(),
            cmd_rx,
            evt_tx,
            None,
        );
        let wake_counter = Arc::clone(&wakes);
        plane.event_wake = Some(Arc::new(move || {
            wake_counter.fetch_add(1, Ordering::SeqCst);
        }));
        let mut section_pids = PidSet::new();
        section_pids.insert(0);
        plane.handle(Command::SetSectionPids(section_pids));
        let mut pat = [0u8; DVB_FRAME];
        pat[0] = 0x47;
        plane.buf.with_vec(|v, _| v.extend_from_slice(&pat));

        // Inside the post-change fast window, TablePackets fires event_wake immediately.
        plane.tap_sections(plane.fast_table_wake_until_ms);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert!(matches!(evt_rx.try_recv(), Ok(Event::TablePackets { .. })));

        // In steady state (> FAST_TABLE_WAKE_MS), TablePackets still queues without waking main.
        plane.tap_sections(plane.fast_table_wake_until_ms + 1);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert!(matches!(evt_rx.try_recv(), Ok(Event::TablePackets { .. })));

        // DVBAPI mode always wakes immediately on TablePackets.
        plane.handle(Command::SetFastTableWake(true));
        plane.tap_sections(plane.fast_table_wake_until_ms + 10_000);
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        assert!(matches!(evt_rx.try_recv(), Ok(Event::TablePackets { .. })));
    }
}
