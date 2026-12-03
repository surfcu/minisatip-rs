//! `Tuner` trait and the parameter types shared by all backends.

use std::collections::BTreeSet;
use std::fmt;
use std::io;

/// Size of an MPEG-2 transport-stream packet in bytes.
pub const TS_PACKET_SIZE: usize = 188;
/// PID list entry meaning "all PIDs", matching the C++ sentinel.
pub const PID_ALL: u16 = 8192;

/// DVB delivery system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeliverySystem {
    /// DVB-S.
    DvbS,
    /// DVB-S2.
    DvbS2,
    /// DVB-T.
    DvbT,
    /// DVB-T2.
    DvbT2,
    /// DVB-C.
    DvbC,
    /// DVB-C2.
    DvbC2,
    /// Undefined delivery system (`SYS_UNDEFINED`).
    #[default]
    Undefined,
    /// Any other `fe_delivery_system_t` value.
    Other(i32),
}

/// `EnumMap::reverse_lookup` name of a `fe_delivery_system_t` number
/// (dvb.cpp:100-120), used by log messages that print the C++ table value.
pub fn delsys_name(number: i32) -> &'static str {
    crate::names::fe_delsys(number)
}

impl DeliverySystem {
    /// `fe_delivery_system_t` number (`SYS_*`).
    pub fn number(self) -> i32 {
        match self {
            DeliverySystem::DvbS => 5,
            DeliverySystem::DvbS2 => 6,
            DeliverySystem::DvbT => 3,
            DeliverySystem::DvbT2 => 16,
            DeliverySystem::DvbC => 1,
            DeliverySystem::DvbC2 => 19,
            DeliverySystem::Undefined => 0,
            DeliverySystem::Other(value) => value,
        }
    }

    /// `fe_delsys_map.reverse_lookup`: the C++ name for this system.
    pub fn name(self) -> &'static str {
        delsys_name(self.number())
    }
}

/// Satellite polarisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Polarization {
    /// Horizontal.
    Horizontal,
    /// Vertical.
    Vertical,
    /// Circular left.
    Left,
    /// Circular right.
    Right,
    /// No polarisation specified.
    #[default]
    None,
}

/// Tuning parameters passed from the RTSP layer; backend-specific fields are optional.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TuneParams {
    /// Frequency in kHz, like the C++ `transponder::freq`.
    ///
    /// SAT>IP sends MHz, so `freq=11361.75` parses to `11_361_750`.
    pub freq: i32,
    /// Polarisation.
    pub pol: Polarization,
    /// Whether `pol` was present, like the C++ optional `tp->pol`.
    ///
    /// An explicitly specified `pol=0` maps to `Polarization::None` but is
    /// distinct from an absent value in `compare_slave_parameters`, where C++
    /// uses `value_or(-1)`.
    pub pol_specified: bool,
    /// Delivery system (`msys`).
    pub msys: DeliverySystem,
    /// Symbol rate in sym/s, like the C++ `transponder::sr` (`sr * 1000`).
    pub sr: u32,
    /// Whether `sr` was explicitly present (e.g. `sr=0` vs omitted).
    pub sr_specified: bool,
    /// Source or diSEqC input (`std::optional<int>` in C++).
    pub src: i32,
    /// Whether `src` was present, like the C++ optional `diseqc`.
    pub src_specified: bool,
    /// DVB code rate (`fe_code_rate_t`).
    pub fec: u8,
    /// Whether `fec` was present, like the C++ optional field.
    pub fec_specified: bool,
    /// Modulation (`fe_modulation_t`).
    pub mtype: u32,
    /// Whether `mtype` was present, like the C++ optional field.
    pub mtype_specified: bool,
    /// Pilot symbols (DVB-S2).
    pub plts: Option<bool>,
    /// Roll-off (`fe_rolloff_t`).
    pub ro: Option<u8>,
    /// Bandwidth in Hz (DVB-T/C).
    pub bw: Option<u32>,
    /// PLP or ISI (DVB-T2/S2).
    pub plp: Option<i32>,
    /// PIDs requested together with the tune.
    pub pids: PidSet,
    /// Frontend number (`fe`).
    pub fe: Option<i32>,
    /// Transmission mode (`fe_transmit_mode_t`).
    pub tmode: Option<i32>,
    /// Guard interval (`fe_guard_interval_t`).
    pub gi: Option<i32>,
    /// T2 transponder id (`t2id`).
    pub t2id: Option<i32>,
    /// Stream or input-stream id (`sm`).
    pub sm: Option<i32>,
    /// DVB-C2 tuner frequency (`c2tft`).
    pub c2tft: Option<i32>,
    /// DVB-C2 data slice (`ds`).
    pub ds: Option<i32>,
    /// Spectral inversion (`fe_spectral_inversion_t`).
    pub specinv: Option<i32>,
    /// PLS mode (`fe_pls_mode_t`).
    pub plsm: Option<i32>,
    /// PLS code (`plsc`).
    pub plsc: Option<i32>,
    /// External PMT PID (`x_pmt`).
    pub x_pmt: Option<i32>,
}

