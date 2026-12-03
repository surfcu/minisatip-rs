//! Enigma2 4K DVR loopback DDCI (`--enigma-ddci`, upstream #1527).
//! Pairs a frontend-less `demuxN`/`dvrN` with `/dev/ci{0,1}` for multi-transponder CI.

use std::collections::BTreeSet;
use std::io;
use std::time::Duration;

use ms_ca_drivers::ddci::tsclk_pick;
use ms_ca_drivers::en50221::MAX_ENIGMA_CI_SLOTS;
use ms_sched::MAX_ADAPTERS;
use ms_tuner::{PidSet, SignalStatus, TsBuf, TuneParams, Tuner, TunerError, WaitReadable};

use crate::ddci::DdciHub;

const DEFAULT_LOG: u32 = ms_log::LOG_DDCI;
/// Tune-shed drain cap covering the ~6 MB demux buffer plus margin (`DDCI_SHED_DRAIN_MAX`).
pub(crate) const DDCI_SHED_DRAIN_MAX: usize = 8 * 1024 * 1024;
const MAX_LOOPBACK_DEMUX_SCAN: u32 = 64;

/// Host filesystem/proc probes for Enigma2 loopback discovery and tsmux routing.
pub(crate) trait LoopbackFs {
    fn accessible_r(&self, path: &str) -> bool;
    fn accessible_rw(&self, path: &str) -> bool;
    fn read_to_string(&self, path: &str) -> io::Result<String>;
    fn write_str(&self, path: &str, value: &str) -> io::Result<()>;
    fn env_dvr_source(&self) -> Option<String>;
}

/// Real Linux `/dev` + `/proc/stb` implementation.
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
pub(crate) struct SysLoopbackFs;

#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
impl LoopbackFs for SysLoopbackFs {
    fn accessible_r(&self, path: &str) -> bool {
        ms_tuner::linux_dvb::accessible_r(path)
    }

    fn accessible_rw(&self, path: &str) -> bool {
        ms_tuner::linux_dvb::accessible_rw(path)
    }

    fn read_to_string(&self, path: &str) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn write_str(&self, path: &str, value: &str) -> io::Result<()> {
        std::fs::write(path, value)
    }

    fn env_dvr_source(&self) -> Option<String> {
        std::env::var("DDCI_DVR_SOURCE").ok()
    }
}

/// One discovered Enigma2 DVR loopback candidate (`ddci_add_one_enigma_loopback`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoopbackCandidate {
    pub aid: usize,
    pub pa: u32,
    pub fn_num: u32,
    pub ci_slot: u32,
}

/// First adapter index in `0..MAX_ADAPTERS` neither used nor `-e`-disabled (`ddci_pick_free_slot`).
pub(crate) fn pick_free_slot(
    used_adapters: &BTreeSet<usize>,
    disabled_adapters: &BTreeSet<usize>,
) -> Option<usize> {
    (0..MAX_ADAPTERS).find(|id| !used_adapters.contains(id) && !disabled_adapters.contains(id))
}

/// Discovers up to `MAX_ENIGMA_CI_SLOTS` loopback adapters on the highest free frontend-less
/// `demuxN`/`dvrN` pairs on `adapter0` (`ddci_add_enigma_loopback`).
pub(crate) fn discover_loopbacks(
    fs: &dyn LoopbackFs,
    used_adapters: &BTreeSet<usize>,
    disabled_adapters: &BTreeSet<usize>,
    used_pa0_fns: &BTreeSet<u32>,
    owned_slots: &BTreeSet<u32>,
) -> Vec<LoopbackCandidate> {
    let mut used_ids = used_adapters.clone();
    let mut used_fns = used_pa0_fns.clone();
    let mut claimed = owned_slots.clone();
    let mut out = Vec::new();
    for ci_slot in 0..MAX_ENIGMA_CI_SLOTS {
        let ci_path = format!("/dev/ci{ci_slot}");
        if claimed.contains(&ci_slot) || !fs.accessible_rw(&ci_path) {
            continue;
        }
        let Some(aid) = pick_free_slot(&used_ids, disabled_adapters) else {
            ms_log::log!("no free enabled adapter slot for the enigma loopback, extend -e");
            continue;
        };
        let fn_num = (0..MAX_LOOPBACK_DEMUX_SCAN).rev().find(|&n| {
            let dmx = format!("/dev/dvb/adapter0/demux{n}");
            let dvr = format!("/dev/dvb/adapter0/dvr{n}");
            let fe = format!("/dev/dvb/adapter0/frontend{n}");
            !used_fns.contains(&n)
                && fs.accessible_r(&dmx)
                && fs.accessible_rw(&dvr)
                && !fs.accessible_r(&fe)
        });
        let Some(fn_num) = fn_num else {
            ms_log::log!("no free demux/dvr pair for the enigma loopback");
            continue;
        };
        used_ids.insert(aid);
        used_fns.insert(fn_num);
        claimed.insert(ci_slot);
        ms_log::log!("enigma loopback adapter {} on demux {}", aid, fn_num);
        out.push(LoopbackCandidate {
            aid,
            pa: 0,
            fn_num,
            ci_slot,
        });
    }
    out
}

/// DVR `DMX_SET_SOURCE` base (`ddci_dvr_source_offset`): env override, proc file, else `fn_num`.
pub(crate) fn dvr_source_offset(fs: &dyn LoopbackFs, fn_num: u32) -> i32 {
    if let Some(env) = fs.env_dvr_source()
        && let Ok(val) = env.trim().parse::<i32>()
    {
        return val;
    }
    if let Ok(text) = fs.read_to_string("/proc/stb/frontend/dvr_source_offset")
        && let Some(tok) = text.split_whitespace().next()
        && let Ok(val) = tok.parse::<i32>()
    {
        return val;
    }
    fn_num as i32
}

/// Writes an Enigma2 CI input value to `/proc/stb/tsmux/ci{slot}_input` (`set_ci_input_str`).
pub(crate) fn set_ci_input_str(fs: &dyn LoopbackFs, slot: u32, val: &str) -> bool {
    let path = format!("/proc/stb/tsmux/ci{slot}_input");
    ms_log::log!("set_ci_input_str: {} -> {}", path, val);
    match fs.write_str(&path, val) {
        Ok(()) => true,
        Err(_) => {
            ms_log::log!("set_ci_input_str open failed, {}", path);
            false
        }
    }
}

