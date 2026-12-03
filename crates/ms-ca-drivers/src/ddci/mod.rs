//! DDCI driver (ddci.cpp): programs from tuners are remapped onto one CI adapter,
//! which gets a generated PAT/SDT/PMT/EIT; the CAM output is mapped back.

pub mod fifo;
pub mod psi;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use ms_ca::capmt::MAX_CA_PMT;
use ms_ca::{Program, ProgramTable, TablesResult};
use ms_ts::crc::crc32_mpeg2;

use fifo::Fifo;
use psi::dvb_put_string;
pub use psi::{buffer_to_ts, pid_from_ts, set_pid_ts, utc_time_bcd};

/// `#define DEFAULT_LOG LOG_DDCI` (ddci.cpp:54).
const DEFAULT_LOG: u32 = ms_log::LOG_DDCI;

pub const MAX_CHANNELS_ON_CI: usize = 8;
pub const DDCI_BUFFER: usize = 20000 * 188;
pub const MAX_ADAPTERS: usize = 100;
pub const DVB_FRAME: usize = 188;
/// `DDCI_SID` (`MAX_STREAMS + 1`): the stream id DDCI marks its pids with.
pub const DDCI_SID: i32 = 257; // MAX_STREAMS + 1 (stream.h:13)
pub const PID_STREAM_ID_UNDEFINED: i32 = -1;

/// One channel slot of a DDCI device (`ddci_pmt_t`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DdciPmt {
    pub id: i32,
    pub ver: i32,
    pub pcr_pid: i32,
    pub cc: i16,
    pub crc: u32,
    /// Emission clock (ms); 0 emits on the next tick.
    pub last_pmt: u64,
}

impl DdciPmt {
    /// The `memset(-1)` state of an unused slot.
    pub fn unused() -> Self {
        Self {
            id: -1,
            ver: -1,
            pcr_pid: -1,
            cc: -1,
            crc: u32::MAX,
            last_pmt: u64::MAX,
        }
    }
}

/// One mapping entry (`ddci_mapping_table_t`), keyed by `(adapter, pid)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
    pub ad: u16,
    pub pid: u16,
    pub ddci_pid: i32,
    pub ddci: i32,
    pub rewrite: bool,
    pub pmt: BTreeSet<i32>,
    pub filter_id: Option<usize>,
    /// Set when DDCI added the source pid itself (`pid_added`).
    pub pid_added: bool,
}

/// `--cam-ecm-trace` packet counts for one DDCI device since the last drain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableCounts {
    pub ecm_pkts: u64,
    pub emm_pkts: u64,
    /// Packets that start a section (at most one counted per packet).
    pub ecm_sections: u64,
    pub emm_sections: u64,
    /// Parity changes not kept because the window already had [`MAX_PARITY_CHANGES`].
    pub parity_dropped: u64,
}

/// An ECM PID whose table_id changed between 0x80 and 0x81: a crypto-period change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParityChange {
    pub dev: i32,
    pub ad: u16,
    pub pid: u16,
    pub table_id: u8,
    pub wall_ms: i64,
}

/// Parity changes kept between two drains; later ones are dropped and counted.
const MAX_PARITY_CHANGES: usize = 1024;
const CLASS_ECM: u8 = 1;
const CLASS_EMM: u8 = 2;

/// `--cam-ecm-trace`: ECM/EMM packets sent to each CAM. Only the table_id byte is read.
#[derive(Clone, Debug, Default)]
pub struct TableTrace {
    counts: BTreeMap<i32, TableCounts>,
    changes: Vec<ParityChange>,
    last_tid: BTreeMap<(i32, u16, u16), u8>,
}

impl TableTrace {
    /// Counts and parity changes since the last call.
    pub fn take(&mut self) -> (BTreeMap<i32, TableCounts>, Vec<ParityChange>) {
        (
            std::mem::take(&mut self.counts),
            std::mem::take(&mut self.changes),
        )
    }

    /// Forgets the baselines of `ad`'s PIDs that are no longer ECM PIDs (a retune reuses PIDs).
    fn retain_ecm(&mut self, dev: i32, ad: u16, classes: &[u8]) {
        self.last_tid.retain(|&(d, a, pid), _| {
            d != dev || a != ad || classes[usize::from(pid & 0x1FFF)] == CLASS_ECM
        });
    }

    fn packet(
        &mut self,
        dev: i32,
        ad: u16,
        pid: u16,
        class: u8,
        ts: &[u8],
        wall_ms: impl Fn() -> i64,
    ) {
        let tid = section_table_id(ts);
        let counts = self.counts.entry(dev).or_default();
        let parity = tid.filter(|&t| class == CLASS_ECM && matches!(t, 0x80 | 0x81));
        if class == CLASS_EMM {
            counts.emm_pkts += 1;
            counts.emm_sections += u64::from(tid.is_some());
            return;
        }
        counts.ecm_pkts += 1;
        counts.ecm_sections += u64::from(tid.is_some());
        let Some(table_id) = parity else {
            return;
        };
        let last = self.last_tid.insert((dev, ad, pid), table_id);
        if last.is_none_or(|last| last == table_id) {
            return;
        }
        if self.changes.len() >= MAX_PARITY_CHANGES {
            self.counts.entry(dev).or_default().parity_dropped += 1;
            return;
        }
        self.changes.push(ParityChange {
            dev,
            ad,
            pid,
            table_id,
            wall_ms: wall_ms(),
        });
    }
}

/// The table_id of a section that starts in this TS packet, if any.
fn section_table_id(ts: &[u8]) -> Option<u8> {
    if ts.len() < DVB_FRAME || ts[1] & 0x40 == 0 || ts[3] & 0xC0 != 0 {
        return None;
    }
    let start = match (ts[3] >> 4) & 0x3 {
        1 => 4,
        3 => 5 + usize::from(ts[4]),
        _ => return None,
    };
    let pointer = usize::from(*ts.get(start)?);
    ts.get(start + 1 + pointer)
        .copied()
        .filter(|&tid| start + 1 + pointer < DVB_FRAME && tid != 0xFF)
}

fn wall_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn wall_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Cached per-adapter PID lookup tables on [`DdciDevice`] to avoid per-batch zeroing.
#[derive(Clone, Debug)]
struct AdapterMapCache {
    ad_dd: Box<[u16; 8192]>,
    dd_ad: Box<[u16; 8192]>,
    ecm_pids: [u64; 128],
    classes: Option<Box<[u8; 8192]>>,
    last_pairs: Vec<(u16, u16)>,
    last_ecms: Vec<u16>,
    last_emms: Vec<u16>,
}

impl AdapterMapCache {
    #[cold]
    #[inline(never)]
    fn new() -> Self {
        Self {
            ad_dd: vec![0u16; 8192]
                .into_boxed_slice()
                .try_into()
                .expect("8192 pid slots"),
            dd_ad: vec![0u16; 8192]
                .into_boxed_slice()
                .try_into()
                .expect("8192 pid slots"),
            ecm_pids: [0u64; 128],
            classes: None,
            last_pairs: Vec::new(),
            last_ecms: Vec::new(),
            last_emms: Vec::new(),
        }
    }
}

/// One DDCI device (`ddci_device_t`).
#[derive(Clone, Debug)]
pub struct DdciDevice {
    pub enabled: bool,
    pub id: i32,
    pub channels: i32,
    pub max_channels: usize,
    pub pmt: [DdciPmt; MAX_CHANNELS_ON_CI + 1],
    pub cat_processed: bool,
    pub cat_owner: Option<u16>,
    pub read_index: Vec<u64>,
    pub read_index_init: Vec<bool>,
    pub last_pat: u64,
    pub last_sdt: u64,
    pub psi_changed: bool,
    pub tid: u16,
    pub ver: i32,
    pub sdt_ver: i32,
    pub sdt_data_mask: u32,
    pub pat_cc: i16,
    pub sdt_cc: i16,
    pub eit_cc: i16,
    pub disable_cat: bool,
    /// True for an Enigma2 DVR loopback device (`--enigma-ddci`, #1527).
    pub loopback: bool,
    /// Claimed `/dev/ciN` slot for an Enigma2 loopback (`None` on hardware DDCI).
    pub ci_slot: Option<u32>,
    /// Reservation state for `ci_slot`; released on close so tuners may reclaim.
    pub slot_claimed: bool,
    pub mapping: BTreeMap<(u16, u16), Mapping>,
    /// CAT-listed EMM pids, never swept by updates.
    pub emm_pids: BTreeSet<(u16, u16)>,
    /// Monotonic mapped ECM packet total per host adapter for `cam_stuck` input gating.
    pub adapter_ecm_pkts: BTreeMap<u16, u64>,
    /// Smoothed live CI input bitrate (bits/s) for `--ca-balance bw`.
    pub tx_bps: u64,
    tx_window_bytes: u64,
    tx_window_start_ms: u64,
    tx_last_ms: u64,
    map_cache: BTreeMap<u16, AdapterMapCache>,
    pub fifo: Fifo,
}

impl DdciDevice {
    /// A zero-initialised enabled device (`ddci_device_t d = {}` plus `enabled = 1`).
    pub fn new(id: i32, max_channels: usize) -> Self {
        Self {
            enabled: true,
            id,
            channels: 0,
            max_channels: max_channels.min(MAX_CHANNELS_ON_CI),
            pmt: [DdciPmt::default(); MAX_CHANNELS_ON_CI + 1],
            cat_processed: false,
            cat_owner: None,
            read_index: vec![0; MAX_ADAPTERS],
            read_index_init: vec![false; MAX_ADAPTERS],
            last_pat: 0,
            last_sdt: 0,
            psi_changed: false,
            tid: 0,
            ver: 0,
            sdt_ver: 0,
            sdt_data_mask: 0,
            pat_cc: 0,
            sdt_cc: 0,
            eit_cc: 0,
            disable_cat: false,
            loopback: false,
            ci_slot: None,
            slot_claimed: false,
            mapping: BTreeMap::new(),
            emm_pids: BTreeSet::new(),
            adapter_ecm_pkts: BTreeMap::new(),
            tx_bps: 0,
            tx_window_bytes: 0,
            tx_window_start_ms: 0,
            tx_last_ms: 0,
            map_cache: BTreeMap::new(),
            fifo: Fifo::new(DDCI_BUFFER),
        }
    }

    /// Updates the rolling 1 s CI input bitrate estimate from written payload bytes.
    pub fn record_tx_bytes(&mut self, bytes: usize, now_ms: u64) {
        if bytes == 0 {
            return;
        }
        let added = bytes as u64;
        if self.tx_window_start_ms == 0 || now_ms < self.tx_window_start_ms {
            self.tx_window_start_ms = now_ms;
            self.tx_window_bytes = added;
            self.tx_last_ms = now_ms;
            return;
        }
        self.tx_window_bytes = self.tx_window_bytes.saturating_add(added);
        self.tx_last_ms = now_ms;
        let elapsed = now_ms.saturating_sub(self.tx_window_start_ms);
        if elapsed >= 1000 {
            let sample = self.tx_window_bytes.saturating_mul(8_000) / elapsed;
            self.tx_bps = if self.tx_bps == 0 {
                sample
            } else {
                (self.tx_bps / 2).saturating_add(sample / 2)
            };
            self.tx_window_bytes = 0;
            self.tx_window_start_ms = now_ms;
        }
    }

    /// Live CI input bitrate (bits/s), decaying to 0 when idle or empty.
    pub fn effective_tx_bps(&self, now_ms: u64) -> u64 {
        if self.channels <= 0
            || self.tx_last_ms == 0
            || now_ms.saturating_sub(self.tx_last_ms) >= 2_000
        {
            return 0;
        }
        if self.tx_bps > 0 {
            self.tx_bps
        } else {
            self.tx_window_bytes.saturating_mul(8)
        }
    }

    fn reset_tx_bps(&mut self) {
        self.tx_bps = 0;
        self.tx_window_bytes = 0;
        self.tx_window_start_ms = 0;
        self.tx_last_ms = 0;
    }

    fn has_adapter_mapping(&self, ad: u16) -> bool {
        self.mapping.values().any(|m| m.ad == ad && m.rewrite)
    }

    /// `memset(&d->pmt, -1)`: every slot unused.
    pub fn clear_slots(&mut self) {
        self.pmt = [DdciPmt::unused(); MAX_CHANNELS_ON_CI + 1];
    }

    /// State after `ddci_open_device`.
    pub fn opened(id: i32) -> Self {
        let mut d = Self::new(id, MAX_CHANNELS_ON_CI);
        d.clear_slots();
        d
    }

    /// State after `ddci_open_enigma` for an Enigma2 DVR loopback device.
    pub fn opened_loopback(id: i32, ci_slot: Option<u32>) -> Self {
        let mut d = Self::opened(id);
        d.loopback = true;
        d.ci_slot = ci_slot;
        d.slot_claimed = ci_slot.is_some();
        d
    }

    fn get_ddci_pid(&self, dpid: i32) -> Option<&Mapping> {
        self.mapping.values().find(|m| m.ddci_pid == dpid)
    }