impl TuneParams {
    /// `fe_pol_map` number: 0 none, 1 v, 2 h, 3 r, 4 l.
    pub fn pol_number(&self) -> i32 {
        match self.pol {
            Polarization::None => 0,
            Polarization::Vertical => 1,
            Polarization::Horizontal => 2,
            Polarization::Right => 3,
            Polarization::Left => 4,
        }
    }

    /// `tp->diseqc.value_or(0)`.
    pub fn src_value(&self) -> i32 {
        if self.src_specified { self.src } else { 0 }
    }

    /// `tp->sys.value_or(SYS_UNDEFINED)` as a `fe_delivery_system_t`.
    pub fn sys_number(&self) -> i32 {
        self.msys.number()
    }

    /// `tp->fe.value_or(0)`.
    pub fn fe_value(&self) -> i32 {
        self.fe.unwrap_or(0)
    }

    /// `tp->fec.value_or(FEC_AUTO)`.
    pub fn fec_value(&self) -> i32 {
        if self.fec_specified {
            i32::from(self.fec)
        } else {
            9
        }
    }

    /// `tp->mtype.value_or(QAM_AUTO)`.
    pub fn mtype_value(&self) -> i32 {
        if self.mtype_specified {
            self.mtype as i32
        } else {
            6
        }
    }

    /// `tp->plts.value_or(PILOT_AUTO)`.
    pub fn plts_number(&self) -> i32 {
        match self.plts {
            Some(true) => 0,
            Some(false) => 1,
            None => 2,
        }
    }

    /// `tp->bw.value_or(8000000)`.
    pub fn bw_value(&self) -> i32 {
        self.bw.map_or(8_000_000, |bw| bw as i32)
    }

    /// `tp->inversion.value_or(INVERSION_AUTO)`.
    pub fn inversion_value(&self) -> i32 {
        self.specinv.unwrap_or(2)
    }

    /// `tp->sr.value_or(0)`.
    pub fn sr_value(&self) -> i32 {
        self.sr as i32
    }

    /// Forces switch position 1 and DVB-S/S2 default modulation (`copy_dvb_parameters`).
    pub fn normalize_dvb_parameters(&mut self) {
        if self.src_value() < 1 {
            self.src = 1;
            self.src_specified = true;
        }
        if self.msys == DeliverySystem::DvbS2 && !self.mtype_specified {
            self.mtype = 9;
            self.mtype_specified = true;
        }
        if self.msys == DeliverySystem::DvbS && !self.mtype_specified {
            self.mtype = 0;
            self.mtype_specified = true;
        }
    }
}

/// Set of PIDs with the C++ `8192` sentinel meaning every PID.
#[derive(Clone, Default)]
pub struct PidSet {
    all: bool,
    len: usize,
    bits: Option<Box<[u64; 128]>>,
    extra: BTreeSet<u16>,
}

impl PartialEq for PidSet {
    fn eq(&self, other: &Self) -> bool {
        if self.all != other.all || self.len != other.len || self.extra != other.extra {
            return false;
        }
        match (&self.bits, &other.bits) {
            (None, None) => true,
            (Some(a), Some(b)) => a == b,
            (Some(a), None) | (None, Some(a)) => a.iter().all(|&w| w == 0),
        }
    }
}

impl Eq for PidSet {}

impl fmt::Debug for PidSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PidSet")
            .field("pids", &self.iter().collect::<BTreeSet<u16>>())
            .finish()
    }
}