/// Raises CI slot clock to `high` when offered (`ddci_enigma_set_tsclk`), saving prior value.
pub(crate) fn set_tsclk(fs: &dyn LoopbackFs, dev_id: usize, slot: u32, saved: &mut Option<String>) {
    if saved.is_some() {
        return;
    }
    let choices_path = format!("/proc/stb/tsmux/ci{slot}_tsclk_choices");
    let Ok(choices) = fs.read_to_string(&choices_path) else {
        return;
    };
    let Some(best) = tsclk_pick(&choices) else {
        return;
    };
    let tsclk_path = format!("/proc/stb/tsmux/ci{slot}_tsclk");
    let Ok(raw_cur) = fs.read_to_string(&tsclk_path) else {
        return;
    };
    let cur = raw_cur.lines().next().unwrap_or("").trim();
    if cur.is_empty() || cur == best {
        return;
    }
    let prior = cur.chars().take(15).collect::<String>();
    if fs.write_str(&tsclk_path, best).is_ok() {
        *saved = Some(prior);
        ms_log::log!(
            "DDCI {}: CI slot {} tsclk {} -> {}",
            dev_id,
            slot,
            cur,
            best
        );
    } else {
        ms_log::log!(
            "DDCI {}: CI slot {} tsclk write {} failed",
            dev_id,
            slot,
            best
        );
    }
}

/// Raises CI slot clock before routing `/proc/stb/tsmux/ci{slot}_input` to `PVR` or `DVR`.
pub(crate) fn route_pvr(
    fs: &dyn LoopbackFs,
    dev_id: usize,
    slot: u32,
    saved_tsclk: &mut Option<String>,
) -> Option<&'static str> {
    set_tsclk(fs, dev_id, slot, saved_tsclk);
    for input in ["PVR", "DVR"] {
        if set_ci_input_str(fs, slot, input) {
            ms_log::log!(
                "DDCI {}: CI slot {} input routed to {}",
                dev_id,
                slot,
                input
            );
            return Some(input);
        }
    }
    ms_log::log!(
        "DDCI {}: CI slot {} keeps its input, no PVR/DVR route",
        dev_id,
        slot
    );
    None
}

/// Low-level operations on the loopback's shared `DMX_OUT_TSDEMUX_TAP` demux fd.
pub(crate) trait LoopbackDemuxOps: Send {
    fn set_pes_filter_tap(&mut self, pid: u16) -> io::Result<()>;
    fn add_pid(&mut self, pid: u16) -> io::Result<()>;
    fn remove_pid(&mut self, pid: u16) -> io::Result<()>;
    fn stop(&mut self) -> io::Result<()>;
    /// Non-blocking `poll(POLLIN, 0)` drain up to `max_bytes` while demux is stopped.
    fn drain_ready(&mut self, max_bytes: usize) -> usize;
    fn read_ts(&mut self, buf: &mut TsBuf) -> Result<usize, TunerError>;
    fn wait_readable(&mut self, timeout: Duration) -> WaitReadable;
    fn set_wake_fd(&mut self, _fd: i32) {}
}

/// Loopback CI adapter tuner: filters its own shared demux fd and sheds stale output on tune.
pub(crate) struct EnigmaDdciReader<D: LoopbackDemuxOps> {
    dev: D,
    active_pids: BTreeSet<u16>,
    hub: DdciHub,
    aid: usize,
    shed_bytes: u64,
}