    /// `find_ddci_pid`: the first DDCI-side pid from `pid` up that is free.
    fn find_ddci_pid(&self, pid: u16) -> i32 {
        if matches!(pid, 0 | 17 | 18) || pid > 8191 {
            ms_log::log_and_return!(-1, "pid {} invalid or reserved", pid);
        }
        if matches!(pid, 1 | 20) {
            let dpid = i32::from(pid);
            return if self.get_ddci_pid(dpid).is_none() {
                dpid
            } else {
                -1
            };
        }
        (i32::from(pid)..8191)
            .find(|&p| !matches!(p, 0 | 1 | 17 | 18 | 20) && self.get_ddci_pid(p).is_none())
            .unwrap_or(-1)
    }

    fn slots(&self) -> std::ops::Range<usize> {
        0..self.max_channels.min(MAX_CHANNELS_ON_CI + 1)
    }

    fn bump_versions(&mut self) {
        self.ver = (self.ver + 1) & 0xF;
        self.sdt_ver = (self.sdt_ver + 1) & 0xF;
    }
}

/// A DDCI channel entry (`Sddci_channel`): candidate devices for a sid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Channel {
    pub ddci: Vec<u8>,
    pub sid: u16,
    pub name: String,
    pub locked: bool,
}

/// The CA view DDCI reads (`ca_devices[i]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CamInfo {
    pub enabled: bool,
    pub initialized: bool,
    pub multiple_pmt: usize,
    pub max_ca_pmt: usize,
}

/// Adapter pid entry (`SPid`): stream ids and the deleted flag.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PidEntry {
    pub sids: BTreeSet<i32>,
    pub deleted: bool,
}

/// Per-adapter state DDCI touches.
#[derive(Clone, Debug, Default)]
pub struct AdapterState {
    pub transponder_id: u16,
    pub pids: BTreeMap<u16, PidEntry>,
    /// The adapter's real pid table (`find_pid` in C++), mirrored by the
    /// runtime: pid -> owned by at least one stream (`!p->sid.empty()`).
    pub client_pids: BTreeMap<u16, bool>,
}

/// TS buffer of an adapter (`ad->buf`, `ad->rlen`, `ad->lbuf = buf.len()`).
#[derive(Clone, Debug)]
pub struct TsBuffer {
    pub id: u16,
    pub buf: Vec<u8>,
    pub rlen: usize,
}

/// Contiguous TS+PSI write payload prepared under the DDCI lock (idle-edge null handled by writer).
pub struct PreparedDdciWrite {
    pub dev_id: i32,
    data: Vec<u8>,
    runs: Vec<(usize, usize)>,
}

impl PreparedDdciWrite {
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.data.len()
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    pub fn take_data(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.data)
    }

    pub fn runs(&self) -> &[(usize, usize)] {
        &self.runs
    }
}

/// Write side of the CI device (`writev` on `ad2->fe`).
pub trait CiWriter {
    fn writev(&mut self, iov: &[&[u8]]) -> isize;

    /// `errno` left by the last failed `writev`, for the incomplete-write log.
    fn last_errno(&self) -> i32 {
        0
    }

    /// `strerror(errno)` of the last failed `writev`.
    fn last_error(&self) -> &str {
        ""
    }

    /// `ad->fe` of the CI adapter.
    fn fd(&self) -> i32 {
        -1
    }

    /// `ad->fe_sock` of the CI adapter (always -1 in `ddci_open_device`).
    fn socket(&self) -> i32 {
        -1
    }
}

/// Multi-CAM DDCI selection strategy (`--ca-balance`, DEV-305).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CamBalancePolicy {
    /// C++ default: fewest active channels (`min d.channels`).
    #[default]
    Slots,
    /// Lowest live CI input bitrate (`effective_tx_bps`), tie-breaking on fewest channels.
    Bandwidth,
    /// Prefer a non-full CAM already serving the host adapter, else most-loaded non-full CAM.
    Pack,
}

/// All DDCI devices plus the global state ddci.cpp shares with the rest of C++.
pub struct Ddci {
    /// `ddci_devices[]`, by adapter index.
    pub devices: BTreeMap<usize, DdciDevice>,
    pub channels: BTreeMap<u16, Channel>,
    /// `ca_devices[]` by adapter index.
    pub cams: BTreeMap<usize, CamInfo>,
    /// `ca[dvbca_id].ad_info[i]` CAID/mask pairs.
    pub caid_masks: BTreeMap<usize, Vec<(u16, u16)>>,
    /// Adapters that exist (`a[i]`), with their pid tables.
    pub adapters: BTreeMap<u16, AdapterState>,
    /// CAT section filters: id → (adapter, device index).
    pub filters: BTreeMap<usize, (u16, usize)>,
    pmt_sids: BTreeMap<i32, u16>,
    next_filter: usize,
    /// `getTick()` in ms.
    pub now_ms: u64,
    /// Fixed UTC Unix time (s) for `create_eit` in tests; `None` reads `SystemTime::now()`.
    pub now_unix: Option<u64>,
    /// `--cam-ecm-trace` (diag-log); `None` adds one branch per mapped packet.
    pub table_trace: Option<TableTrace>,
    /// Multi-CAM selection policy (`--ca-balance`).
    pub balance_policy: CamBalancePolicy,
    psi_scratch: Vec<u8>,
    sync_version: u64,
}

impl Default for Ddci {
    fn default() -> Self {
        Self::new()
    }
}

fn push_from_fifo_to_adapter(
    dev: usize,
    dev_id: i32,
    fifo: &Fifo,
    ri: &mut u64,
    ad: &mut TsBuffer,
    mapping: &[u16; 8192],
    max_len: usize,
) {
    if fifo.write_index == *ri {
        return;
    }
    let mut i = 0usize;
    let mut popped = 0usize;
    let adapter_id = i64::try_from(dev).unwrap_or(i64::MAX);
    let mut scratch = [0u8; DVB_FRAME];
    while i + DVB_FRAME < max_len {
        if i < ad.rlen && i + DVB_FRAME <= ad.buf.len() {
            if pid_from_ts(&ad.buf[i..]) != 0x1FFF {
                i += DVB_FRAME;
                continue;
            }
            let n = fifo.pop_offset(&mut ad.buf[i..i + DVB_FRAME], ri, adapter_id);
            if n == 0 {
                break;
            }
            popped += n;
            let pid = pid_from_ts(&ad.buf[i..]);
            let dpid = mapping[usize::from(pid & 0x1FFF)];
            if dpid == 0 {
                ms_log::debugm_hot!(
                    "Skipping pid {}, ddci_pid {} on adapter {} DDCI {}",
                    pid,
                    dpid,
                    ad.id,
                    dev_id
                );
                set_pid_ts(&mut ad.buf[i..], 0x1FFF);
                continue;
            }
            set_pid_ts(&mut ad.buf[i..], dpid);
            ms_log::debugm_hot!(
                "DDCI {} pid {} -> AD {} pid {}, pos {}, len {}, left {} [ri {}]",
                dev_id,
                pid,
                ad.id,
                dpid,
                i / DVB_FRAME,
                n,
                fifo.write_index.wrapping_sub(*ri),
                *ri
            );
            ms_log::dump_packets!("DDCI -> AD", &ad.buf[i..i + DVB_FRAME], i as i64);
            i += DVB_FRAME;
        } else {
            let n = fifo.pop_offset(&mut scratch, ri, adapter_id);
            if n == 0 {
                break;
            }
            if n < DVB_FRAME {
                scratch[n..].fill(0);
            }
            popped += n;
            let pid = pid_from_ts(&scratch);
            let dpid = mapping[usize::from(pid & 0x1FFF)];
            if dpid == 0 {
                ms_log::debugm_hot!(
                    "Skipping pid {}, ddci_pid {} on adapter {} DDCI {}",
                    pid,
                    dpid,
                    ad.id,
                    dev_id
                );
                continue;
            }
            set_pid_ts(&mut scratch, dpid);
            if i + DVB_FRAME <= ad.buf.len() {
                ad.buf[i..i + DVB_FRAME].copy_from_slice(&scratch);
            } else {
                if ad.buf.len() < i {
                    ad.buf.resize(i, 0);
                }
                ad.buf.extend_from_slice(&scratch);
            }
            ad.rlen = i + DVB_FRAME;
            ms_log::debugm_hot!(
                "DDCI {} pid {} -> AD {} pid {}, pos {}, len {}, left {} [ri {}]",
                dev_id,
                pid,
                ad.id,
                dpid,
                i / DVB_FRAME,
                n,
                fifo.write_index.wrapping_sub(*ri),
                *ri
            );
            ms_log::dump_packets!("DDCI -> AD", &ad.buf[i..i + DVB_FRAME], i as i64);
            i += DVB_FRAME;
        }
    }
    ms_log::debugm_hot!(
        "popped {} bytes from fifo up to index {}, rlen {}, lbuf {}, left in fifo {}",
        popped,
        i,
        ad.rlen,
        max_len,
        fifo.write_index.wrapping_sub(*ri)
    );
}

impl Ddci {
    pub fn new() -> Self {
        Self {
            devices: BTreeMap::new(),
            channels: BTreeMap::new(),
            cams: BTreeMap::new(),
            caid_masks: BTreeMap::new(),
            adapters: BTreeMap::new(),
            filters: BTreeMap::new(),
            pmt_sids: BTreeMap::new(),
            next_filter: 0,
            now_ms: 0,
            now_unix: None,
            table_trace: None,
            balance_policy: CamBalancePolicy::Slots,
            psi_scratch: Vec::new(),
            sync_version: 1,
        }
    }

    /// Monotonic counter of DDCI state read by `CaRuntime::sync_ddci`.
    pub fn sync_version(&self) -> u64 {
        self.sync_version
    }

    /// Marks `sync_ddci`-visible hub state changed.
    pub fn bump_sync_version(&mut self) {
        self.sync_version = self.sync_version.wrapping_add(1);
    }

    pub fn create_adapter(&mut self, id: u16) {
        if let std::collections::btree_map::Entry::Vacant(e) = self.adapters.entry(id) {
            e.insert(AdapterState::default());
            self.bump_sync_version();
        }
    }

    /// `set_ca_channels`: CAPMT count and programs per CAPMT of each `-c` CA.
    pub fn set_ca_channels(&mut self, channels: &[ms_config::CaChannels]) {
        for c in channels {
            let cam = self.cams.entry(usize::from(c.adapter)).or_default();
            cam.multiple_pmt = usize::try_from(c.multiple_pmt).unwrap_or(0);
            // C++ keeps a negative count from malformed input; 0 sends no CAPMT either.
            cam.max_ca_pmt = usize::try_from(c.max_ca_pmt).unwrap_or(0);
        }
    }

    /// `add_caid_mask(dvbca_id, i, caid, mask)`.
    pub fn add_caid_mask(&mut self, i: usize, caid: u16, mask: u16) {
        self.caid_masks.entry(i).or_default().push((caid, mask));
    }

    fn get_ddci(&self, i: i32) -> Option<&DdciDevice> {
        let i = usize::try_from(i).ok()?;
        self.devices.get(&i).filter(|d| d.enabled)
    }

    /// True when `id` is an enabled Enigma2 DVR loopback DDCI device.
    pub fn is_loopback(&self, id: usize) -> bool {
        self.get_ddci(id as i32).is_some_and(|d| d.loopback)
    }

    /// True when any Enigma2 loopback currently claims `/dev/ci{slot}`.
    pub fn loopback_owns_slot(&self, slot: u32) -> bool {
        self.devices
            .values()
            .any(|d| d.loopback && d.slot_claimed && d.ci_slot == Some(slot))
    }

    /// Claimed `/dev/ciN` slot of loopback adapter `id`, or `None`.
    pub fn loopback_slot_for(&self, id: usize) -> Option<u32> {
        self.get_ddci(id as i32)
            .filter(|d| d.loopback && d.slot_claimed)
            .and_then(|d| d.ci_slot)
    }

    /// Releases a loopback device's CI slot claim on close.
    pub fn release_loopback_claim(&mut self, id: usize) -> Option<u32> {
        let d = self.devices.get_mut(&id)?;
        if d.loopback {
            d.slot_claimed = false;
            return d.ci_slot;
        }
        None
    }

    /// Resets a device's output FIFO and all reader cursors (`ddci_output_shed`).
    pub fn reset_output_fifo(&mut self, dev: usize) -> usize {
        let Some(d) = self.devices.get_mut(&dev) else {
            return 0;
        };
        let min_ri = d
            .read_index
            .iter()
            .zip(d.read_index_init.iter())
            .filter_map(|(&ri, &init)| init.then_some(ri))
            .min()
            .unwrap_or(0);
        let left = d
            .fifo
            .write_index
            .saturating_sub(min_ri)
            .min(d.fifo.capacity() as u64) as usize;
        if d.channels == 0 {
            d.fifo.release();
        } else {
            d.fifo.reset();
        }
        d.read_index.fill(0);
        d.read_index_init.fill(false);
        left
    }

    /// Current active channel count of DDCI device `dev`.
    pub fn active_channel_count(&self, dev: usize) -> i32 {
        self.devices.get(&dev).map_or(0, |d| d.channels)
    }

    /// `is_ca_initializing`.
    pub fn is_ca_initializing(&self, i: usize) -> bool {
        self.cams
            .get(&i)
            .is_some_and(|c| c.enabled && !c.initialized)
    }