struct PidSetIter<'a> {
    bits: Option<&'a [u64; 128]>,
    word_idx: usize,
    word: u64,
    emit_all: bool,
    extra: Option<std::collections::btree_set::Iter<'a, u16>>,
}

impl Iterator for PidSetIter<'_> {
    type Item = u16;

    fn next(&mut self) -> Option<u16> {
        if let Some(bits) = self.bits {
            while self.word == 0 {
                if self.word_idx >= 128 {
                    self.bits = None;
                    break;
                }
                self.word = bits[self.word_idx];
                self.word_idx += 1;
            }
            if self.word != 0 {
                let tz = self.word.trailing_zeros() as usize;
                self.word &= self.word - 1;
                return Some(((self.word_idx - 1) * 64 + tz) as u16);
            }
        }
        if self.emit_all {
            self.emit_all = false;
            return Some(PID_ALL);
        }
        self.extra.as_mut()?.next().copied()
    }
}

impl PidSet {
    /// Creates an empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a set containing only the "all PIDs" sentinel.
    pub fn all() -> Self {
        Self {
            all: true,
            len: 1,
            bits: None,
            extra: BTreeSet::new(),
        }
    }

    /// Creates a set from an iterator of PIDs.
    pub fn from_pids<I: IntoIterator<Item = u16>>(pids: I) -> Self {
        let mut set = Self::new();
        set.extend(pids);
        set
    }

    /// Adds a PID; `PID_ALL` switches the set to "all".
    pub fn insert(&mut self, pid: u16) {
        if pid < PID_ALL {
            let bits = self.bits.get_or_insert_with(|| Box::new([0u64; 128]));
            let word = &mut bits[usize::from(pid) >> 6];
            let mask = 1u64 << (pid & 63);
            if *word & mask == 0 {
                *word |= mask;
                self.len += 1;
            }
        } else if pid == PID_ALL {
            if !self.all {
                self.all = true;
                self.len += 1;
            }
        } else if self.extra.insert(pid) {
            self.len += 1;
        }
    }

    /// Adds every PID from an iterator.
    pub fn extend<I: IntoIterator<Item = u16>>(&mut self, pids: I) {
        for pid in pids {
            self.insert(pid);
        }
    }

    /// Removes a PID.
    pub fn remove(&mut self, pid: u16) {
        if pid < PID_ALL {
            if let Some(bits) = self.bits.as_mut() {
                let word = &mut bits[usize::from(pid) >> 6];
                let mask = 1u64 << (pid & 63);
                if *word & mask != 0 {
                    *word &= !mask;
                    self.len -= 1;
                }
            }
        } else if pid == PID_ALL {
            if self.all {
                self.all = false;
                self.len -= 1;
            }
        } else if self.extra.remove(&pid) {
            self.len -= 1;
        }
    }

    /// Removes all entries.
    pub fn clear(&mut self) {
        self.all = false;
        self.len = 0;
        if let Some(bits) = self.bits.as_mut() {
            bits.fill(0);
        }
        self.extra.clear();
    }

    /// Whether `pid` is selected, or whether the set is in "all" mode.
    #[inline]
    pub fn contains(&self, pid: u16) -> bool {
        if self.all {
            return true;
        }
        self.contains_exact(pid)
    }

    /// Exact membership, without the `PID_ALL` sentinel widening the answer.
    #[inline]
    pub fn contains_exact(&self, pid: u16) -> bool {
        if pid < PID_ALL {
            self.bits
                .as_deref()
                .is_some_and(|b| (b[usize::from(pid) >> 6] >> (pid & 63)) & 1 != 0)
        } else if pid == PID_ALL {
            self.all
        } else {
            self.extra.contains(&pid)
        }
    }

    /// Whether the set contains the `PID_ALL` sentinel.
    #[inline]
    pub fn is_all(&self) -> bool {
        self.all
    }

    /// Number of stored entries, including the sentinel.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no PID is stored.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Iterates over the stored entries.
    pub fn iter(&self) -> impl Iterator<Item = u16> + '_ {
        PidSetIter {
            bits: self.bits.as_deref(),
            word_idx: 0,
            word: 0,
            emit_all: self.all,
            extra: (!self.extra.is_empty()).then(|| self.extra.iter()),
        }
    }
}