impl<D: LoopbackDemuxOps> EnigmaDdciReader<D> {
    pub(crate) fn new(dev: D, hub: DdciHub, aid: usize) -> Self {
        Self {
            dev,
            active_pids: BTreeSet::new(),
            hub,
            aid,
            shed_bytes: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn shed_bytes(&self) -> u64 {
        self.shed_bytes
    }

    fn output_shed(&mut self) {
        let drained = self.dev.drain_ready(DDCI_SHED_DRAIN_MAX);
        let left = self.hub.lock().ddci.reset_output_fifo(self.aid);
        let total = drained.saturating_add(left);
        if total > 0 {
            self.shed_bytes = self.shed_bytes.saturating_add(total as u64);
            ms_log::log!(
                "DDCI {}: tune shed {} demux + {} fifo bytes",
                self.aid,
                drained,
                left
            );
        }
    }
}

impl<D: LoopbackDemuxOps> Tuner for EnigmaDdciReader<D> {
    fn tune(&mut self, _params: &TuneParams) -> Result<(), TunerError> {
        Ok(())
    }

    fn set_pids(&mut self, pids: &PidSet) -> Result<(), TunerError> {
        let wanted: BTreeSet<u16> = pids.iter().filter(|&p| p < 8192).collect();
        let mut first_err: Option<io::Error> = None;
        let to_remove: Vec<u16> = self.active_pids.difference(&wanted).copied().collect();
        for pid in to_remove {
            let res = if self.active_pids.len() <= 1 {
                self.dev.stop()
            } else {
                self.dev.remove_pid(pid)
            };
            ms_log::logm!(
                "ddci_del_filters: loopback {} del pid {} -> {}",
                self.aid,
                pid,
                if res.is_ok() { 0 } else { -1 }
            );
            if let Err(err) = res {
                first_err.get_or_insert(err);
            }
            self.active_pids.remove(&pid);
        }
        let to_add: Vec<u16> = wanted.difference(&self.active_pids).copied().collect();
        for pid in to_add {
            let res = if self.active_pids.is_empty() {
                // Idle -> active on the shared demux counter: shed stale output first.
                self.output_shed();
                self.dev.set_pes_filter_tap(pid)
            } else {
                self.dev.add_pid(pid)
            };
            ms_log::logm!(
                "ddci_set_pid: loopback {} add pid {} -> {}",
                self.aid,
                pid,
                if res.is_ok() { 0 } else { -1 }
            );
            if let Err(err) = res {
                first_err.get_or_insert(err);
            } else {
                self.active_pids.insert(pid);
            }
        }
        match first_err {
            Some(err) => Err(TunerError::Io(err)),
            None => Ok(()),
        }
    }

    fn status(&self) -> SignalStatus {
        SignalStatus::default()
    }

    fn wait_readable(&mut self, timeout: Duration) -> WaitReadable {
        self.dev.wait_readable(timeout)
    }

    fn set_wake_fd(&mut self, fd: i32) {
        self.dev.set_wake_fd(fd);
    }

    fn read(&mut self, buf: &mut TsBuf) -> Result<usize, TunerError> {
        self.dev.read_ts(buf)
    }
}

#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
pub(crate) mod linux {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use ms_tuner::{TsBuf, TunerError, WaitReadable};

    use super::{
        EnigmaDdciReader, LoopbackDemuxOps, SysLoopbackFs, dvr_source_offset, route_pvr,
        set_ci_input_str,
    };
    use crate::ddci::linux::DdciWriter;
    use crate::ddci::{DdciHub, LoopbackPushConfig};

    static UNPAUSE_BUSY: AtomicBool = AtomicBool::new(false);
    static FREEZE_BUSY: AtomicBool = AtomicBool::new(false);
    const TS_PACKET_SIZE: usize = 188;

    /// Clears a static busy flag on scope exit (including unwind).
    struct FlagGuard(&'static AtomicBool);

    impl Drop for FlagGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    /// Pushes whole 188-byte TS packets into `buf`, carrying any partial tail in `partial`.
    pub(crate) fn push_aligned_stream(
        partial: &mut Vec<u8>,
        incoming: &[u8],
        buf: &mut TsBuf,
    ) -> usize {
        if !partial.is_empty() {
            partial.extend_from_slice(incoming);
            resync_ts_prefix(partial);
            let used = buf.push_data(partial);
            if used > 0 {
                partial.drain(..used);
            }
            return used;
        }
        let synced = sync_ts_slice(incoming);
        let used = buf.push_data(synced);
        let rem = &synced[used..];
        if !rem.is_empty() {
            partial.extend_from_slice(rem);
        }
        used
    }

    fn ts_sync_offset(bytes: &[u8]) -> Option<usize> {
        bytes
            .windows(189)
            .position(|w| w[0] == 0x47 && w[188] == 0x47)
            .or_else(|| bytes.iter().position(|&b| b == 0x47))
    }

    fn sync_ts_slice(bytes: &[u8]) -> &[u8] {
        if bytes.is_empty() || bytes[0] == 0x47 {
            return bytes;
        }
        match ts_sync_offset(bytes) {
            Some(pos) => &bytes[pos..],
            None => &[],
        }
    }

    fn resync_ts_prefix(partial: &mut Vec<u8>) {
        if partial.is_empty() || partial[0] == 0x47 {
            return;
        }
        match ts_sync_offset(partial) {
            Some(pos) => {
                partial.drain(..pos);
            }
            None => partial.clear(),
        }
    }

    /// Real Linux shared-demux handle (`/dev/dvb/adapterN/demuxM`).
    pub(crate) struct LinuxLoopbackDemux {
        file: File,
        scratch: Vec<u8>,
        partial: Vec<u8>,
        wake_fd: Option<i32>,
    }

    impl LinuxLoopbackDemux {
        fn new(file: File) -> Self {
            Self {
                file,
                scratch: Vec::new(),
                partial: Vec::new(),
                wake_fd: None,
            }
        }
    }

    impl LoopbackDemuxOps for LinuxLoopbackDemux {
        fn set_pes_filter_tap(&mut self, pid: u16) -> io::Result<()> {
            ms_tuner::linux_dvb::dmx_set_pes_filter_tap(self.file.as_raw_fd(), pid)
        }

        fn add_pid(&mut self, pid: u16) -> io::Result<()> {
            ms_tuner::linux_dvb::dmx_add_pid(self.file.as_raw_fd(), pid)
        }

        fn remove_pid(&mut self, pid: u16) -> io::Result<()> {
            ms_tuner::linux_dvb::dmx_remove_pid(self.file.as_raw_fd(), pid)
        }

        fn stop(&mut self) -> io::Result<()> {
            ms_tuner::linux_dvb::dmx_stop(self.file.as_raw_fd())
        }

        fn drain_ready(&mut self, max_bytes: usize) -> usize {
            let mut drained = self.partial.len();
            self.partial.clear();
            let mut tmp = [0u8; 188 * 100];
            while drained < max_bytes {
                if !matches!(
                    ms_net::sys::poll_wait_readable(self.file.as_raw_fd(), 0),
                    WaitReadable::Ready
                ) {
                    break;
                }
                match self.file.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => drained = drained.saturating_add(n),
                    Err(_) => break,
                }
            }
            drained
        }

        fn read_ts(&mut self, buf: &mut TsBuf) -> Result<usize, TunerError> {
            let mut pushed = 0usize;
            if self.partial.len() >= TS_PACKET_SIZE {
                let used = buf.push_data(&self.partial);
                if used > 0 {
                    self.partial.drain(..used);
                    pushed += used;
                }
                if buf.remaining_bytes() < TS_PACKET_SIZE {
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
                    pushed += push_aligned_stream(&mut self.partial, &self.scratch[..n], buf);
                    Ok(pushed)
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(pushed),
                Err(e) => Err(TunerError::Io(e)),
            }
        }

        fn wait_readable(&mut self, timeout: Duration) -> WaitReadable {
            if let Some(wake) = self.wake_fd {
                let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
                return ms_net::sys::poll_wait_readable_or_wake(self.file.as_raw_fd(), wake, ms);
            }
            let ms = timeout.as_millis().min(20) as i32;
            ms_net::sys::poll_wait_readable(self.file.as_raw_fd(), ms)
        }

        fn set_wake_fd(&mut self, fd: i32) {
            self.wake_fd = Some(fd);
        }
    }

    /// Unpauses `ci_playpump` and suspends pacing on `video0` without flushing active channels.
    pub(crate) fn unpause_playpump(pa: u32) {
        if UNPAUSE_BUSY.swap(true, Ordering::AcqRel) {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("ci_unpause".into())
            .spawn(move || {
                let _unpause_guard = FlagGuard(&UNPAUSE_BUSY);
                let resume = move || {
                    let vpath = format!("/dev/dvb/adapter{pa}/video0");
                    let Ok(file) = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                        .open(&vpath)
                    else {
                        return;
                    };
                    let fd = file.as_raw_fd();
                    let _ = ms_tuner::linux_dvb::video_fast_forward(fd, 1);
                    let _ = ms_tuner::linux_dvb::video_continue(fd);
                    let _ = ms_tuner::linux_dvb::video_continue(fd);
                };
                std::thread::sleep(Duration::from_millis(50));
                let vpath = format!("/dev/dvb/adapter{pa}/video0");
                if let Ok(vfile) = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                    .open(&vpath)
                {
                    // Gate freeze separately so a blocking VIDEO_FREEZE cannot leak threads.
                    if !FREEZE_BUSY.swap(true, Ordering::AcqRel) {
                        let freeze =
                            std::thread::Builder::new()
                                .name("ci_freeze".into())
                                .spawn(move || {
                                    let _freeze_guard = FlagGuard(&FREEZE_BUSY);
                                    let _ = ms_tuner::linux_dvb::video_freeze(vfile.as_raw_fd());
                                    drop(vfile);
                                    resume();
                                });
                        if freeze.is_err() {
                            FREEZE_BUSY.store(false, Ordering::Release);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    resume();
                }
            });
        if spawned.is_err() {
            UNPAUSE_BUSY.store(false, Ordering::Release);
        }
    }

    /// Latches `dvr_playpump->consumer_started = 1` before PVR routing diverts demux opens.
    fn prime_playpump(read_fd: i32, write_fd: i32, ci_slot: u32, ci0_owned: bool) {
        let restore_ci0 = ci_slot > 0 && ci0_owned;
        if restore_ci0 {
            set_ci_input_str(&SysLoopbackFs, 0, "PVR_NONE");
        }
        set_ci_input_str(&SysLoopbackFs, ci_slot, "PVR_NONE");
        if ms_tuner::linux_dvb::dmx_set_pes_filter_tap(read_fd, 0x1FFE).is_ok() {
            let _ = ms_tuner::linux_dvb::dmx_stop(read_fd);
        }
        let _ = ms_tuner::linux_dvb::dvr_prime_ioctl(write_fd);
        if restore_ci0 {
            set_ci_input_str(&SysLoopbackFs, 0, "PVR");
        }
    }

    /// Opened Enigma2 loopback handles and callbacks (`ddci_open_enigma`).
    pub(crate) struct OpenedLoopback {
        pub reader: EnigmaDdciReader<LinuxLoopbackDemux>,
        pub writer: DdciWriter,
        pub push_cfg: LoopbackPushConfig,
        pub on_first_channel: Arc<dyn Fn() + Send + Sync>,
    }

    /// Opens an Enigma2 loopback `dvrN` + `demuxN` pair, primes & routes PVR (`ddci_open_enigma`).
    pub(crate) fn open(
        aid: usize,
        pa: u32,
        fn_num: u32,
        ci_slot: u32,
        dvr_buffer: i32,
        hub: DdciHub,
    ) -> io::Result<OpenedLoopback> {
        let dvr_offset = dvr_source_offset(&SysLoopbackFs, fn_num);
        let dvr_path = format!("/dev/dvb/adapter{pa}/dvr{fn_num}");
        let write_file = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&dvr_path)
            .inspect_err(|err| {
                ms_log::log!("could not open {}: {}", dvr_path, ms_log::strerror(err));
            })?;
        let dmx_path = format!("/dev/dvb/adapter{pa}/demux{fn_num}");
        let read_file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&dmx_path)
            .inspect_err(|err| {
                ms_log::log!("could not open {}: {}", dmx_path, ms_log::strerror(err));
            })?;
        let read_fd = read_file.as_raw_fd();
        let write_fd = write_file.as_raw_fd();
        if let Err(err) = ms_tuner::linux_dvb::dmx_set_buffer_size(read_fd, dvr_buffer) {
            ms_log::log!(
                "couldn't set DVR buffer size error {}: {}",
                ms_log::errno(&err),
                ms_log::strerror(&err)
            );
        } else {
            ms_log::log!("DVR buffer set to {} bytes", dvr_buffer);
        }
        let _ = ms_tuner::linux_dvb::dmx_set_source(read_fd, dvr_offset);

        let ci0_owned = hub.lock().ddci.loopback_owns_slot(0);
        prime_playpump(read_fd, write_fd, ci_slot, ci0_owned);
        let saved_tsclk = Arc::new(Mutex::new(None));
        {
            let mut saved = saved_tsclk.lock().unwrap_or_else(|e| e.into_inner());
            route_pvr(&SysLoopbackFs, aid, ci_slot, &mut saved);
        }
        unpause_playpump(pa);

        ms_log::log!(
            "opened enigma loopback {} push dvr{} fd:{} read fd:{} source:{}",
            aid,
            fn_num,
            write_fd,
            read_fd,
            dvr_offset
        );

        let kick_tsclk = Arc::clone(&saved_tsclk);
        let kick: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let mut saved = kick_tsclk.lock().unwrap_or_else(|e| e.into_inner());
            route_pvr(&SysLoopbackFs, aid, ci_slot, &mut saved);
            unpause_playpump(pa);
            ms_log::log!("kicked push dvr{} fd:{}", fn_num, write_fd);
        });
        let on_first_channel: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            unpause_playpump(pa);
        });
        let reader = EnigmaDdciReader::new(LinuxLoopbackDemux::new(read_file), hub, aid);
        let writer = DdciWriter::new(write_file);
        Ok(OpenedLoopback {
            reader,
            writer,
            push_cfg: LoopbackPushConfig::new(kick),
            on_first_channel,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, BTreeSet};
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use ms_ca::{CaDescriptor, CaService, EsStream, Program, ProgramTable, TablesResult};
    use ms_ca_drivers::ddci::{CiWriter, Ddci, DdciDevice, tsclk_pick};
    use ms_ca_drivers::en50221::link::{CA_CI_LINK, CA_CI_MODULE_PRESENT, CA_CI_MODULE_READY};
    use ms_ca_drivers::en50221::{
        AdapterInfo, CaLink, CaMode, CaOpener, CaRegistry, InitResult, ManualClock, SlotInfo,
    };
    use ms_sched::pmt::CaSink;
    use ms_ts::TsStage;
    use ms_tuner::{PidSet, TsBuf, Tuner, TunerError, WaitReadable};

    use super::*;
    use crate::ddci::{DDCI_PUSH_BACKLOG_MAX, DdciHub, LoopbackPushConfig};

    #[derive(Default)]
    struct FakeFs {
        readable: BTreeSet<String>,
        writable: BTreeSet<String>,
        files: BTreeMap<String, String>,
        writes: RefCell<Vec<(String, String)>>,
        fail_writes: BTreeSet<String>,
        env_dvr: Option<String>,
    }

    impl FakeFs {
        fn add_rw(&mut self, path: &str) {
            self.readable.insert(path.into());
            self.writable.insert(path.into());
        }
        fn add_r(&mut self, path: &str) {
            self.readable.insert(path.into());
        }
    }

    impl LoopbackFs for FakeFs {
        fn accessible_r(&self, path: &str) -> bool {
            self.readable.contains(path)
        }
        fn accessible_rw(&self, path: &str) -> bool {
            self.readable.contains(path) && self.writable.contains(path)
        }
        fn read_to_string(&self, path: &str) -> io::Result<String> {
            self.files
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
        }
        fn write_str(&self, path: &str, value: &str) -> io::Result<()> {
            if self.fail_writes.contains(path)
                || self.fail_writes.contains(&format!("{path}={value}"))
            {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "rejected"));
            }
            self.writes
                .borrow_mut()
                .push((path.to_owned(), value.to_owned()));
            Ok(())
        }
        fn env_dvr_source(&self) -> Option<String> {
            self.env_dvr.clone()
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum DemuxCall {
        SetPes(u16),
        Add(u16),
        Remove(u16),
        Stop,
        Drain,
    }

    struct MockDemux {
        calls: Vec<DemuxCall>,
        drain_bytes: usize,
    }

    impl MockDemux {
        fn new(drain_bytes: usize) -> Self {
            Self {
                calls: Vec::new(),
                drain_bytes,
            }
        }
    }

    impl LoopbackDemuxOps for MockDemux {
        fn set_pes_filter_tap(&mut self, pid: u16) -> io::Result<()> {
            self.calls.push(DemuxCall::SetPes(pid));
            Ok(())
        }
        fn add_pid(&mut self, pid: u16) -> io::Result<()> {
            self.calls.push(DemuxCall::Add(pid));
            Ok(())
        }
        fn remove_pid(&mut self, pid: u16) -> io::Result<()> {
            self.calls.push(DemuxCall::Remove(pid));
            Ok(())
        }
        fn stop(&mut self) -> io::Result<()> {
            self.calls.push(DemuxCall::Stop);
            Ok(())
        }
        fn drain_ready(&mut self, _max_bytes: usize) -> usize {
            self.calls.push(DemuxCall::Drain);
            let n = self.drain_bytes;
            self.drain_bytes = 0;
            n
        }
        fn read_ts(&mut self, _buf: &mut TsBuf) -> Result<usize, TunerError> {
            Ok(0)
        }
        fn wait_readable(&mut self, _timeout: Duration) -> WaitReadable {
            WaitReadable::TimedOut
        }
    }

    #[test]
    fn discover_picks_highest_frontendless_pairs_for_two_ci_slots() {
        let mut fs = FakeFs::default();
        fs.add_rw("/dev/ci0");
        fs.add_rw("/dev/ci1");
        // Live tuners occupy demux0..7 with frontends; demux10, 11, 12 are frontend-less.
        for n in 0..8 {
            fs.add_r(&format!("/dev/dvb/adapter0/frontend{n}"));
            fs.add_r(&format!("/dev/dvb/adapter0/demux{n}"));
            fs.add_rw(&format!("/dev/dvb/adapter0/dvr{n}"));
        }
        for n in [10u32, 11, 12] {
            fs.add_r(&format!("/dev/dvb/adapter0/demux{n}"));
            fs.add_rw(&format!("/dev/dvb/adapter0/dvr{n}"));
        }
        let used_ads: BTreeSet<usize> = (0..8).collect();
        let disabled: BTreeSet<usize> = [8].into_iter().collect();
        let used_fns: BTreeSet<u32> = (0..8).collect();
        let owned = BTreeSet::new();

        let found = discover_loopbacks(&fs, &used_ads, &disabled, &used_fns, &owned);
        assert_eq!(
            found,
            vec![
                LoopbackCandidate {
                    aid: 9,
                    pa: 0,
                    fn_num: 12,
                    ci_slot: 0,
                },
                LoopbackCandidate {
                    aid: 10,
                    pa: 0,
                    fn_num: 11,
                    ci_slot: 1,
                },
            ]
        );
    }

    #[test]
    fn tsclk_pick_matches_whole_word_high_and_rejects_extra_high() {
        assert_eq!(tsclk_pick("normal high extra_high\n"), Some("high"));
        assert_eq!(tsclk_pick("normal extra_high"), None);
        assert_eq!(tsclk_pick("high"), Some("high"));
        assert_eq!(tsclk_pick("normal"), None);
        assert_eq!(tsclk_pick(""), None);
    }

    #[test]
    fn route_pvr_raises_tsclk_before_pvr_and_falls_back_to_dvr() {
        let mut fs = FakeFs::default();
        fs.files.insert(
            "/proc/stb/tsmux/ci0_tsclk_choices".into(),
            "normal high".into(),
        );
        fs.files
            .insert("/proc/stb/tsmux/ci0_tsclk".into(), "normal\n".into());
        fs.fail_writes
            .insert("/proc/stb/tsmux/ci0_input=PVR".into());

        let mut saved = None;
        let routed = route_pvr(&fs, 10, 0, &mut saved);
        assert_eq!(routed, Some("DVR"));
        assert_eq!(saved.as_deref(), Some("normal"));
        assert_eq!(
            *fs.writes.borrow(),
            vec![
                ("/proc/stb/tsmux/ci0_tsclk".into(), "high".into()),
                ("/proc/stb/tsmux/ci0_input".into(), "DVR".into()),
            ]
        );
    }

    #[test]
    fn dvr_source_offset_prefers_env_then_proc_then_fn_num() {
        let mut fs = FakeFs::default();
        assert_eq!(dvr_source_offset(&fs, 12), 12);
        fs.files
            .insert("/proc/stb/frontend/dvr_source_offset".into(), "16\n".into());
        assert_eq!(dvr_source_offset(&fs, 12), 16);
        fs.env_dvr = Some("20".into());
        assert_eq!(dvr_source_offset(&fs, 12), 20);
    }

    #[test]
    fn loopback_reader_shared_demux_sequence_and_tune_shed() {
        let hub = DdciHub::new();
        {
            let mut state = hub.lock();
            let mut d = DdciDevice::opened_loopback(10, Some(0));
            d.fifo.push(&[0x47; 188 * 4]);
            d.read_index_init[0] = true;
            d.read_index[0] = 0;
            state.ddci.devices.insert(10, d);
        }
        let mut reader = EnigmaDdciReader::new(MockDemux::new(188 * 2), hub.clone(), 10);

        // Idle -> active: drains demux, resets FIFO, arms PES filter then adds second PID.
        let mut set1 = PidSet::new();
        set1.insert(100);
        set1.insert(200);
        reader.set_pids(&set1).unwrap();
        assert_eq!(
            reader.dev.calls,
            vec![
                DemuxCall::Drain,
                DemuxCall::SetPes(100),
                DemuxCall::Add(200),
            ]
        );
        assert_eq!(reader.shed_bytes(), (188 * 6) as u64);
        assert_eq!(hub.lock().ddci.devices[&10].fifo.write_index, 0);

        // Incremental add does not re-shed.
        reader.dev.calls.clear();
        let mut set2 = set1.clone();
        set2.insert(300);
        reader.set_pids(&set2).unwrap();
        assert_eq!(reader.dev.calls, vec![DemuxCall::Add(300)]);

        // Removing all PIDs removes intermediates then calls DMX_STOP on the last one.
        reader.dev.calls.clear();
        reader.set_pids(&PidSet::new()).unwrap();
        assert_eq!(
            reader.dev.calls,
            vec![
                DemuxCall::Remove(100),
                DemuxCall::Remove(200),
                DemuxCall::Stop,
            ]
        );
    }

    #[test]
    fn loopback_maps_pat_and_conditional_nit_and_drops_tuner_pat() {
        let mut ddci = Ddci::new();
        ddci.create_adapter(8);
        ddci.create_adapter(9);
        ddci.create_adapter(10);
        ddci.devices
            .insert(10, DdciDevice::opened_loopback(10, Some(0)));
        ddci.cams.insert(
            10,
            ms_ca_drivers::ddci::CamInfo {
                enabled: true,
                initialized: true,
                multiple_pmt: 1,
                max_ca_pmt: 2,
            },
        );
        ddci.caid_masks.insert(10, vec![(0x0B00, 0xFFFF)]);

        let pmt0 = Program {
            id: 1,
            adapter: 8,
            sid: 100,
            pid: 600,
            pcr_pid: 601,
            caids: vec![CaDescriptor {
                caid: 0x0B00,
                pid: 650,
                private_data: Vec::new(),
            }],
            streams: vec![EsStream {
                pid: 601,
                stream_type: 27,
                is_audio: false,
                is_video: true,
                descriptors: Vec::new(),
            }],
            ..Program::default()
        };
        assert_eq!(ddci.process_pmt(8, &pmt0, false), TablesResult::Ok);
        assert_eq!(ddci.devices[&10].mapping[&(8, 0)].ddci_pid, 0);
        assert!(!ddci.devices[&10].mapping.contains_key(&(8, 16)));

        // Client requesting NIT (16) maps it on the next pass.
        ddci.adapters
            .get_mut(&8)
            .unwrap()
            .client_pids
            .insert(16, true);
        assert_eq!(ddci.process_pmt(8, &pmt0, true), TablesResult::Ok);
        assert!(ddci.devices[&10].mapping.contains_key(&(8, 16)));

        // Loopback queues fresh PSI before TS and drops tuner PAT packets (pid 0).
        let mut programs = ProgramTable::new();
        programs.insert(pmt0.clone());
        let mut buf = vec![0u8; 188 * 2];
        buf[0] = 0x47; // pid 0 (tuner PAT -> dropped)
        buf[188] = 0x47;
        buf[189] = (601 >> 8) as u8;
        buf[190] = (601 & 0xFF) as u8;
        let mut ts = ms_ca_drivers::ddci::TsBuffer {
            id: 8,
            buf,
            rlen: 188 * 2,
        };
        let prepared = ddci.prepare_ts_write(&mut ts, 10, &mut programs).unwrap();
        let bytes = prepared.as_bytes();
        // Generated PSI comes first (PAT pid 0), media packet (pid 601) comes last.
        assert!(bytes.len() > 188);
        assert_eq!(ms_ca_drivers::ddci::pid_from_ts(&bytes[..188]), 0);
        assert_eq!(
            ms_ca_drivers::ddci::pid_from_ts(&bytes[bytes.len() - 188..]),
            601
        );
        // Only the 601 packet was included in `runs` (tuner PAT at offset 0 was skipped).
        assert_eq!(prepared.runs(), &[(188, 188)]);

        // Second tuner shares ddci_pid 0: removing first keeps PID 0 on CI adapter 10.
        let pmt1 = Program {
            id: 2,
            adapter: 9,
            sid: 101,
            pid: 700,
            pcr_pid: 701,
            caids: vec![CaDescriptor {
                caid: 0x0B00,
                pid: 750,
                private_data: Vec::new(),
            }],
            streams: vec![EsStream {
                pid: 701,
                stream_type: 27,
                is_audio: false,
                is_video: true,
                descriptors: Vec::new(),
            }],
            ..Program::default()
        };
        assert_eq!(ddci.process_pmt(9, &pmt1, false), TablesResult::Ok);
        ddci.del_pmt(8, &pmt0);
        assert!(
            ddci.find_pid(10, 0).is_some_and(|p| !p.deleted),
            "PID 0 stays subscribed while second tuner uses it"
        );
        ddci.del_pmt(9, &pmt1);
        assert!(
            ddci.find_pid(10, 0).is_none_or(|p| p.deleted),
            "PID 0 drops once last loopback PMT leaves"
        );
    }

    struct FakeLink;
    impl CaLink for FakeLink {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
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

    struct PathOpener {
        allowed: BTreeSet<String>,
        opened: Vec<String>,
    }

    impl CaOpener for PathOpener {
        fn open(&mut self, path: &str) -> io::Result<Box<dyn CaLink>> {
            self.opened.push(path.to_owned());
            if self.allowed.contains(path) {
                Ok(Box::new(FakeLink))
            } else {
                Err(io::Error::new(io::ErrorKind::NotFound, path))
            }
        }
        fn has_ciplus_root_cert(&self) -> bool {
            false
        }
    }

    #[test]
    fn loopback_owns_ci_slot_and_missing_stack_fails_loud() {
        let clock = Arc::new(ManualClock::new(0, 0));
        let mut reg = CaRegistry::new(clock);
        reg.enigma = true;
        reg.claim_loopback_slot(0);

        let mut opener = PathOpener {
            allowed: ["/dev/ci0".into()].into_iter().collect(),
            opened: Vec::new(),
        };
        // Live tuner 0 yields CI slot 0 to loopback.
        assert_eq!(
            reg.init_dev(&AdapterInfo::dvb(0, 0, 0), &mut opener),
            InitResult::NoRetry
        );
        assert!(opener.opened.is_empty());

        // Loopback adapter 10 opens /dev/ci0 with CaMode::EnigmaDdci.
        assert_eq!(
            reg.init_dev(
                &AdapterInfo::enigma_loopback(10, 0, 12, Some(0)),
                &mut opener
            ),
            InitResult::Ok
        );
        assert_eq!(opener.opened, vec!["/dev/ci0"]);
        let dev10 = reg.get(10).unwrap();
        assert_eq!(dev10.ca_mode, CaMode::EnigmaDdci);
        assert_eq!(dev10.ci_slot, 0);

        // Second loopback targeting absent /dev/ci1 must fail loud despite has_ci == true.
        assert_eq!(
            reg.init_dev(
                &AdapterInfo::enigma_loopback(11, 0, 11, Some(1)),
                &mut opener
            ),
            InitResult::NoRetry
        );
        assert!(reg.get(11).is_none());

        // Unowned live tuner 2 still succeeds via has_ci fallback.
        assert_eq!(
            reg.init_dev(&AdapterInfo::dvb(2, 0, 2), &mut opener),
            InitResult::Ok
        );
    }

    struct BlockingWriter {
        block: Arc<AtomicBool>,
        written: Arc<Mutex<Vec<u8>>>,
    }

    impl CiWriter for BlockingWriter {
        fn writev(&mut self, iov: &[&[u8]]) -> isize {
            if self.block.load(Ordering::Acquire) {
                return -1;
            }
            let mut dst = self.written.lock().unwrap();
            let mut n = 0isize;
            for slice in iov {
                dst.extend_from_slice(slice);
                n += slice.len() as isize;
            }
            n
        }
        fn last_errno(&self) -> i32 {
            if self.block.load(Ordering::Acquire) {
                libc::EAGAIN
            } else {
                0
            }
        }
    }

    #[test]
    fn loopback_writer_omits_null_tail_retries_eagain_and_kicks_on_stall() {
        let block = Arc::new(AtomicBool::new(true));
        let written = Arc::new(Mutex::new(Vec::new()));
        let kicks = Arc::new(AtomicUsize::new(0));
        let kicks_cb = Arc::clone(&kicks);
        let hub = DdciHub::new();
        let cfg = LoopbackPushConfig {
            kick: Arc::new(move || {
                kicks_cb.fetch_add(1, Ordering::Relaxed);
            }),
            stall_ms: 25,
            min_kick_ms: 60,
        };
        hub.open_loopback_device(
            10,
            Some(0),
            Box::new(BlockingWriter {
                block: Arc::clone(&block),
                written: Arc::clone(&written),
            }),
            false,
            cfg,
            Arc::new(|| {}),
        );
        {
            let mut state = hub.lock();
            state.ddci.create_adapter(0);
            state.ddci.cams.insert(
                10,
                ms_ca_drivers::ddci::CamInfo {
                    enabled: true,
                    initialized: true,
                    multiple_pmt: 1,
                    max_ca_pmt: 1,
                },
            );
            state.ddci.caid_masks.insert(10, vec![(0x0B00, 0xFFFF)]);
        }

        // Direct enqueue via DdciStage to exercise loopback writer EAGAIN + kick + no-null-tail.
        let mut stage = crate::ddci::DdciStage::new(hub.clone(), 0);
        {
            let mut state = hub.lock();
            let pmt = Program {
                id: 1,
                adapter: 0,
                sid: 100,
                pid: 600,
                pcr_pid: 601,
                caids: vec![CaDescriptor {
                    caid: 0x0B00,
                    pid: 650,
                    private_data: Vec::new(),
                }],
                streams: vec![EsStream {
                    pid: 601,
                    stream_type: 27,
                    is_audio: false,
                    is_video: true,
                    descriptors: Vec::new(),
                }],
                ..Program::default()
            };
            state.programs.insert(pmt.clone());
            assert_eq!(state.ddci.process_pmt(0, &pmt, false), TablesResult::Ok);
        }
        let make_pkt = || {
            let mut pkt = vec![0u8; 188];
            pkt[0] = 0x47;
            pkt[1] = (601 >> 8) as u8;
            pkt[2] = (601 & 0xFF) as u8;
            pkt
        };
        let mut buf = make_pkt();
        stage.process_buf(&mut buf, 188);
        assert_eq!(
            kicks.load(Ordering::Relaxed),
            0,
            "fresh write must not kick"
        );

        // Stall past 25 ms -> next enqueue triggers kick; immediate repeat suppressed by 60 ms min.
        std::thread::sleep(Duration::from_millis(40));
        let mut buf2 = make_pkt();
        stage.process_buf(&mut buf2, 188);
        assert_eq!(
            kicks.load(Ordering::Relaxed),
            1,
            "stalled writer kicked once"
        );
        let mut buf3 = make_pkt();
        stage.process_buf(&mut buf3, 188);
        assert_eq!(
            kicks.load(Ordering::Relaxed),
            1,
            "min_kick_ms suppresses repeat"
        );

        // Unblock writer: EAGAIN loop drains cleanly with ZERO 0x1FFF null-tail packets!
        block.store(false, Ordering::Release);
        hub.flush_writers();
        let stats = hub.writer_stats(10);
        assert_eq!(
            stats.null_flushes, 0,
            "loopback writer must never emit null tails"
        );
        let out = written.lock().unwrap();
        assert!(!out.is_empty() && out.len() % 188 == 0);
        assert!(
            out.as_chunks::<188>()
                .0
                .iter()
                .all(|p| ms_ca_drivers::ddci::pid_from_ts(p) != 0x1FFF),
            "no 0x1FFF null packet in loopback output"
        );
        const { assert!(DDCI_PUSH_BACKLOG_MAX.is_multiple_of(188)) };
        assert_eq!(hub.close_loopback_device(10), Some(0));
    }

    #[test]
    fn ddci_sink_fires_first_channel_unpause_hook_once_on_zero_to_one() {
        let hub = DdciHub::new();
        let unpauses = Arc::new(AtomicUsize::new(0));
        let unpauses_cb = Arc::clone(&unpauses);
        hub.open_loopback_device(
            10,
            Some(0),
            Box::new(crate::ddci::NullWriter),
            false,
            LoopbackPushConfig::new(Arc::new(|| {})),
            Arc::new(move || {
                unpauses_cb.fetch_add(1, Ordering::Relaxed);
            }),
        );
        {
            let mut state = hub.lock();
            state.ddci.create_adapter(0);
            state.ddci.cams.insert(
                10,
                ms_ca_drivers::ddci::CamInfo {
                    enabled: true,
                    initialized: true,
                    multiple_pmt: 1,
                    max_ca_pmt: 2,
                },
            );
            state.ddci.caid_masks.insert(10, vec![(0x0B00, 0xFFFF)]);
        }
        let mut sink = crate::ddci::DdciSink { hub: hub.clone() };
        let svc1 = CaService {
            pmt_id: 1,
            generation: 1,
            adapter: 0,
            hw_adapter: 0,
            hw_demux: 0,
            tsid: 1,
            sid: 100,
            pmt_pid: 600,
            pcr_pid: 601,
            ca: vec![CaDescriptor {
                caid: 0x0B00,
                pid: 650,
                private_data: Vec::new(),
            }],
            streams: vec![ms_ca::StreamPid {
                pid: 601,
                stream_type: 27,
            }],
            stream_descriptors: vec![Vec::new()],
            av_pids: vec![601],
            name: String::new(),
            provider: String::new(),
            sdt: None,
        };
        assert_eq!(sink.add_pmt(&svc1, false), TablesResult::Ok);
        assert_eq!(unpauses.load(Ordering::Relaxed), 1);

        // Update on channel 1 and adding channel 2 do not re-trigger unpause.
        assert_eq!(sink.add_pmt(&svc1, true), TablesResult::Ok);
        let svc2 = CaService {
            pmt_id: 2,
            sid: 101,
            pmt_pid: 700,
            pcr_pid: 701,
            ..svc1.clone()
        };
        assert_eq!(sink.add_pmt(&svc2, false), TablesResult::Ok);
        assert_eq!(unpauses.load(Ordering::Relaxed), 1);

        // Dropping both channels back to 0 and adding a fresh one triggers unpause again.
        sink.del_pmt(&svc1);
        sink.del_pmt(&svc2);
        assert_eq!(sink.add_pmt(&svc1, false), TablesResult::Ok);
        assert_eq!(unpauses.load(Ordering::Relaxed), 2);

        // close_dev closes loopback 10 and releases its slot, while sparing hardware DDCI 8.
        hub.open_device(8, Box::new(crate::ddci::NullWriter), false);
        assert!(hub.lock().ddci.loopback_owns_slot(0));
        sink.close_dev(8);
        assert!(
            hub.has_writer(8),
            "hardware DDCI writer must not be removed by close_loopback_device"
        );
        sink.close_dev(10);
        assert!(!hub.lock().ddci.loopback_owns_slot(0));
        assert!(!hub.has_writer(10));
    }

    #[cfg(all(feature = "linux-dvb", target_os = "linux"))]
    #[test]
    fn push_aligned_stream_carries_partial_packet_across_unaligned_reads() {
        let mut p1 = vec![0x11u8; 188];
        p1[0] = 0x47;
        let mut p2 = vec![0x22u8; 188];
        p2[0] = 0x47;
        let mut p3 = vec![0x33u8; 188];
        p3[0] = 0x47;

        let mut chunk1 = Vec::new();
        chunk1.extend_from_slice(&p1);
        chunk1.extend_from_slice(&p2[..50]);

        let mut chunk2 = Vec::new();
        chunk2.extend_from_slice(&p2[50..]);
        chunk2.extend_from_slice(&p3);

        let mut partial = Vec::new();
        let mut buf = TsBuf::with_packets(4);
        assert_eq!(
            linux::push_aligned_stream(&mut partial, &chunk1, &mut buf),
            188
        );
        assert_eq!(partial.len(), 50);
        assert_eq!(buf.as_bytes(), &p1[..]);

        buf.clear();
        assert_eq!(
            linux::push_aligned_stream(&mut partial, &chunk2, &mut buf),
            376
        );
        assert!(partial.is_empty());
        let mut expected = Vec::new();
        expected.extend_from_slice(&p2);
        expected.extend_from_slice(&p3);
        assert_eq!(buf.as_bytes(), &expected[..]);
    }

    #[test]
    fn loopback_reader_set_pids_propagates_ioctl_errors_without_updating_active_pids() {
        struct FailDemux;
        impl LoopbackDemuxOps for FailDemux {
            fn set_pes_filter_tap(&mut self, _pid: u16) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn add_pid(&mut self, _pid: u16) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn remove_pid(&mut self, _pid: u16) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn stop(&mut self) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn drain_ready(&mut self, _max_bytes: usize) -> usize {
                0
            }
            fn read_ts(&mut self, _buf: &mut TsBuf) -> Result<usize, TunerError> {
                Ok(0)
            }
            fn wait_readable(&mut self, _timeout: Duration) -> WaitReadable {
                WaitReadable::TimedOut
            }
        }

        let hub = DdciHub::new();
        let mut reader = EnigmaDdciReader::new(FailDemux, hub, 10);
        let pids = PidSet::from_pids([100]);
        assert!(matches!(reader.set_pids(&pids), Err(TunerError::Io(_))));
        assert!(reader.active_pids.is_empty());

        reader.active_pids.insert(100);
        assert!(matches!(
            reader.set_pids(&PidSet::new()),
            Err(TunerError::Io(_))
        ));
        assert!(!reader.active_pids.contains(&100));

        struct PartialFailDemux {
            added: Vec<u16>,
        }
        impl LoopbackDemuxOps for PartialFailDemux {
            fn set_pes_filter_tap(&mut self, pid: u16) -> io::Result<()> {
                self.added.push(pid);
                Ok(())
            }
            fn add_pid(&mut self, pid: u16) -> io::Result<()> {
                self.added.push(pid);
                Ok(())
            }
            fn remove_pid(&mut self, _pid: u16) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn stop(&mut self) -> io::Result<()> {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
            fn drain_ready(&mut self, _max_bytes: usize) -> usize {
                0
            }
            fn read_ts(&mut self, _buf: &mut TsBuf) -> Result<usize, TunerError> {
                Ok(0)
            }
            fn wait_readable(&mut self, _timeout: Duration) -> WaitReadable {
                WaitReadable::TimedOut
            }
        }

        let hub = DdciHub::new();
        let mut reader = EnigmaDdciReader::new(PartialFailDemux { added: Vec::new() }, hub, 11);
        reader.active_pids.insert(100);
        assert!(matches!(
            reader.set_pids(&PidSet::from_pids([200])),
            Err(TunerError::Io(_))
        ));
        assert_eq!(reader.dev.added, vec![200]);
        assert!(reader.active_pids.contains(&200));
        assert!(!reader.active_pids.contains(&100));
    }
}