    /// `get_max_pmt_for_ca`.
    pub fn max_pmt_for_ca(&self, i: usize) -> usize {
        match self.cams.get(&i) {
            Some(c) if c.enabled => (c.multiple_pmt + 1) * c.max_ca_pmt,
            _ => MAX_CA_PMT,
        }
    }

    fn ca_multiple_pmt(&self, i: i32) -> usize {
        usize::try_from(i)
            .ok()
            .and_then(|i| self.cams.get(&i))
            .filter(|c| c.enabled)
            .map_or(0, |c| c.multiple_pmt)
    }

    // ---- adapter pid table (adapter.cpp) ----

    /// `post_tune` on a CI adapter: pid 0 for the generated PAT.
    pub fn post_tune_ci(&mut self, ad: u16) {
        if self.find_pid(ad, 0).is_none_or(|p| p.deleted) {
            self.mark_pid_add(PID_STREAM_ID_UNDEFINED, ad, 0);
        }
    }

    /// `find_pid`.
    pub fn find_pid(&self, ad: u16, pid: u16) -> Option<&PidEntry> {
        self.adapters.get(&ad)?.pids.get(&pid)
    }

    /// `mark_pid_add`.
    pub fn mark_pid_add(&mut self, sid: i32, ad: u16, pid: u16) {
        let Some(a) = self.adapters.get_mut(&ad) else {
            return;
        };
        let p = a.pids.entry(pid).or_default();
        let was_ddci = !p.deleted && p.sids.contains(&DDCI_SID);
        if sid != PID_STREAM_ID_UNDEFINED {
            p.sids.insert(sid);
        }
        p.deleted = false;
        let now_ddci = !p.deleted && p.sids.contains(&DDCI_SID);
        if was_ddci != now_ddci {
            self.bump_sync_version();
        }
    }

    /// `mark_pid_deleted` (no filter keep-alive).
    pub fn mark_pid_deleted(&mut self, ad: u16, sid: i32, pid: u16) {
        let Some(p) = self
            .adapters
            .get_mut(&ad)
            .and_then(|a| a.pids.get_mut(&pid))
        else {
            return;
        };
        let was_ddci = !p.deleted && p.sids.contains(&DDCI_SID);
        if sid == PID_STREAM_ID_UNDEFINED {
            p.sids.clear();
            p.deleted = true;
            if was_ddci {
                self.bump_sync_version();
            }
            return;
        }
        p.sids.remove(&sid);
        if p.sids.is_empty() {
            p.deleted = true;
        }
        let now_ddci = !p.deleted && p.sids.contains(&DDCI_SID);
        if was_ddci != now_ddci {
            self.bump_sync_version();
        }
    }

    // ---- mapping table ----

    /// The PMT ids in the device's slots, in slot order; unused slots skipped.
    pub fn slot_pmts(&self, dev: usize) -> Vec<i32> {
        self.devices
            .get(&dev)
            .map(|d| d.pmt.iter().map(|p| p.id).filter(|&id| id >= 0).collect())
            .unwrap_or_default()
    }

    /// The DDCI pids of `es_pids` that are mapped for `pmt_id` on `dev`.
    pub fn es_ddci_pids(&self, dev: usize, ad: u16, pmt_id: i32, es_pids: &[u16]) -> Vec<u16> {
        let Some(d) = self.devices.get(&dev) else {
            return Vec::new();
        };
        es_pids
            .iter()
            .filter_map(|&pid| {
                let m = d.mapping.get(&(ad, pid))?;
                (m.ddci_pid >= 0 && m.pmt.contains(&pmt_id))
                    .then_some(u16::try_from(m.ddci_pid).ok())
                    .flatten()
            })
            .collect()
    }

    /// `add_pid_mapping_table`: the DDCI-side pid, or -1.
    pub fn add_pid_mapping_table(
        &mut self,
        ad: u16,
        pid: u16,
        pmt: i32,
        dev: usize,
        force_add_pid: bool,
    ) -> i32 {
        let Some(d) = self.devices.get_mut(&dev) else {
            return -1;
        };
        if matches!(pid, 17 | 18) || (pid == 0 && !d.loopback) {
            ms_log::log_and_return!(-1, "pid {} reserved on DDCI", pid);
        }
        if !d.mapping.contains_key(&(ad, pid)) {
            // Loopback maps PAT to 0 so demuxN passes generated PAT; dropped at push.
            let ddci_pid = if pid == 0 { 0 } else { d.find_ddci_pid(pid) };
            if ddci_pid < 0 {
                ms_log::log_and_return!(
                    -1,
                    "could not add pid {} and ad {} to the mapping table",
                    pid,
                    ad
                );
            }
            let id = d.id;
            d.mapping.insert(
                (ad, pid),
                Mapping {
                    ad,
                    pid,
                    ddci_pid,
                    ddci: id,
                    rewrite: true,
                    pmt: BTreeSet::new(),
                    filter_id: None,
                    pid_added: false,
                },
            );
        }
        let d_id = d.id;
        let Some(m) = d.mapping.get_mut(&(ad, pid)) else {
            return -1;
        };
        let ddci_pid = m.ddci_pid;
        if ddci_pid < 0 {
            ms_log::log_and_return!(
                -1,
                "could not add pid {} and ad {} to the mapping table",
                pid,
                ad
            );
        }
        if m.pmt.contains(&pmt) {
            // Already mapped: re-sends keep the stored PCR pid.
            ms_log::logm!(
                "Adapter {} pid {} already mapped to pmt {}, already added {}",
                ad,
                pid,
                pmt,
                u8::from(m.pid_added)
            );
            return ddci_pid;
        }
        let add_pid = m.pmt.is_empty();
        m.pmt.insert(pmt);
        if add_pid && force_add_pid {
            m.pid_added = true;
            if pid == 1 {
                let f = self.next_filter;
                self.next_filter += 1;
                self.filters.insert(f, (ad, dev));
                self.bump_sync_version();
                if let Some(m) = self
                    .devices
                    .get_mut(&dev)
                    .and_then(|d| d.mapping.get_mut(&(ad, pid)))
                {
                    m.filter_id = Some(f);
                }
            }
            self.mark_pid_add(DDCI_SID, ad, pid);
        }
        if add_pid {
            self.mark_pid_add(DDCI_SID, d_id as u16, ddci_pid as u16);
        }
        // `m->ad`/`m->pid` are the entry's own (ad, pid).
        ms_log::log!(
            "mapped adapter {} ({}) pid {} ({}) to {}, pmt {}",
            ad,
            ad,
            pid,
            pid,
            ddci_pid,
            pmt
        );
        ddci_pid
    }

    /// `dump_mapping_table`: the debug dump of every enabled device's mappings.
    fn dump_mapping_table(&self) {
        // The C++ builds the per-entry PMT list only when the mask is on.
        if !ms_log::enabled(DEFAULT_LOG) {
            return;
        }
        ms_log::logm!("Mapping Table for all devices");
        for d in self.devices.values().filter(|d| d.enabled) {
            for m in d.mapping.values() {
                let mut out = String::new();
                for elem in &m.pmt {
                    out.push_str(&format!("{elem} "));
                }
                ms_log::logm!(
                    "DD {}, ddpid {}, adapter {} pid {}, rewrite {}: {} PMTS {}",
                    m.ddci,
                    m.ddci_pid,
                    m.ad,
                    m.pid,
                    u8::from(m.rewrite),
                    m.pmt.len(),
                    out
                );
            }
        }
    }

    /// `get_pid_mapping_allddci`.
    pub fn get_pid_mapping_allddci(&self, ad: u16, pid: u16) -> Option<&Mapping> {
        self.devices
            .values()
            .filter(|d| d.enabled)
            .find_map(|d| d.mapping.get(&(ad, pid)))
    }

    fn release_mapping_entry(&mut self, dev_id: i32, ad: u16, pmt: i32, m: &Mapping) {
        let pid = m.pid;
        let ddci_pid = m.ddci_pid;
        ms_log::log!(
            "Deleting ad {} pmt {} pid {} ddci_pid {}",
            ad,
            pmt,
            pid,
            ddci_pid
        );
        // Shared ddci_pid (e.g. loopback PAT 0): drop CI entry only for the last user.
        let still_shared = usize::try_from(dev_id)
            .ok()
            .and_then(|dev| self.devices.get(&dev))
            .is_some_and(|d| {
                d.mapping
                    .values()
                    .any(|u| u.ddci_pid == ddci_pid && (u.ad != ad || u.pid != pid))
            });
        if !still_shared && self.find_pid(dev_id as u16, ddci_pid as u16).is_some() {
            self.mark_pid_deleted(dev_id as u16, DDCI_SID, ddci_pid as u16);
        }
        if let Some(f) = m.filter_id
            && self.filters.remove(&f).is_some()
        {
            self.bump_sync_version();
        }
        if m.pid_added {
            ms_log::logm!(
                "Marking pid {} deleted on adapter {} (initial ad {} pid {})",
                ddci_pid,
                dev_id,
                ad,
                pid
            );
            self.mark_pid_deleted(ad, DDCI_SID, pid);
        }
    }

    /// `del_pmt_mapping_table`.
    pub fn del_pmt_mapping_table(&mut self, dev: usize, ad: u16, pmt: i32) {
        let Some(d) = self.devices.get_mut(&dev) else {
            return;
        };
        let dev_id = d.id;
        let mut released = Vec::new();
        // EMM pids belong to the adapter, not to slot 0's PMT (DEV-290).
        let emm = &d.emm_pids;
        for m in d.mapping.values_mut() {
            if m.ad != ad || emm.contains(&(ad, m.pid)) {
                continue;
            }
            m.pmt.remove(&pmt);
            if m.pmt.is_empty() {
                released.push(m.clone());
            }
        }
        for m in &released {
            d.mapping.remove(&(ad, m.pid));
        }
        for m in released {
            self.release_mapping_entry(dev_id, ad, pmt, &m);
        }
        self.drop_orphan_emm(dev, ad);
        if let Some(d) = self.devices.get_mut(&dev) {
            if !d.mapping.values().any(|m| m.ad == ad) {
                d.adapter_ecm_pkts.remove(&ad);
            }
            if !d.mapping.values().any(|m| m.ad == ad && m.rewrite) {
                let ad_idx = usize::from(ad);
                if let Some(ri) = d.read_index.get_mut(ad_idx) {
                    *ri = 0;
                }
                if let Some(init) = d.read_index_init.get_mut(ad_idx) {
                    *init = false;
                }
            }
        }
        self.handover_cat_owner(dev, ad);
    }

    /// Promotes a surviving adapter onto mandatory `PID 1`/`20` once `old_ad` leaves.
    fn handover_cat_owner(&mut self, dev: usize, old_ad: u16) {
        let (dev_id, next_ad, pmts) = {
            let Some(d) = self.devices.get_mut(&dev) else {
                return;
            };
            if d.cat_owner != Some(old_ad) || d.mapping.values().any(|m| m.ad == old_ad) {
                return;
            }
            d.cat_owner = None;
            d.cat_processed = false;
            let next_ad = d
                .slots()
                .find_map(|i| {
                    let id = d.pmt[i].id;
                    (id >= 0).then(|| {
                        d.mapping
                            .values()
                            .find(|m| m.ad != old_ad && m.pmt.contains(&id))
                            .map(|m| m.ad)
                    })?
                })
                .or_else(|| {
                    d.mapping
                        .values()
                        .filter(|m| m.ad != old_ad)
                        .map(|m| m.ad)
                        .min()
                });
            let Some(next_ad) = next_ad else {
                return;
            };
            let pmts: BTreeSet<i32> = d
                .mapping
                .values()
                .filter(|m| m.ad == next_ad)
                .flat_map(|m| m.pmt.iter().copied())
                .collect();
            if pmts.is_empty() {
                return;
            }
            d.cat_owner = Some(next_ad);
            d.cat_processed = false;
            (d.id, next_ad, pmts)
        };
        ms_log::log!(
            "Handing DDCI {} CAT/TDT ownership from adapter {} to adapter {}",
            dev_id,
            old_ad,
            next_ad
        );
        for pid in [1u16, 20] {
            for &pmt_id in &pmts {
                self.add_pid_mapping_table(next_ad, pid, pmt_id, dev, true);
            }
        }
    }

    /// Unmaps an adapter's EMM pids with its last PMT (DEV-290); C++ ties them to slot 0's
    /// PMT, which may be another adapter's, and a stale entry blocks every later CAT.
    fn drop_orphan_emm(&mut self, dev: usize, ad: u16) {
        let Some(d) = self.devices.get_mut(&dev) else {
            return;
        };
        if !d.emm_pids.iter().any(|&(a, _)| a == ad)
            || d.mapping
                .values()
                .any(|m| m.ad == ad && !d.emm_pids.contains(&(ad, m.pid)))
        {
            return;
        }
        let dev_id = d.id;
        let pids: Vec<u16> = d
            .emm_pids
            .iter()
            .filter(|&&(a, _)| a == ad)
            .map(|&(_, p)| p)
            .collect();
        d.emm_pids.retain(|&(a, _)| a != ad);
        d.cat_processed = false;
        ms_log::log!(
            "DDCI {}: adapter {} has no PMT left, dropping its EMM pids {:?}",
            dev_id,
            ad,
            pids
        );
        let released: Vec<Mapping> = pids
            .iter()
            .filter_map(|&p| d.mapping.remove(&(ad, p)))
            .collect();
        for m in released {
            self.release_mapping_entry(dev_id, ad, -1, &m);
        }
    }