/// Frontend lock state, with C++-style 0..255 strength and SNR values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignalStatus {
    /// Whether the frontend reports a lock.
    pub locked: bool,
    /// Signal strength, 0..255.
    pub strength: u16,
    /// Signal-to-noise ratio, 0..255.
    pub snr: u16,
    /// Bit error rate (`ber`), 0 when the backend does not report it.
    pub ber: u32,
    /// SNR in dB (`ad->db`); [`SignalStatus::DB_UNKNOWN`] when not measured.
    pub db: u16,
    /// `ad->status >= 0`: `false` until a status is read after a tune. The
    /// SAT>IP DESCRIBE then prints the `255,1,15` placeholder (adapter.cpp:1471).
    pub status_valid: bool,
}

impl Default for SignalStatus {
    fn default() -> Self {
        Self {
            locked: true,
            strength: 255,
            snr: 255,
            ber: 0,
            db: Self::DB_UNKNOWN,
            status_valid: true,
        }
    }
}

impl SignalStatus {
    /// C++ `MAX_DB` (adapter.h:33): the `ad->db` value before a measurement.
    pub const DB_UNKNOWN: u16 = 65535;

    /// Creates a locked status with explicit strength and SNR.
    pub fn locked(strength: u16, snr: u16) -> Self {
        Self {
            locked: true,
            strength,
            snr,
            ber: 0,
            db: Self::DB_UNKNOWN,
            status_valid: true,
        }
    }
}

/// Errors returned by tuner backends.
#[derive(Debug)]
pub enum TunerError {
    /// The backing file or device failed.
    Io(io::Error),
    /// The backend rejected the request with a C++-style negative code.
    Backend(i32),
}

impl fmt::Display for TunerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "tuner I/O error: {error}"),
            Self::Backend(code) => write!(f, "tuner backend error: {code}"),
        }
    }
}

impl std::error::Error for TunerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Backend(_) => None,
        }
    }
}

impl From<io::Error> for TunerError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Result alias used by the tuner API.
pub type Result<T> = std::result::Result<T, TunerError>;

/// Caller-owned buffer that only ever holds whole 188-byte packets.
#[derive(Debug, Clone, Default)]
pub struct TsBuf {
    data: Vec<u8>,
    capacity: usize,
}

impl TsBuf {
    /// Creates a buffer rounded down to a whole number of packets, allocated lazily.
    pub fn new(capacity_bytes: usize) -> Self {
        let capacity = capacity_bytes / TS_PACKET_SIZE * TS_PACKET_SIZE;
        Self {
            data: Vec::new(),
            capacity,
        }
    }

    /// Creates a buffer holding at most `packets` packets.
    pub fn with_packets(packets: usize) -> Self {
        Self::new(packets * TS_PACKET_SIZE)
    }

    /// Drops buffered packets.
    pub fn clear(&mut self) {
        self.data.clear();
    }

    /// Releases the backing allocation when no packets are buffered.
    pub fn release_if_empty(&mut self) {
        if self.data.is_empty() && self.data.capacity() > 0 {
            self.data = Vec::new();
        }
    }

    /// Currently allocated backing capacity in bytes.
    pub fn allocated_bytes(&self) -> usize {
        self.data.capacity()
    }

    /// Drops the first `bytes` bytes, rounded down to whole packets.
    ///
    /// This mirrors the `memmove` C++ performs when a new PAT is found after a
    /// tune (`check_new_transponder`, stream.cpp:880).
    pub fn discard_front(&mut self, bytes: usize) {
        let bytes = bytes.min(self.data.len()) / TS_PACKET_SIZE * TS_PACKET_SIZE;
        self.data.drain(..bytes);
    }

    /// Bytes currently buffered.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether no packets are buffered.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Capacity in whole packets.
    pub fn capacity_packets(&self) -> usize {
        self.capacity / TS_PACKET_SIZE
    }

    /// Space left in bytes; always a multiple of 188.
    pub fn remaining_bytes(&self) -> usize {
        self.capacity - self.data.len()
    }