    /// `unmap_removed_pids`: unmap the pids an update dropped.
    fn unmap_removed_pids(&mut self, dev: usize, ad: u16, pmt: &Program) -> usize {
        let Some(d) = self.devices.get_mut(&dev) else {
            return 0;
        };
        let dev_id = d.id;
        let loopback = d.loopback;
        let emm = d.emm_pids.clone();
        let still_needed = |pid: u16| {
            pid == pmt.pid
                || pid == pmt.pcr_pid
                || pid == 1
                || pid == 20
                || (loopback && matches!(pid, 0 | 16))
                || emm.contains(&(ad, pid))
                || pmt.streams.iter().any(|s| s.pid == pid)
                || pmt.caids.iter().any(|c| c.pid == pid)
        };
        let mut released = Vec::new();
        for m in d.mapping.values_mut() {
            if m.ad != ad || !m.pmt.contains(&pmt.id) || still_needed(m.pid) {
                continue;
            }
            m.pmt.remove(&pmt.id);
            if m.pmt.is_empty() {
                released.push(m.clone());
            }
        }
        for m in &released {
            d.mapping.remove(&(ad, m.pid));
        }
        let n = released.len();
        for m in released {
            self.release_mapping_entry(dev_id, ad, pmt.id, &m);
        }
        n
    }

    // ---- channel selection ----

    /// `create_channel_for_pmt`: ready DDCIs whose CAIDs match; initializing ones force a retry.
    fn create_channel_for_pmt(&self, pmt: &Program) -> Result<Channel, TablesResult> {
        let mut c = Channel::default();
        let mut saw_initializing = false;
        for (&i, _) in self.devices.iter().filter(|(_, d)| d.enabled) {
            if self.is_ca_initializing(i) {
                saw_initializing = true;
                continue;
            }
            for &(caid, mask) in self.caid_masks.get(&i).map_or(&[][..], Vec::as_slice) {
                if pmt.match_caid(caid, mask) {
                    ms_log::log!(
                        "DDCI {} CAID {:04X} and mask {:04X} matched PMT {}",
                        i,
                        caid,
                        mask,
                        pmt.id
                    );
                    c.ddci.push(i as u8);
                    c.sid = pmt.sid;
                    c.name = pmt.name.chars().take(49).collect();
                }
            }
        }
        if c.ddci.is_empty() && saw_initializing {
            return Err(TablesResult::Retry);
        }
        Ok(c)
    }

    /// `find_ddci_for_pmt`: picks a ready non-full candidate according to `balance_policy`.
    fn find_ddci_for_pmt(&self, c: &Channel, pmt: &Program) -> Result<i32, TablesResult> {
        let mut best: Option<(i32, i32, (u64, i32))> = None;
        let (mut saw_full, mut saw_initializing) = (false, false);
        for &cand in &c.ddci {
            let Some(d) = self.get_ddci(i32::from(cand)) else {
                ms_log::log!("find_ddci_for_pmt: DDCI {} not enabled, skipping", cand);
                continue;
            };
            if d.channels >= d.max_channels as i32 {
                ms_log::log!(
                    "find_ddci_for_pmt: DDCI {} cannot be used for PMT {}, pid {}, sid, {} (used channels {} max {}), skipping",
                    cand,
                    pmt.id,
                    pmt.pid,
                    pmt.sid,
                    d.channels,
                    d.max_channels
                );
                saw_full = true;
                continue;
            }
            if self.is_ca_initializing(usize::from(cand)) {
                ms_log::log!("find_ddci_for_pmt: DDCI {} is initializing, skipping", cand);
                saw_initializing = true;
                continue;
            }
            let score = match self.balance_policy {
                CamBalancePolicy::Slots => (0u64, d.channels),
                CamBalancePolicy::Bandwidth => (d.effective_tx_bps(self.now_ms), d.channels),
                CamBalancePolicy::Pack => {
                    let same_ad = u64::from(!d.has_adapter_mapping(pmt.adapter));
                    (same_ad, -d.channels)
                }
            };
            if best.is_none_or(|(_, _, best_score)| score < best_score) {
                best = Some((i32::from(cand), d.channels, score));
            }
        }
        match best {
            Some((id, channels, score)) => {
                match self.balance_policy {
                    CamBalancePolicy::Slots => ms_log::log!(
                        "find_ddci_for_pmt: Using DDCI {}, running {} channels",
                        id,
                        channels
                    ),
                    CamBalancePolicy::Bandwidth => ms_log::log!(
                        "find_ddci_for_pmt: Using DDCI {}, running {} channels (policy=bw, tx_bps={})",
                        id,
                        channels,
                        score.0
                    ),
                    CamBalancePolicy::Pack => ms_log::log!(
                        "find_ddci_for_pmt: Using DDCI {}, running {} channels (policy=pack, same_ad={})",
                        id,
                        channels,
                        score.0 == 0
                    ),
                }
                Ok(id)
            }
            None => {
                // The C++ returns on the initializing case before checking full.
                if saw_initializing {
                    ms_log::log!(
                        "find_ddci_for_pmt: DDCI for PMT {} (sid {}) is initializing, retrying",
                        pmt.id,
                        pmt.sid
                    );
                    return Err(TablesResult::Retry);
                }
                if saw_full {
                    ms_log::log!(
                        "find_ddci_for_pmt: all DDCIs full for PMT {} (sid {}), retrying",
                        pmt.id,
                        pmt.sid
                    );
                    return Err(TablesResult::Retry);
                }
                if c.ddci.is_empty() {
                    ms_log::log!(
                        "find_ddci_for_pmt: no suitable DDCI found for PMT {} (sid {}): not mapped to any DDCI device in ddci.conf",
                        pmt.id,
                        pmt.sid
                    );
                } else {
                    ms_log::log!(
                        "find_ddci_for_pmt: no suitable DDCI found for PMT {} (sid {})",
                        pmt.id,
                        pmt.sid
                    );
                }
                Err(TablesResult::NoRetry)
            }
        }
    }

    /// `is_pmt_running`: the DDCI mapping the first stream pid.
    fn is_pmt_running(&self, pmt: &Program) -> i32 {
        let Some(s) = pmt.streams.first() else {
            return -1;
        };
        self.get_pid_mapping_allddci(pmt.adapter, s.pid)
            .map_or(-1, |m| m.ddci)
    }

    fn find_registered_ddci(&self, pmt_id: i32) -> i32 {
        self.devices
            .iter()
            .filter(|(_, d)| d.enabled)
            .find(|(_, d)| d.slots().any(|j| d.pmt[j].id == pmt_id))
            .map_or(-1, |(&i, _)| i as i32)
    }

    /// `ddci_process_pmt`.
    pub fn process_pmt(&mut self, ad: u16, pmt: &Program, update: bool) -> TablesResult {
        if self.get_ddci(i32::from(ad)).is_some() {
            ms_log::log!("Skip processing pmt for ddci adapter {}", ad);
            return TablesResult::Ok;
        }
        if matches!(pmt.pid, 0 | 17 | 18) {
            ms_log::log_and_return!(
                TablesResult::NoRetry,
                "DDCI: ignoring PMT {} with reserved pid {}",
                pmt.id,
                pmt.pid
            );
        }
        let registered = self.find_registered_ddci(pmt.id);
        let mut ddid = registered;
        if ddid == -1 {
            ddid = self.is_pmt_running(pmt);
        }
        ms_log::log!(
            "ddci_process_pmt: adapter {}, pmt {}, pid {}, sid {}, ddid {}, update {}, name: {}",
            ad,
            pmt.id,
            pmt.pid,
            pmt.sid,
            ddid,
            u8::from(update),
            pmt.name
        );
        if registered == -1 {
            let channel = match self.channels.get(&pmt.sid) {
                Some(c) => c.clone(),
                None => match self.create_channel_for_pmt(pmt) {
                    Err(r) => {
                        ms_log::log_and_return!(
                            r,
                            "DDCI not ready or busy at the moment: {}",
                            if r == TablesResult::NoRetry {
                                "no retry"
                            } else {
                                "retry"
                            }
                        );
                    }
                    Ok(c) if c.ddci.is_empty() => {
                        ms_log::log_and_return!(TablesResult::NoRetry, "no suitable DDCI found");
                    }
                    Ok(c) => {
                        self.channels.insert(pmt.sid, c.clone());
                        c
                    }
                },
            };
            if ddid == -1 {
                match self.find_ddci_for_pmt(&channel, pmt) {
                    Ok(id) => ddid = id,
                    Err(TablesResult::Retry) => {
                        // Unlocked candidates may predate a DDCI that became ready since.
                        if !channel.locked {
                            self.channels.remove(&pmt.sid);
                        }
                        return TablesResult::Retry;
                    }
                    Err(r) => return r,
                }
            }
        } else if self.is_ca_initializing(ddid as usize) {
            return TablesResult::Retry;
        }
        if self.get_ddci(ddid).is_none() {
            ms_log::log!(
                "Could not find ddci device for adapter {}, ddci {}",
                ad,
                ddid
            );
            return TablesResult::NoRetry;
        }
        let dev = ddid as usize;
        let transponder_id = self.adapters.get(&ad).map_or(0, |a| a.transponder_id);
        let Some(d) = self.devices.get_mut(&dev) else {
            return TablesResult::NoRetry;
        };
        let mut pos = None;
        let mut already_registered = false;
        for i in d.slots() {
            if d.pmt[i].id == pmt.id {
                pos = Some(i);
                already_registered = true;
            }
        }
        if pos.is_none() {
            pos = d.slots().find(|&i| d.pmt[i].id == -1);
        }
        let d_id = d.id;
        let Some(pos) = pos else {
            ms_log::log_and_return!(
                TablesResult::Retry,
                "No free slot found for pmt {} on DDCI {}",
                pmt.id,
                d_id
            );
        };
        let slot_changed = d.pmt[pos].id != pmt.id;
        d.pmt[pos].id = pmt.id;
        d.pmt[pos].pcr_pid = 0x1FFF;
        d.pmt[pos].last_pmt = 0;
        self.pmt_sids.insert(pmt.id, pmt.sid);
        if slot_changed {
            self.sync_version = self.sync_version.wrapping_add(1);
        }
        d.bump_versions();
        if !already_registered {
            if d.channels == 0 {
                d.tid = transponder_id;
            }
            d.channels += 1;
            d.psi_changed = true;
        }
        if d.cat_owner.is_none() {
            d.cat_owner = Some(ad);
        }
        let owns_cat = d.cat_owner == Some(ad);
        let loopback = d.loopback;
        // C++ `count_new`: mappings this call creates, for the summary log.
        // `has_pid_mapping` only tells that the entry was absent entirely.
        let mut mapped = 0;
        if loopback {
            // Loopback maps PAT (0 -> 0, dropped at push) and NIT (16) only when flowing.
            let nit_flowing = self
                .devices
                .get(&dev)
                .is_some_and(|d| d.mapping.contains_key(&(pmt.adapter, 16)))
                || self.adapters.get(&ad).and_then(|a| a.client_pids.get(&16)) == Some(&true);
            for pid in [0u16, 16] {
                if pid == 16 && !nit_flowing {
                    continue;
                }
                if self
                    .devices
                    .get(&dev)
                    .is_some_and(|d| !d.mapping.contains_key(&(pmt.adapter, pid)))
                {
                    ms_log::log!(
                        "Mapping mandatory PID {} to PMT {} on DDCI {}",
                        pid,
                        pmt.id,
                        d_id
                    );
                    mapped += 1;
                }
                self.add_pid_mapping_table(ad, pid, pmt.id, dev, true);
            }
        }
        // Mandatory pids on the owning adapter; some CAMs need TDT to wake up.
        if owns_cat {
            for pid in [1u16, 20] {
                let newly_mapped = self
                    .devices
                    .get(&dev)
                    .is_some_and(|d| !d.mapping.contains_key(&(pmt.adapter, pid)));
                if newly_mapped {
                    ms_log::log!(
                        "Mapping mandatory PID {} to PMT {} on DDCI {}",
                        pid,
                        pmt.id,
                        d_id
                    );
                    mapped += 1;
                    if pid == 1
                        && let Some(d) = self.devices.get_mut(&dev)
                    {
                        d.cat_processed = false;
                    }
                }
                self.add_pid_mapping_table(ad, pid, pmt.id, dev, true);
            }
        }
        if let Some(d) = self.devices.get(&dev) {
            ms_log::log!(
                "found DDCI {} for pmt {}, running channels {}, max_channels {}",
                ddid,
                pmt.id,
                d.channels,
                d.max_channels
            );
            count_new_mapping(d, ad, pmt.pid, pmt, &mut mapped);
        }
        self.add_pid_mapping_table(ad, pmt.pid, pmt.id, dev, false);
        if let Some(m) = self
            .devices
            .get_mut(&dev)
            .and_then(|d| d.mapping.get_mut(&(ad, pmt.pid)))
        {
            m.rewrite = false; // the PMT pid is regenerated, not forwarded
        }
        for ca in &pmt.caids {
            if let Some(d) = self.devices.get(&dev) {
                ms_log::logm!("DD {} adding ECM pid {}", d.id, ca.pid);
                count_new_mapping(d, ad, ca.pid, pmt, &mut mapped);
            }
            self.add_pid_mapping_table(ad, ca.pid, pmt.id, dev, true);
        }
        for s in &pmt.streams {
            if let Some(d) = self.devices.get(&dev) {
                ms_log::logm!(
                    "DD {} adding stream pid {} {}",
                    d.id,
                    s.pid,
                    if s.pid == pmt.pcr_pid { "PCR" } else { "" }
                );
                count_new_mapping(d, ad, s.pid, pmt, &mut mapped);
            }
            let ddci_pid = self.add_pid_mapping_table(ad, s.pid, pmt.id, dev, false);
            if s.pid == pmt.pcr_pid
                && ddci_pid >= 0
                && let Some(d) = self.devices.get_mut(&dev)
            {
                d.pmt[pos].pcr_pid = ddci_pid;
            }
        }
        if (0x10..=0x1FFE).contains(&pmt.pcr_pid)
            && !pmt.streams.iter().any(|s| s.pid == pmt.pcr_pid)
        {
            // Parsed PMTs carry the PCR as a type-0 stream (pmt.cpp:2216); this
            // fallback covers callers that omit it.
            if let Some(d) = self.devices.get(&dev) {
                ms_log::logm!("DD {} adding stream pid {} PCR", d.id, pmt.pcr_pid);
                count_new_mapping(d, ad, pmt.pcr_pid, pmt, &mut mapped);
            }
            let ddci_pid = self.add_pid_mapping_table(ad, pmt.pcr_pid, pmt.id, dev, false);
            if ddci_pid >= 0
                && let Some(d) = self.devices.get_mut(&dev)
            {
                d.pmt[pos].pcr_pid = ddci_pid;
            }
        }
        // A re-send doubles as the update path; on first adds it heals stale entries.
        let unmapped = self.unmap_removed_pids(dev, ad, pmt);
        if let Some(d) = self.devices.get(&dev) {
            ms_log::log!(
                "DDCI {}: PMT {} {} on slot {} (+{} -{} pids), keeping ddci pids",
                d.id,
                pmt.id,
                if update { "update" } else { "add" },
                pos,
                mapped,
                unmapped
            );
        }
        self.dump_mapping_table();
        TablesResult::Ok
    }

    /// `ddci_del_pmt`.
    pub fn del_pmt(&mut self, ad: u16, pmt: &Program) {
        if self.get_ddci(i32::from(ad)).is_some() {
            ms_log::log!("Skip deleting pmt for ddci adapter {}", ad);
            return;
        }
        let Some((ddci, ddci_pid)) = self
            .get_pid_mapping_allddci(ad, pmt.pid)
            .map(|m| (m.ddci, m.ddci_pid))
        else {
            self.dump_mapping_table();
            ms_log::log!(
                "ddci_del_pmt: pid mapping for adapter {}, pmt {} and pid {} not found",
                ad,
                pmt.id,
                pmt.pid
            );
            // No mapping: still free a slot and clean up any mappings this PMT holds.
            let mut freed_devs = Vec::new();
            for (&dev, d) in self.devices.iter_mut().filter(|(_, d)| d.enabled) {
                for j in d.slots() {
                    if d.pmt[j].id == pmt.id {
                        d.pmt[j].id = -1;
                        freed_devs.push(dev);
                        if d.channels > 0 {
                            d.channels -= 1;
                        }
                        if d.channels == 0 {
                            d.reset_tx_bps();
                        }
                        d.bump_versions();
                        d.psi_changed = true;
                    }
                }
            }
            if !freed_devs.is_empty() {
                self.bump_sync_version();
                for dev in freed_devs {
                    self.del_pmt_mapping_table(dev, ad, pmt.id);
                }
            }
            self.prune_channel(pmt.id, pmt.sid);
            return;
        };
        if self.get_ddci(ddci).is_none() {
            ms_log::log!("ddci_del_pmt: ddci {} already disabled", ddci);
            self.prune_channel(pmt.id, pmt.sid);
            return;
        }
        let dev = ddci as usize;
        let Some(d) = self.devices.get_mut(&dev) else {
            self.prune_channel(pmt.id, pmt.sid);
            return;
        };
        d.bump_versions();
        let mut was_registered = false;
        for i in d.slots() {
            if d.pmt[i].id == pmt.id {
                d.pmt[i].id = -1;
                was_registered = true;
            }
        }
        if was_registered {
            if d.channels > 0 {
                d.channels -= 1;
            }
            if d.channels == 0 {
                d.reset_tx_bps();
            }
            d.psi_changed = true;
            self.sync_version = self.sync_version.wrapping_add(1);
        }
        ms_log::log!(
            "ddci_del_pmt: deleting pmt id {}, sid {} ({:X}), pid {}, ddci {}, name {}, held a slot {}, running channels {}",
            pmt.id,
            pmt.sid,
            pmt.sid,
            ddci_pid,
            ddci,
            pmt.name,
            u8::from(was_registered),
            d.channels
        );
        self.del_pmt_mapping_table(dev, ad, pmt.id);
        self.prune_channel(pmt.id, pmt.sid);
        self.dump_mapping_table();
    }

    /// Drops an unlocked `channels` entry once no live PMT holds its SID.
    fn prune_channel(&mut self, pmt_id: i32, fallback_sid: u16) {
        let sid = self.pmt_sids.remove(&pmt_id).unwrap_or(fallback_sid);
        if !self.pmt_sids.values().any(|&s| s == sid)
            && self.channels.get(&sid).is_some_and(|c| !c.locked)
        {
            self.channels.remove(&sid);
        }
    }

    // ---- generated tables ----

    /// `ddci_create_pat`: pointer field, then the section with CRC.
    pub fn create_pat(&self, dev: usize, programs: &ProgramTable) -> Vec<u8> {
        let Some(d) = self.devices.get(&dev) else {
            return Vec::new();
        };
        let mut b = vec![0, 0, 0xB0, 0];
        b.extend_from_slice(&d.tid.to_be_bytes());
        b.push(0xC1 | ((d.ver as u8) << 1));
        b.extend_from_slice(&[0, 0, 0, 0, 0x00, 0x10]);
        for i in d.slots() {
            let Some(pmt) = programs.get(d.pmt[i].id) else {
                continue;
            };
            let Some(m) = d.mapping.get(&(pmt.adapter, pmt.pid)) else {
                ms_log::log!(
                    "adapter {} pid {} not found in the mapping table",
                    pmt.adapter,
                    pmt.pid
                );
                continue;
            };
            let Ok(dpid) = u16::try_from(m.ddci_pid) else {
                continue;
            };
            if dpid > 0x1FFF {
                continue;
            }
            b.extend_from_slice(&pmt.sid.to_be_bytes());
            b.extend_from_slice(&(0xE000 | dpid).to_be_bytes());
        }
        let len1 = b.len();
        b[2] |= (len1 >> 8) as u8;
        b[3] |= len1 as u8;
        let crc = crc32_mpeg2(&b[1..len1]);
        ms_log::logm!(
            "ddci_create_pat: transponder {} version {}, len {}",
            d.tid,
            d.ver,
            len1
        );
        let desc = format!("PAT Created CRC {crc:08X}: ");
        ms_log::hexdump!(&desc, &b[1..len1]);
        b.extend_from_slice(&crc.to_be_bytes());
        b
    }

    /// `ddci_create_sdt`; bumps the SDT version when services gain real SDT data.
    pub fn create_sdt(&mut self, dev: usize, programs: &ProgramTable) -> Vec<u8> {
        let Some(d) = self.devices.get_mut(&dev) else {
            return Vec::new();
        };
        let mut b = vec![0x00, 0x42, 0xF0, 0x00];
        let (mut tsid, mut onid, mut data_mask) = (1u16, 0u16, 0u32);
        let mut have_ids = false;
        for i in d.slots() {
            if let Some(sdt) = programs.get(d.pmt[i].id).and_then(|p| p.sdt) {
                data_mask |= 1 << i;
                if !have_ids {
                    tsid = sdt.tsid;
                    onid = sdt.onid;
                    have_ids = true;
                }
            }
        }
        if data_mask != d.sdt_data_mask {
            d.sdt_data_mask = data_mask;
            d.sdt_ver = (d.sdt_ver + 1) & 0xF;
        }
        b.extend_from_slice(&tsid.to_be_bytes());
        b.push(0xC1 | ((d.sdt_ver as u8) << 1));
        b.extend_from_slice(&[0, 0]);
        b.extend_from_slice(&onid.to_be_bytes());
        b.push(0x00);
        for i in d.slots() {
            let Some(pmt) = programs.get(d.pmt[i].id) else {
                continue;
            };
            ms_log::logm!("Adding PMT {} to SDT, sid {}", d.pmt[i].id, pmt.sid);
            if !d.mapping.contains_key(&(pmt.adapter, pmt.pid)) {
                ms_log::log!(
                    "adapter {} pid {} not found in the mapping table",
                    pmt.adapter,
                    pmt.pid
                );
                continue;
            }
            b.extend_from_slice(&pmt.sid.to_be_bytes());
            let sdt = pmt.sdt;
            b.push(sdt.map_or(0, |s| (s.eit_schedule << 1) | s.eit_pf));
            let r =
                (sdt.map_or(4, |s| s.running_status) << 5) | (sdt.map_or(1, |s| s.ca_mode) << 4);
            b.push(r);
            let dlen = b.len();
            b.push(0);
            if let Some(s) = sdt {
                b.push(0x48);
                let sdlen = b.len();
                b.push(0);
                b.push(s.service_type);
                dvb_put_string(&mut b, &pmt.provider);
                dvb_put_string(&mut b, &pmt.name);
                b[sdlen] = (b.len() - sdlen - 1) as u8;
            }
            b[dlen] = (b.len() - dlen - 1) as u8;
        }
        // section_length is 12 bits: descriptors can push it past 255
        let section_length = b.len() - 4 + 4;
        b[2] |= ((section_length >> 8) & 0x0F) as u8;
        b[3] = section_length as u8;
        let crc = crc32_mpeg2(&b[1..]);
        b.extend_from_slice(&crc.to_be_bytes());
        b
    }