    /// Buffered bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// Buffered bytes for in-place stages (descrambling, DDCI remapping).
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    /// Lends the packets to a stage that may append up to the capacity
    /// (`ad->rlen` growing to `ad->lbuf`), then keeps whole packets only.
    pub fn with_vec(&mut self, f: impl FnOnce(&mut Vec<u8>, usize)) {
        f(&mut self.data, self.capacity);
        debug_assert!(
            self.data.len() <= self.capacity && self.data.len().is_multiple_of(TS_PACKET_SIZE),
            "stage left {} bytes in a {} byte buffer",
            self.data.len(),
            self.capacity
        );
        let len = self.data.len().min(self.capacity) / TS_PACKET_SIZE * TS_PACKET_SIZE;
        self.data.truncate(len);
    }

    /// Iterates over whole buffered packets.
    pub fn packets(&self) -> impl Iterator<Item = &[u8]> {
        self.data
            .as_chunks::<TS_PACKET_SIZE>()
            .0
            .iter()
            .map(|packet| packet.as_slice())
    }

    pub(crate) fn push_packet(&mut self, packet: &[u8]) -> bool {
        if packet.len() != TS_PACKET_SIZE || self.remaining_bytes() < TS_PACKET_SIZE {
            return false;
        }
        self.data.extend_from_slice(packet);
        true
    }

    /// Appends the whole TS packets of `data` that fit; returns bytes appended.
    /// Backends use this to fill the buffer from their media source.
    pub fn push_data(&mut self, data: &[u8]) -> usize {
        let whole = (data.len() / TS_PACKET_SIZE) * TS_PACKET_SIZE;
        let fit = whole.min(self.remaining_bytes());
        if fit > 0 {
            self.data.extend_from_slice(&data[..fit]);
        }
        fit
    }

    /// Drops the first `bytes` (rounded down to a whole packet), like the C++
    /// `memmove` in `check_new_transponder` (src_stream.cpp:877).
    pub fn drain_prefix(&mut self, bytes: usize) {
        let bytes = (bytes.min(self.data.len())) / TS_PACKET_SIZE * TS_PACKET_SIZE;
        self.data.drain(..bytes);
    }
}

/// Outcome of [`Tuner::wait_readable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReadable {
    /// Backend has no pollable fd; caller waits on its command channel.
    Unsupported,
    /// Buffered data is ready or an input fd reported `POLLIN`.
    Ready,
    /// No input fd became readable before the timeout elapsed.
    TimedOut,
    /// An input fd reported `POLLERR`, `POLLHUP` or `POLLNVAL`.
    ErrOrHup,
}

/// A tuning backend.
pub trait Tuner {
    /// Applies tuning parameters.
    fn tune(&mut self, params: &TuneParams) -> Result<()>;
    /// Replaces the PID filter.
    fn set_pids(&mut self, pids: &PidSet) -> Result<()>;
    /// PIDs that carry a section filter, so PES-filter demux modes open them
    /// as PSI (`dvb_is_psi`); the default ignores them.
    fn set_section_pids(&mut self, _pids: &PidSet) {}
    /// Latest frontend status.
    fn status(&self) -> SignalStatus;
    /// Appends whole TS packets to `buf` and returns the bytes appended.
    fn read(&mut self, buf: &mut TsBuf) -> Result<usize>;
    /// The last output stopped (`ad->standby`); the default does nothing.
    fn standby(&mut self) {}
    /// Takes `ad->wait_new_stream` after a tuner restart. Only satipc sets it
    /// (`satipc_handle_play`, src_satipc.cpp:211-216).
    fn take_wait_new_stream(&mut self) -> bool {
        false
    }
    /// Whether `read` refreshed cached frontend status since the last check.
    fn take_status_refreshed(&mut self) -> bool {
        true
    }
    /// Waits up to `timeout` for input readability; default uses channel wait.
    fn wait_readable(&mut self, _timeout: std::time::Duration) -> WaitReadable {
        WaitReadable::Unsupported
    }
    /// Registers an optional command-wake fd so `wait_readable` can block longer.
    fn set_wake_fd(&mut self, _fd: i32) {}
    /// True when a partial `read()` already drained the source until `WouldBlock`.
    fn drained_on_partial(&self) -> bool {
        false
    }
    /// Currently open `(pid, demux_fd)` pairs on the kernel demux, if backed by one.
    fn open_demux_fds(&self) -> Option<Vec<(u16, u32)>> {
        None
    }
}