    /// `ddci_create_eit`: a present event starting one hour ago in UTC BCD (DEV-293).
    pub fn create_eit(&self, sid: u16, version: i32) -> Vec<u8> {
        let now = self.now_unix.unwrap_or_else(wall_unix_secs);
        let start = utc_time_bcd(now.saturating_sub(3600));
        let mut p = vec![0x00, 0x4E, 0xF0, 0x00];
        p.extend_from_slice(&sid.to_be_bytes());
        p.push(0xC1 | (((version & 0x0F) as u8) << 1));
        p.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0x4E, 0x00, 0x01]);
        p.extend_from_slice(&start);
        p.extend_from_slice(&[0x24, 0x00, 0x00]);
        p.push((4 << 5) ^ (1 << 4));
        p.push(0x00);
        let desc = p.len();
        p.extend_from_slice(&[0x55, 0x04, b'9', b'0', b'2', 0]);
        p[3] = (p.len() - 4 + 4) as u8;
        p[desc - 1] = (p.len() - desc) as u8;
        let crc = crc32_mpeg2(&p[1..]);
        p.extend_from_slice(&crc.to_be_bytes());
        p
    }

    fn is_dropped_ecm(d: &DdciDevice, ad: u16, desc: &ms_ca::program::RawDescriptor) -> bool {
        if !desc.is_ca() || desc.data.len() < 4 {
            return false;
        }
        let raw = (u16::from(desc.data[2] & 0x1F) << 8) | u16::from(desc.data[3]);
        Self::safe_get_pid_mapping(d, ad, raw) == 0
    }

    fn safe_get_pid_mapping(d: &DdciDevice, ad: u16, pid: u16) -> u16 {
        d.mapping
            .get(&(ad, pid))
            .and_then(|m| u16::try_from(m.ddci_pid).ok())
            .filter(|&p| p <= 0x1FFF)
            .unwrap_or(pid & 0x1FFF)
    }

    /// `ddci_create_pmt` into at most `pmt_size` bytes; bumps `dp.ver` when content changed.
    pub fn create_pmt(
        &self,
        dev: usize,
        pmt: &Program,
        pmt_size: usize,
        dp: &mut DdciPmt,
    ) -> Vec<u8> {
        let Some(d) = self.devices.get(&dev) else {
            return Vec::new();
        };
        let mut b = vec![0, 0x02, 0xB0, 0];
        let start_pmt = b.len();
        b.extend_from_slice(&pmt.sid.to_be_bytes());
        b.push(0xC1 | (((dp.ver as u8) & 0x1F) << 1));
        b.extend_from_slice(&[0, 0]);
        let pcr = u16::try_from(dp.pcr_pid)
            .ok()
            .filter(|&p| p <= 0x1FFF)
            .unwrap_or(0x1FFF);
        b.push(0xE0 | ((pcr >> 8) as u8 & 0x1F));
        b.push(pcr as u8);
        let start_pi_len = b.len();
        b.extend_from_slice(&[0, 0]);
        ms_log::logm!(
            "ddci_create_pmt: PMT {} AD {}, pid: {:04X} ({}), ver {}, sid {:04X} ({}) {} {}",
            pmt.id,
            pmt.adapter,
            pmt.pid,
            pmt.pid,
            dp.ver,
            pmt.sid,
            pmt.sid,
            if pmt.name.is_empty() { "" } else { "channel:" },
            pmt.name
        );
        let mut pi_len = 0usize;
        for ca in &pmt.caids {
            let ecm_pid = Self::safe_get_pid_mapping(d, pmt.adapter, ca.pid);
            // Dropped ECM (generated-PSI pid): the CAM receives no stream for pid 0.
            if ecm_pid == 0 {
                continue;
            }
            let private = ca.private_data.len();
            if b.len() + 10 + private > pmt_size {
                ms_log::log!(
                    "ddci_create_pmt: truncating PMT {} program CA list, buffer full",
                    pmt.id
                );
                break;
            }
            b.push(0x09);
            b.push((4 + private) as u8);
            b.extend_from_slice(&ca.caid.to_be_bytes());
            b.extend_from_slice(&ecm_pid.to_be_bytes());
            b.extend_from_slice(&ca.private_data);
            pi_len += 6 + private;
            ms_log::logm!(
                "ddci_create_pmt: pmt {} added caid {:04X}, pid {:04X}",
                pmt.id,
                ca.caid,
                ca.pid
            );
        }
        b[start_pi_len..start_pi_len + 2].copy_from_slice(&(pi_len as u16).to_be_bytes());
        let multiple = self.ca_multiple_pmt(d.id) > 0;
        for s in &pmt.streams {
            if multiple {
                // Do not map pids the client did not request.
                let pids = self.adapters.get(&pmt.adapter).map(|a| &a.client_pids);
                let owned = pids.and_then(|p| p.get(&s.pid).or_else(|| p.get(&8192)));
                if owned != Some(&true) {
                    ms_log::logm!(
                        "ddci_create_pmt: adapter {} pid {} not requested by the client",
                        pmt.adapter,
                        s.pid
                    );
                    continue;
                }
            }
            let ddci_stream = Self::safe_get_pid_mapping(d, pmt.adapter, s.pid);
            // Dropped at push (generated-PSI pid): never advertise pid 0 as a stream.
            if ddci_stream == 0 {
                continue;
            }
            let es_info_len: usize = s
                .descriptors
                .iter()
                .filter(|desc| !Self::is_dropped_ecm(d, pmt.adapter, desc))
                .map(|desc| desc.data.len() + 2)
                .sum();
            if b.len() + 9 + es_info_len > pmt_size {
                ms_log::log!(
                    "ddci_create_pmt: truncating PMT {} stream list, buffer full",
                    pmt.id
                );
                break;
            }
            b.push(s.stream_type);
            b.extend_from_slice(&ddci_stream.to_be_bytes());
            b.extend_from_slice(&(es_info_len as u16).to_be_bytes());
            for desc in &s.descriptors {
                if Self::is_dropped_ecm(d, pmt.adapter, desc) {
                    continue;
                }
                b.push(desc.tag);
                b.push(desc.data.len() as u8);
                if desc.is_ca() && desc.data.len() >= 4 {
                    let raw = (u16::from(desc.data[2] & 0x1F) << 8) | u16::from(desc.data[3]);
                    let mapped = Self::safe_get_pid_mapping(d, pmt.adapter, raw);
                    b.extend_from_slice(&desc.data[..2]);
                    b.push((desc.data[2] & 0xE0) | ((mapped >> 8) as u8 & 0x1F));
                    b.push(mapped as u8);
                    b.extend_from_slice(&desc.data[4..]);
                } else {
                    b.extend_from_slice(&desc.data);
                }
            }
            ms_log::logm!(
                "ddci_create_pmt: pmt {} added pid {:04X}, type {:02X}, es_len {}",
                pmt.id,
                s.pid,
                s.stream_type,
                es_info_len
            );
        }
        let section_len = ((4 + b.len() - start_pmt) as u16) & 0x0FFF;
        let section_word = 0xB000 | section_len;
        b[start_pmt - 2..start_pmt].copy_from_slice(&section_word.to_be_bytes());
        let mut crc = crc32_mpeg2(&b[1..]);
        // The user may have added or removed pids: a content change bumps the version.
        if dp.crc != crc {
            ms_log::logm!(
                "ddci_create_pmt: PMT {} content changed, bumping ver {} -> {}",
                pmt.id,
                dp.ver,
                (dp.ver + 1) & 0xF
            );
            dp.ver = (dp.ver + 1) & 0xF;
            b[start_pmt + 2] = 0xC1 | (((dp.ver as u8) & 0x1F) << 1);
            crc = crc32_mpeg2(&b[1..]);
        }
        dp.crc = crc;
        b.extend_from_slice(&crc.to_be_bytes());
        b
    }

    /// `ddci_create_pmt(d, pmt, buf, size, &d->pmt[slot])`.
    pub fn create_pmt_for_slot(
        &mut self,
        dev: usize,
        slot: usize,
        pmt: &Program,
        pmt_size: usize,
    ) -> Vec<u8> {
        let Some(mut dp) = self
            .devices
            .get(&dev)
            .and_then(|d| d.pmt.get(slot).copied())
        else {
            return Vec::new();
        };
        let psi = self.create_pmt(dev, pmt, pmt_size, &mut dp);
        if let Some(d) = self.devices.get_mut(&dev)
            && let Some(entry) = d.pmt.get_mut(slot)
        {
            *entry = dp;
        }
        psi
    }

    /// `ddci_update_pmt_name`: name the CI-side PMT once the source is named.
    fn update_pmt_name(&self, dev: usize, pmt: &Program, programs: &mut ProgramTable) {
        if pmt.name.is_empty() {
            return;
        }
        let Some(ci) = self.devices.get(&dev).map(|d| d.id as u16) else {
            return;
        };
        let Some(dpmt) = programs.first_for_sid(ci, pmt.sid) else {
            return;
        };
        if dpmt.id == pmt.id || dpmt.name == pmt.name {
            return;
        }
        let id = dpmt.id;
        ms_log::log!(
            "DD {}: naming PMT {} (sid {}) {}",
            ci,
            dpmt.id,
            dpmt.sid,
            pmt.name
        );
        if let Some(dpmt) = programs.get_mut(id) {
            dpmt.name = pmt.name.clone();
            dpmt.provider = pmt.provider.clone();
        }
    }

    /// `ddci_add_psi`: PAT/SDT on change or every 500 ms, each channel's PMT+EIT every 100 ms.
    pub fn add_psi(
        &mut self,
        dev: usize,
        dst: &mut [u8],
        ad: u16,
        programs: &mut ProgramTable,
    ) -> isize {
        let ctime = self.now_ms;
        let len = dst.len();
        let mut pos: isize = 0;
        let Some(d) = self.devices.get(&dev) else {
            return 0;
        };
        let now = d.psi_changed;
        let last_pat = d.last_pat;
        let last_sdt = d.last_sdt;
        let (mut pat_sent, mut sdt_sent) = (false, false);
        // Unsigned like C++ (int64 - uint64): a timer set ahead of ctime reads as due.
        if now || ctime.wrapping_sub(last_pat) > 500 {
            let psi = self.create_pat(dev, programs);
            if let Some(d) = self.devices.get_mut(&dev) {
                let n = buffer_to_ts(&mut dst[pos as usize..], &psi, &mut d.pat_cc, 0);
                if n > 0 {
                    pos += n;
                    d.last_pat = ctime;
                    pat_sent = true;
                }
            }
        }
        if now || ctime.wrapping_sub(last_sdt) > 500 {
            let psi = self.create_sdt(dev, programs);
            if let Some(d) = self.devices.get_mut(&dev) {
                let n = buffer_to_ts(&mut dst[pos as usize..], &psi, &mut d.sdt_cc, 17);
                if n > 0 {
                    pos += n;
                    d.last_sdt = ctime;
                    sdt_sent = true;
                }
            }
        }
        if now
            && pat_sent
            && sdt_sent
            && let Some(d) = self.devices.get_mut(&dev)
        {
            d.psi_changed = false;
        }
        let Some(d) = self.devices.get(&dev) else {
            return pos;
        };
        let slots = d.slots();
        for i in slots {
            let Some(slot) = self.devices.get(&dev).map(|d| d.pmt[i]) else {
                break;
            };
            if ctime.wrapping_sub(slot.last_pmt) <= 100 {
                continue;
            }
            // Foreign channels wait for their own adapter's tick.
            let Some(pmt) = programs.get(slot.id).filter(|p| p.adapter == ad).cloned() else {
                continue;
            };
            self.update_pmt_name(dev, &pmt, programs);
            let mut dp = slot;
            let psi = self.create_pmt(dev, &pmt, 1500, &mut dp);
            let mapped = self
                .devices
                .get(&dev)
                .and_then(|d| d.mapping.get(&(pmt.adapter, pmt.pid)))
                .map(|m| m.ddci_pid);
            // C++ adds buffer_to_ts's -1 to pos; Rust counts a failed packing as 0 (DEV-100).
            if let Some(ddci_pid) = mapped
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p <= 0x1FFF)
            {
                let at = pos.clamp(0, len as isize) as usize;
                pos += buffer_to_ts(&mut dst[at..], &psi, &mut dp.cc, ddci_pid).max(0);
            } else {
                ms_log::log!(
                    "ddci_add_psi: could not find PMT {} adapter {} and pid {} to mapping table",
                    slot.id,
                    pmt.adapter,
                    pmt.pid
                );
            }
            let eit = self.create_eit(pmt.sid, dp.ver);
            if let Some(d) = self.devices.get_mut(&dev) {
                let at = pos.clamp(0, len as isize) as usize;
                pos += buffer_to_ts(&mut dst[at..], &eit, &mut d.eit_cc, 18).max(0);
                dp.last_pmt = ctime;
                d.pmt[i] = dp;
            }
        }
        pos
    }

    /// `push_ts_to_adapter`: fills null/free slots of the adapter buffer from the CAM FIFO.
    pub fn push_ts_to_adapter(&mut self, dev: usize, ad: &mut TsBuffer, mapping: &[u16; 8192]) {
        let max_len = ad.buf.len();
        self.push_ts_to_adapter_with(dev, ad, mapping, max_len);
    }

    fn push_ts_to_adapter_cached(&mut self, dev: usize, ad: &mut TsBuffer, max_len: usize) {
        let Some(d) = self.devices.get_mut(&dev) else {
            return;
        };
        let ad_idx = usize::from(ad.id);
        if ad_idx >= d.read_index.len() {
            return;
        }
        let Some(cache) = d.map_cache.get(&ad.id) else {
            return;
        };
        push_from_fifo_to_adapter(
            dev,
            d.id,
            &d.fifo,
            &mut d.read_index[ad_idx],
            ad,
            &cache.dd_ad,
            max_len,
        );
    }

    fn push_ts_to_adapter_with(
        &mut self,
        dev: usize,
        ad: &mut TsBuffer,
        mapping: &[u16; 8192],
        max_len: usize,
    ) {
        let Some(d) = self.devices.get_mut(&dev) else {
            return;
        };
        let ad_idx = usize::from(ad.id);
        if ad_idx >= d.read_index.len() {
            return;
        }
        push_from_fifo_to_adapter(
            dev,
            d.id,
            &d.fifo,
            &mut d.read_index[ad_idx],
            ad,
            mapping,
            max_len,
        );
    }

    /// Prepares one contiguous TS+PSI payload for the decoupled CI writer (no per-batch null tail).
    pub fn prepare_ts_write(
        &mut self,
        ad: &mut TsBuffer,
        dev: usize,
        programs: &mut ProgramTable,
    ) -> Option<PreparedDdciWrite> {
        let dev_id = self.prepare_device_maps(dev, ad.id, programs)?;
        let runs = self.collect_ts_runs(ad, dev, dev_id);
        if runs.is_empty() {
            return Some(PreparedDdciWrite {
                dev_id,
                data: Vec::new(),
                runs,
            });
        }
        let psi = self.build_psi_tail(dev, ad.id, programs);
        let loopback = self.devices.get(&dev).is_some_and(|d| d.loopback);
        let run_bytes: usize = runs.iter().map(|&(_, l)| l).sum();
        let mut data = Vec::with_capacity(run_bytes + psi.len());
        if loopback && !psi.is_empty() {
            // Loopback queues fresh PSI first, then TS (ddci_push_queue, #1527).
            data.extend_from_slice(&psi);
        }
        for &(s, l) in &runs {
            data.extend_from_slice(&ad.buf[s..s + l]);
        }
        if !loopback && !psi.is_empty() {
            data.extend_from_slice(&psi);
        }
        let now_ms = self.now_ms;
        if let Some(d) = self.devices.get_mut(&dev) {
            d.record_tx_bytes(data.len(), now_ms);
        }
        Some(PreparedDdciWrite { dev_id, data, runs })
    }

    /// Completes a write batch: nulls sent packets and pops CAM FIFO output into `ad`.
    pub fn finish_ts_write(&mut self, dev: usize, ad: &mut TsBuffer, prepared: PreparedDdciWrite) {
        let max_len = ad.buf.len();
        self.finish_ts_write_capped(dev, ad, prepared, max_len);
    }

    /// Like [`Self::finish_ts_write`], growing `ad.buf` on demand up to `max_len` without pre-zeroing.
    pub fn finish_ts_write_capped(
        &mut self,
        dev: usize,
        ad: &mut TsBuffer,
        prepared: PreparedDdciWrite,
        max_len: usize,
    ) {
        for &(s, l) in &prepared.runs {
            for j in (s..s + l).step_by(DVB_FRAME) {
                if j + DVB_FRAME <= ad.buf.len() {
                    set_pid_ts(&mut ad.buf[j..], 0x1FFF);
                }
            }
        }
        self.push_ts_to_adapter_cached(dev, ad, max_len);
    }

    fn prepare_device_maps(
        &mut self,
        dev: usize,
        aid: u16,
        programs: &ProgramTable,
    ) -> Option<i32> {
        let trace_on = self.table_trace.is_some();
        let d = self.devices.get_mut(&dev)?;
        if !d.enabled || !self.adapters.contains_key(&(d.id as u16)) {
            return None;
        }
        let dev_id = d.id;
        let cache = d.map_cache.entry(aid).or_insert_with(AdapterMapCache::new);

        // Compare live rewrite pairs against cached ones without heap allocation.
        let mut pairs_match = true;
        let mut pair_idx = 0usize;
        for m in d.mapping.values().filter(|m| m.ad == aid && m.rewrite) {
            let Ok(dpid) = u16::try_from(m.ddci_pid) else {
                continue;
            };
            if dpid > 0x1FFF {
                continue;
            }
            let pid = m.pid & 0x1FFF;
            if cache.last_pairs.get(pair_idx) != Some(&(pid, dpid)) {
                pairs_match = false;
                break;
            }
            pair_idx += 1;
        }
        if pair_idx != cache.last_pairs.len() {
            pairs_match = false;
        }
        if !pairs_match {
            for &(old_pid, old_dpid) in &cache.last_pairs {
                cache.ad_dd[usize::from(old_pid)] = 0;
                if old_dpid != 0 {
                    cache.dd_ad[usize::from(old_dpid)] = 0;
                }
            }
            cache.last_pairs.clear();
            for m in d.mapping.values().filter(|m| m.ad == aid && m.rewrite) {
                let Ok(dpid) = u16::try_from(m.ddci_pid) else {
                    continue;
                };
                if dpid > 0x1FFF {
                    continue;
                }
                let pid = m.pid & 0x1FFF;
                cache.ad_dd[usize::from(pid)] = dpid;
                if dpid != 0 {
                    cache.dd_ad[usize::from(dpid)] = pid;
                }
                cache.last_pairs.push((pid, dpid));
            }
        }
        let ec = cache.last_pairs.len();
        if ms_log::debug_enabled(DEFAULT_LOG) {
            for &(pid, dpid) in &cache.last_pairs {
                ms_log::debugm_hot!(
                    "Using pid {} in adapter {} as pid {} in DDCI {}",
                    pid,
                    aid,
                    dpid,
                    dev_id
                );
            }
        }

        // Refresh ECM bitset only when the adapter's ECM PID list changed.
        let mut ecms_match = true;
        let mut ecm_idx = 0usize;
        'ecm_chk: for program in programs.iter().filter(|p| p.adapter == aid) {
            for ca in &program.caids {
                let pid = ca.pid & 0x1FFF;
                if cache.last_ecms.get(ecm_idx) != Some(&pid) {
                    ecms_match = false;
                    break 'ecm_chk;
                }
                ecm_idx += 1;
            }
        }
        if ecm_idx != cache.last_ecms.len() {
            ecms_match = false;
        }
        if !ecms_match {
            for &old_pid in &cache.last_ecms {
                let p = usize::from(old_pid);
                cache.ecm_pids[p >> 6] &= !(1u64 << (p & 63));
            }
            cache.last_ecms.clear();
            for program in programs.iter().filter(|p| p.adapter == aid) {
                for ca in &program.caids {
                    let pid = ca.pid & 0x1FFF;
                    let p = usize::from(pid);
                    cache.ecm_pids[p >> 6] |= 1u64 << (p & 63);
                    cache.last_ecms.push(pid);
                }
            }
        }

        if trace_on {
            let mut emms_match = true;
            let mut emm_idx = 0usize;
            for &(_, raw_pid) in d.emm_pids.iter().filter(|(a, _)| *a == aid) {
                let pid = raw_pid & 0x1FFF;
                if cache.last_emms.get(emm_idx) != Some(&pid) {
                    emms_match = false;
                    break;
                }
                emm_idx += 1;
            }
            if emm_idx != cache.last_emms.len() {
                emms_match = false;
            }
            if cache.classes.is_none() || !ecms_match || !emms_match {
                let classes = cache.classes.get_or_insert_with(|| {
                    vec![0u8; 8192]
                        .into_boxed_slice()
                        .try_into()
                        .expect("8192 pid classes")
                });
                classes.fill(0);
                for &pid in &cache.last_ecms {
                    classes[usize::from(pid)] = CLASS_ECM;
                }
                cache.last_emms.clear();
                for &(_, raw_pid) in d.emm_pids.iter().filter(|(a, _)| *a == aid) {
                    let pid = raw_pid & 0x1FFF;
                    classes[usize::from(pid)] = CLASS_EMM;
                    cache.last_emms.push(pid);
                }
            }
            if let (Some(trace), Some(classes)) =
                (self.table_trace.as_mut(), cache.classes.as_deref())
            {
                trace.retain_ecm(dev_id, aid, classes);
            }
        } else {
            cache.classes = None;
            cache.last_emms.clear();
        }

        let ad_idx = usize::from(aid);
        if ec == 0 {
            if let Some(ri) = d.read_index.get_mut(ad_idx) {
                *ri = 0;
            }
            if let Some(init) = d.read_index_init.get_mut(ad_idx) {
                *init = false;
            }
            return None;
        }
        // Start at the write index once per mapping epoch so startup write 0..N is kept.
        if let (Some(ri), Some(init)) = (
            d.read_index.get_mut(ad_idx),
            d.read_index_init.get_mut(ad_idx),
        ) && !*init
        {
            if *ri == 0 {
                *ri = d.fifo.write_index;
            }
            *init = true;
        }
        Some(dev_id)
    }

    fn collect_ts_runs(
        &mut self,
        ad: &mut TsBuffer,
        dev: usize,
        dev_id: i32,
    ) -> Vec<(usize, usize)> {
        let mut ecm_pkts = 0u64;
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let Some(d) = self.devices.get(&dev) else {
            return runs;
        };
        let Some(cache) = d.map_cache.get(&ad.id) else {
            return runs;
        };
        let ad_dd = &*cache.ad_dd;
        let ecm_pids = &cache.ecm_pids;
        let classes = cache.classes.as_deref();
        let trace = &mut self.table_trace;
        let mut i = 0;
        let limit = ad.rlen.min(ad.buf.len());
        while i + DVB_FRAME <= limit {
            let b = &mut ad.buf[i..i + DVB_FRAME];
            if b[0] == 0x47 {
                let pid = pid_from_ts(b) & 0x1FFF;
                let dpid = ad_dd[usize::from(pid)];
                if dpid != 0 {
                    if (ecm_pids[usize::from(pid) >> 6] >> (pid & 63)) & 1 != 0 {
                        ecm_pkts += 1;
                    }
                    let class = classes.map_or(0, |c| c[usize::from(pid)]);
                    if let Some(trace) = trace.as_mut().filter(|_| class != 0) {
                        // Counted before the write: a short write still counts.
                        trace.packet(dev_id, ad.id, pid, class, b, wall_now_ms);
                    }
                    ms_log::dump_packets!("ddci_process_ts -> DD", &b[..DVB_FRAME], i as i64);
                    set_pid_ts(b, dpid);
                    match runs.last_mut() {
                        Some((s, l)) if *s + *l == i => *l += DVB_FRAME,
                        _ => runs.push((i, DVB_FRAME)),
                    }
                    ms_log::debugm_hot!(
                        "pos {} of {}, mapping pid {} to {}, buf pos {}",
                        runs.len() - 1,
                        ad.rlen / DVB_FRAME,
                        pid,
                        dpid,
                        i / DVB_FRAME
                    );
                }
            }
            i += DVB_FRAME;
        }
        if ecm_pkts > 0
            && let Some(d) = self.devices.get_mut(&dev)
        {
            *d.adapter_ecm_pkts.entry(ad.id).or_insert(0) += ecm_pkts;
        }
        runs
    }

    fn psi_due(&self, dev: usize, aid: u16, programs: &ProgramTable) -> bool {
        let Some(d) = self.devices.get(&dev) else {
            return false;
        };
        let ctime = self.now_ms;
        if d.psi_changed
            || ctime.wrapping_sub(d.last_pat) > 500
            || ctime.wrapping_sub(d.last_sdt) > 500
        {
            return true;
        }
        d.slots().into_iter().any(|i| {
            let slot = d.pmt[i];
            ctime.wrapping_sub(slot.last_pmt) > 100
                && programs.get(slot.id).is_some_and(|p| p.adapter == aid)
        })
    }

    fn build_psi_tail(&mut self, dev: usize, aid: u16, programs: &mut ProgramTable) -> Vec<u8> {
        if !self.psi_due(dev, aid, programs) {
            return Vec::new();
        }
        let mut scratch = std::mem::take(&mut self.psi_scratch);
        let want = MAX_CHANNELS_ON_CI * 1500 - 1;
        if scratch.len() < want {
            scratch.resize(want, 0);
        }
        let psi_len = self.add_psi(dev, &mut scratch, aid, programs);
        let len = usize::try_from(psi_len).unwrap_or(0).min(scratch.len());
        ms_log::hexdump!("PSI -> ", &scratch[..len]);
        let out = if len > 0 {
            scratch[..len].to_vec()
        } else {
            Vec::new()
        };
        self.psi_scratch = scratch;
        out
    }

    /// `ddci_process_ts`: sends the adapter's mapped packets plus PSI to the CI, then pulls CAM output back.
    pub fn process_ts(
        &mut self,
        ad: &mut TsBuffer,
        dev: usize,
        programs: &mut ProgramTable,
        ci: &mut dyn CiWriter,
    ) {
        let Some(dev_id) = self.prepare_device_maps(dev, ad.id, programs) else {
            return;
        };
        let runs = self.collect_ts_runs(ad, dev, dev_id);
        if !runs.is_empty() {
            let psi = self.build_psi_tail(dev, ad.id, programs);
            // Every write ends with a null packet: the FPGA reads in 128 byte units (#1437).
            let mut null_tail = [0xFFu8; DVB_FRAME];
            null_tail[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
            let mut iov: Vec<&[u8]> = runs.iter().map(|&(s, l)| &ad.buf[s..s + l]).collect();
            if !psi.is_empty() {
                iov.push(&psi);
            }
            iov.push(&null_tail);
            let bytes: usize = iov.iter().map(|s| s.len()).sum();
            let now_ms = self.now_ms;
            if let Some(d) = self.devices.get_mut(&dev) {
                d.record_tx_bytes(bytes, now_ms);
            }
            ms_log::debugm_hot!(
                "writing {} bytes to DDCI device {}, fd {}, sock {}",
                bytes,
                dev_id,
                ci.fd(),
                ci.socket()
            );
            let rb = ci.writev(&iov);
            if rb != bytes as isize {
                ms_log::log!(
                    "ddci_process_ts: write incomplete to DDCI {},fd {}, wrote {} out of {} (iop {}{}), errno {}: {}",
                    dev_id,
                    ci.fd(),
                    rb,
                    bytes,
                    iov.len(),
                    if iov.len() > 1024 { " > IOV_MAX" } else { "" },
                    ci.last_errno(),
                    ci.last_error()
                );
            }
        }
        // The written packets become null packets in the adapter buffer.
        for &(s, l) in &runs {
            for j in (s..s + l).step_by(DVB_FRAME) {
                set_pid_ts(&mut ad.buf[j..], 0x1FFF);
            }
        }
        let max_len = ad.buf.len();
        self.push_ts_to_adapter_cached(dev, ad, max_len);
    }

    /// `ddci_read_sec_data`: CAM output into the device FIFO.
    pub fn push_from_cam(&mut self, dev: usize, ts: &[u8]) {
        if let Some(d) = self.devices.get_mut(&dev) {
            let left = d.fifo.push(ts);
            ms_log::debugm_hot!(
                "pushed {} bytes to the adapter buffer from {} [write_index {}]",
                left,
                ts.len(),
                d.fifo.write_index
            );
            let buffered = &d.fifo.raw_data()[..188.min(d.fifo.raw_data().len())];
            ms_log::dump_packets!("DDCI ->FIFO ", buffered, 0);
            ms_log::dump_packets!("SOURCE ", &ts[..188.min(ts.len())], 0);
        }
    }

    /// `ddci_process_cat`: maps the CAT EMM pids once per device.
    pub fn process_cat(&mut self, ad: u16, section: &[u8], dev: usize) {
        if section.first() != Some(&1) {
            return;
        }
        let Some(d) = self.devices.get(&dev) else {
            return;
        };
        if !d.enabled {
            ms_log::log!("DDCI {} no longer enabled, not processing CAT", d.id);
            return;
        }
        if d.cat_processed || d.disable_cat || section.len() < 8 {
            return;
        }
        if d.cat_owner.is_some_and(|owner| owner != ad) {
            return;
        }
        let cat_len = (usize::from(section[1] & 0x0F) << 8) | usize::from(section[2]);
        let cat_ver = (section[5] & 0x3E) >> 1;
        ms_log::log!("CAT DDCI {} ver {}, len {}", d.id, cat_ver, cat_len);
        if cat_len > 1500 {
            return;
        }
        let Ok(cat) = ms_psi::Cat::parse(section, ms_psi::CrcCheck::Verify) else {
            ms_log::log!("DDCI {}: invalid CAT section, ignoring", d.id);
            return;
        };
        let mut emm = Vec::new();
        for (k, desc) in cat.ca_descriptors().enumerate() {
            let (Some(caid), Some(pid)) = (desc.ca_system_id(), desc.ca_pid()) else {
                continue;
            };
            if pid < 32 || pid == 0x1FFF {
                continue;
            }
            ms_log::log!("CAT pos {} caid {:04X}, pid {}", k, caid, pid);
            emm.push(pid);
        }
        let duplicate = emm
            .iter()
            .find(|&&p| d.get_ddci_pid(i32::from(p)).is_some())
            .copied();
        if let Some(p) = duplicate {
            ms_log::log!("CAT pid {} already in use, skipping CAT", p);
            if let Some(d) = self.devices.get_mut(&dev) {
                d.cat_processed = true;
            }
            return;
        }
        let Some(d) = self.devices.get_mut(&dev) else {
            return;
        };
        // Rebuild this adapter's EMM set so dropped EMMs lose sweep protection.
        d.emm_pids.retain(|&(a, _)| a != ad);
        let pmt0 = d.pmt[0].id;
        for &p in &emm {
            if self.add_pid_mapping_table(ad, p, pmt0, dev, true) >= 0
                && let Some(d) = self.devices.get_mut(&dev)
            {
                d.emm_pids.insert((ad, p));
            }
        }
        if let Some(d) = self.devices.get_mut(&dev) {
            d.cat_processed = true;
        }
    }

    /// `ddci_process_cat` reached through the section filter added for pid 1.
    pub fn process_cat_filter(&mut self, filter: usize, section: &[u8]) {
        if let Some(&(ad, dev)) = self.filters.get(&filter) {
            self.process_cat(ad, section, dev);
        }
    }

    /// `save_channels`: never overwrites an existing ddci.conf.
    pub fn save_channels(&self, path: &Path) -> io::Result<()> {
        if path.exists() {
            ms_log::log!("{} already exists, not saving", path.display());
            return Ok(());
        }
        let mut s = String::from(
            "# Format: SID: DDCI1,DDCI2\n# Use # for comments\n# To decrypt channel with sid SID it will try in order DDCI1 then DDCI2\n# To prevent the SID from using any DDCI, include an empty list (eg: SID: )\n# When a new channel it will be used, minisatip will determine the matching DDCIs based on their reported CA IDs\n",
        );
        for c in self.channels.values() {
            let list: Vec<String> = c.ddci.iter().map(u8::to_string).collect();
            s.push_str(&format!("{}:    {} # {}\n", c.sid, list.join(","), c.name));
        }
        std::fs::write(path, s)
    }

    /// `load_channels`: loaded entries are locked to their DDCI list.
    pub fn load_channels(&mut self, path: &Path) -> io::Result<usize> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let mut n = 0;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("");
            let Some((sid, list)) = line.split_once(':') else {
                continue;
            };
            let sid = parse_int(sid, 0);
            if sid <= 0 || sid > 0xFFFF {
                continue;
            }
            let c = self.channels.entry(sid as u16).or_default();
            c.sid = sid as u16;
            c.locked = true;
            c.ddci.clear();
            n += 1;
            let mut shown = String::new();
            for (i, item) in list.trim().split(',').enumerate() {
                let v = parse_int(item, -1);
                if (0..MAX_ADAPTERS as i64).contains(&v) && c.ddci.len() < MAX_ADAPTERS {
                    // C++ separates on the argument index, even after a skip.
                    if i > 0 {
                        shown.push(',');
                    }
                    shown.push_str(&v.to_string());
                    c.ddci.push(v as u8);
                }
            }
            ms_log::logm!("Adding channel {}: DDCIs: {}", c.sid, shown);
        }
        ms_log::log!("Loaded {} channels from {}", n, path.display());
        Ok(n)
    }
}

/// Highest supported Enigma2 CI slot clock in a choices file (`ddci_tsclk_pick`).
/// Caps at `"high"` (whole-word match) because drivers reject `"extra_high"`.
pub fn tsclk_pick(choices: &str) -> Option<&'static str> {
    choices
        .split_whitespace()
        .any(|word| word == "high")
        .then_some("high")
}

/// `count_new` in `ddci_process_pmt`: counts the mappings a call creates.
fn count_new_mapping(d: &DdciDevice, ad: u16, pid: u16, pmt: &Program, mapped: &mut usize) {
    if !d
        .mapping
        .get(&(ad, pid))
        .is_some_and(|m| m.pmt.contains(&pmt.id))
    {
        *mapped += 1;
    }
}

/// `parse_int`: a leading decimal integer, else `default`.
fn parse_int(s: &str, default: i64) -> i64 {
    let s = s.trim();
    let end = s
        .char_indices()
        .find(|&(i, ch)| !(ch.is_ascii_digit() || (i == 0 && ch == '-')))
        .map_or(s.len(), |(i, _)| i);
    s[..end].parse().unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_ca::{CaDescriptor, EsStream};

    #[test]
    fn del_pmt_prunes_unlocked_channel_cache_but_keeps_locked_entries() {
        let mut ddci = Ddci::new();
        ddci.devices.insert(0, DdciDevice::opened(0));
        ddci.cams.insert(
            0,
            CamInfo {
                enabled: true,
                initialized: true,
                multiple_pmt: 1,
                max_ca_pmt: 1,
            },
        );
        ddci.caid_masks.insert(0, vec![(0x0B00, 0xFFFF)]);

        let unlocked = Program {
            id: 1,
            adapter: 1,
            sid: 100,
            pid: 0x100,
            caids: vec![CaDescriptor {
                caid: 0x0B00,
                pid: 0x150,
                private_data: Vec::new(),
            }],
            streams: vec![EsStream {
                pid: 0x101,
                stream_type: 27,
                is_audio: false,
                is_video: true,
                descriptors: Vec::new(),
            }],
            ..Program::default()
        };
        assert_eq!(ddci.process_pmt(1, &unlocked, false), TablesResult::Ok);
        assert!(ddci.channels.contains_key(&100));
        assert!(!ddci.channels[&100].locked);

        ddci.channels.insert(
            200,
            Channel {
                ddci: vec![0],
                sid: 200,
                name: "Locked".to_owned(),
                locked: true,
            },
        );
        let locked = Program {
            id: 2,
            adapter: 2,
            sid: 200,
            pid: 0x200,
            ..unlocked.clone()
        };
        assert_eq!(ddci.process_pmt(2, &locked, false), TablesResult::Ok);

        ddci.del_pmt(1, &unlocked);
        assert!(!ddci.channels.contains_key(&100));
        ddci.del_pmt(2, &locked);
        assert!(ddci.channels.get(&200).is_some_and(|c| c.locked));
    }

    fn ca_program(id: i32, adapter: u16, sid: u16, pid: u16, es_pid: u16, ca_pid: u16) -> Program {
        Program {
            id,
            adapter,
            sid,
            pid,
            caids: vec![CaDescriptor {
                caid: 0x0B00,
                pid: ca_pid,
                private_data: Vec::new(),
            }],
            streams: vec![EsStream {
                pid: es_pid,
                stream_type: 27,
                is_audio: false,
                is_video: true,
                descriptors: Vec::new(),
            }],
            ..Program::default()
        }
    }

    fn multi_pmt_ddci() -> Ddci {
        let mut ddci = Ddci::new();
        ddci.devices.insert(0, DdciDevice::opened(0));
        ddci.cams.insert(
            0,
            CamInfo {
                enabled: true,
                initialized: true,
                multiple_pmt: 1,
                max_ca_pmt: 4,
            },
        );
        ddci.caid_masks.insert(0, vec![(0x0B00, 0xFFFF)]);
        ddci
    }

    #[test]
    fn mandatory_pids_keep_same_adapter_multi_pmt_refcounts() {
        let mut ddci = multi_pmt_ddci();
        ddci.create_adapter(0);
        ddci.create_adapter(1);
        let p1 = ca_program(1, 1, 100, 0x100, 0x101, 0x150);
        let p2 = ca_program(2, 1, 101, 0x110, 0x111, 0x160);
        assert_eq!(ddci.process_pmt(1, &p1, false), TablesResult::Ok);
        assert_eq!(ddci.process_pmt(1, &p2, false), TablesResult::Ok);

        let d = &ddci.devices[&0];
        assert_eq!(d.cat_owner, Some(1));
        assert_eq!(d.mapping[&(1, 1)].ddci_pid, 1);
        assert_eq!(d.mapping[&(1, 1)].pmt, [1, 2].into());
        assert_eq!(d.mapping[&(1, 20)].ddci_pid, 20);
        assert_eq!(d.mapping[&(1, 20)].pmt, [1, 2].into());

        ddci.del_pmt(1, &p1);
        let d = &ddci.devices[&0];
        assert_eq!(d.cat_owner, Some(1));
        assert_eq!(d.mapping[&(1, 1)].pmt, [2].into());
        assert_eq!(d.mapping[&(1, 20)].pmt, [2].into());
        assert_eq!(ddci.filters.values().filter(|&&(ad, _)| ad == 1).count(), 1);

        ddci.del_pmt(1, &p2);
        let d = &ddci.devices[&0];
        assert_eq!(d.cat_owner, None);
        assert!(d.mapping.is_empty());
        assert!(ddci.filters.is_empty());
    }

    #[test]
    fn mandatory_pids_do_not_spill_and_hand_over_all_surviving_pmts() {
        let mut ddci = multi_pmt_ddci();
        for a in [0, 1, 2] {
            ddci.create_adapter(a);
        }
        let p1 = ca_program(1, 1, 100, 0x100, 0x101, 0x150);
        let p2 = ca_program(2, 2, 200, 0x200, 0x201, 0x250);
        let p3 = ca_program(3, 2, 201, 0x210, 0x211, 0x260);
        assert_eq!(ddci.process_pmt(1, &p1, false), TablesResult::Ok);
        assert_eq!(ddci.process_pmt(2, &p2, false), TablesResult::Ok);
        assert_eq!(ddci.process_pmt(2, &p3, false), TablesResult::Ok);

        {
            let d = &ddci.devices[&0];
            assert_eq!(d.cat_owner, Some(1));
            assert!(!d.mapping.contains_key(&(2, 1)));
            assert!(!d.mapping.contains_key(&(2, 20)));
            assert!(d.get_ddci_pid(2).is_none());
            assert!(d.get_ddci_pid(21).is_none());
        }

        ddci.del_pmt(1, &p1);
        let d = &ddci.devices[&0];
        assert_eq!(d.cat_owner, Some(2));
        assert!(!d.cat_processed);
        assert_eq!(d.mapping[&(2, 1)].ddci_pid, 1);
        assert_eq!(d.mapping[&(2, 1)].pmt, [2, 3].into());
        assert_eq!(d.mapping[&(2, 20)].ddci_pid, 20);
        assert_eq!(d.mapping[&(2, 20)].pmt, [2, 3].into());
        assert_eq!(ddci.filters.values().collect::<Vec<_>>(), vec![&(2, 0)]);
    }

    #[test]
    fn issue_1565_rejects_pid_0_and_17_and_skips_reserved_pids() {
        let mut ddci = Ddci::new();
        ddci.devices.insert(0, DdciDevice::opened(0));
        assert_eq!(ddci.add_pid_mapping_table(1, 0, 1, 0, false), -1);
        assert_eq!(ddci.add_pid_mapping_table(1, 17, 1, 0, false), -1);
        assert_eq!(ddci.add_pid_mapping_table(1, 18, 1, 0, false), -1);
        assert!(ddci.devices[&0].mapping.is_empty());

        assert_eq!(ddci.add_pid_mapping_table(1, 1, 1, 0, false), 1);
        assert_eq!(ddci.add_pid_mapping_table(2, 1, 2, 0, false), -1);

        assert_eq!(ddci.add_pid_mapping_table(1, 16, 1, 0, false), 16);
        assert_eq!(ddci.add_pid_mapping_table(2, 16, 2, 0, false), 19);

        assert_eq!(ddci.add_pid_mapping_table(1, 19, 1, 0, false), 21);

        let mut pmt_bad = ca_program(10, 1, 900, 0, 0x301, 0x350);
        assert_eq!(ddci.process_pmt(1, &pmt_bad, false), TablesResult::NoRetry);
        pmt_bad.pid = 17;
        assert_eq!(ddci.process_pmt(1, &pmt_bad, false), TablesResult::NoRetry);
        pmt_bad.pid = 18;
        assert_eq!(ddci.process_pmt(1, &pmt_bad, false), TablesResult::NoRetry);
    }
}
