//! `ca_device_t`, host side: TPDU link layer, SPDU sessions, keepalive and watchdogs.

use super::asn1::{decode_len, encode_len};
use super::clock::Clock;
use super::consts::*;
use super::link::{
    CA_CI_LINK, CA_CI_MODULE_READY, CaLink, ResetResult, SlotInfo, reset_and_wait_ready,
};
use super::resources::{App, Handler, cmd_reply, cmd_tracked, find_handler};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io;
use std::sync::Arc;

/// `EIO`: a failed write with it means the CAM was removed.
const EIO: i32 = 5;

/// `#define DEFAULT_LOG LOG_DVBCA` (ca.cpp:52).
const DEFAULT_LOG: u32 = ms_log::LOG_DVBCA;

/// `CA_STATE_*`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CaState {
    #[default]
    Inactive,
    Active,
    Initialized,
}

/// Framing on the CA device: TPDUs (`/dev/dvb`) or bare SPDUs (`opts.enigma`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LinkMode {
    #[default]
    Tpdu,
    Enigma,
}

/// CI stack owner (`ca_mode` in ca.h): live tuner, hardware DDCI, enigma tuner, loopback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CaMode {
    #[default]
    Dvb,
    Ddci,
    Enigma,
    EnigmaDdci,
}

impl CaMode {
    /// Both enigma modes drive `/dev/ciN` with bare SPDUs.
    pub const fn is_enigma(self) -> bool {
        matches!(self, Self::Enigma | Self::EnigmaDdci)
    }
}

/// Enigma2 boxes expose at most two CI slots (`MAX_ENIGMA_CI_SLOTS`).
pub const MAX_ENIGMA_CI_SLOTS: u32 = 2;

/// Result of one read callback: C++ returns 1 (data or retry) or 0 (close the socket).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome {
    /// Session data gathered from the T_DATA objects; may be empty.
    Data(Vec<u8>),
    Again,
    Eof,
}

/// What the host reports to its owner; the CAM transport consumes the CAPMT ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// `ca_request_close`: the owner must close the CA socket.
    CloseRequested,
    /// The CAPMT slots were wiped (`dvbca_init_dev`).
    Opened,
    /// CA_INFO arrived: state is INITIALIZED, CAPMT hashes must be forgotten, CAIDs registered.
    CaInfo { caids: Vec<u16> },
    /// The CA support session closed (`APP_CA_close`).
    CaSessionClosed,
    /// `ca_release_pmts` during teardown: forget every PMT held on this CAM.
    ReleasePmts,
    /// An MMI menu or list arrived; `solicited` inside a `--cam-menu` request.
    MmiMenu { lines: Vec<String>, solicited: bool },
    MmiEnquiry {
        text: String,
        blind: bool,
        answer_len: u8,
        solicited: bool,
    },
    /// `check_new_key`: a descrambling key and its IV for `parity` (0 even,
    /// 1 odd). The bytes are never printed.
    CcKey {
        parity: u8,
        key: CcKeyBytes,
        iv: CcKeyBytes,
    },
    /// `disable_cws_for_all_pmts`: stop descrambling until the SAC resyncs.
    CcDisableCws,
}

/// AES key or IV carried by [`HostEvent::CcKey`]; zeroed on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct CcKeyBytes(pub [u8; 16]);

impl fmt::Debug for CcKeyBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CcKeyBytes(..)")
    }
}

impl Drop for CcKeyBytes {
    fn drop(&mut self) {
        self.0.fill(0);
        // Keeps the zeroing from being optimised away.
        std::hint::black_box(&self.0);
    }
}

/// An open session (`ca_session_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Session {
    pub number: u16,
    pub resource: u32,
    pub handler: &'static Handler,
    pub ai_version: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApduDir {
    HostToCam,
    CamToHost,
}

/// `--ddci-capture` APDU trace: slot, direction, session, tag and body length (never the body).
pub type ApduSink = Arc<dyn Fn(usize, ApduDir, u16, u32, usize) + Send + Sync>;

/// One APDU seen by the host, for traces and parity checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApduRecord {
    pub dir: ApduDir,
    pub session: u16,
    pub tag: u32,
    pub body: Vec<u8>,
}

/// Reply to an MMI menu or list the CAM opens by itself (`--cam-menu-unsolicited`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UnsolicitedMmi {
    /// Choice 1, then close: what C++ does.
    #[default]
    Answer1,
    /// Choice 0 (back), then close: what enigma2 sends.
    Answer0,
    /// No answer for up to [`MENU_IDLE_MS`], then choice 0 and close.
    Open,
}

/// Why a `--cam-menu` command was not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuError {
    /// No Application Information (enter) or MMI (answer, close) session.
    NoSession,
    /// No request is open, or no page waits for an answer.
    NotOpen,
    /// The choice is not on the page (a list takes only 0).
    BadChoice,
}

/// The MMI page waiting for an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmiPage {
    Menu { items: usize },
    List,
}

/// Kind of CAM MMI page last received from a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmiKind {
    Menu,
    List,
    Enquiry,
}

impl MmiKind {
    /// Wire label used by `/mmi.json`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Menu => "menu",
            Self::List => "list",
            Self::Enquiry => "enquiry",
        }
    }
}

/// Structured snapshot of the current or most recent CAM MMI page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MmiSnapshot {
    pub kind: MmiKind,
    pub open: bool,
    pub solicited: bool,
    pub title: String,
    pub subtitle: String,
    pub bottom: String,
    pub choices: Vec<String>,
    pub blind: bool,
    pub answer_len: u8,
    pub text_hash: u64,
    pub action: String,
    pub seq: u64,
    pub updated_ms: i64,
}

/// A menu request or a held unsolicited page ends after this long without activity.
pub const MENU_IDLE_MS: i64 = 120_000;

/// Host adapter tuned identity for `cam_stuck` cross-transponder comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransponderKey {
    pub src: i32,
    pub freq: i32,
    pub pol: i32,
    pub msys: i32,
    pub tsid: u16,
}

impl TransponderKey {
    /// Same source + known PAT `tsid`, else all tuned parameters equal.
    pub fn same_transponder(self, other: Self) -> bool {
        if self.tsid != 0 && other.tsid != 0 {
            self.src == other.src && self.tsid == other.tsid
        } else {
            (self.src, self.freq, self.pol, self.msys)
                == (other.src, other.freq, other.pol, other.msys)
        }
    }
}

impl std::fmt::Display for TransponderKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "src={}/freq={}/pol={}/msys={}/tsid={}",
            self.src, self.freq, self.pol, self.msys, self.tsid
        )
    }
}

/// Per-service 10 s decrypt window sample for `--cam-recovery` and `cam_stuck`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceWindow {
    pub sid: u16,
    pub tp_key: Option<TransponderKey>,
    pub scrambled: u64,
    pub clear: u64,
    pub input_healthy: bool,
}

impl ServiceWindow {
    /// Unkeyed sample with healthy input (unit tests without host adapters).
    pub const fn unkeyed(sid: u16, scrambled: u64, clear: u64) -> Self {
        Self {
            sid,
            tp_key: None,
            scrambled,
            clear,
            input_healthy: true,
        }
    }
}

/// Last qualified anchor regression retained across `del_pmt` for sequential zaps.
#[derive(Debug, Clone, Copy)]
struct LatchedRegression {
    pmt_id: usize,
    sid: u16,
    tp: TransponderKey,
    regressed_at: i64,
    regressed_seq: u64,
    last_stuck_at: i64,
    last_tier1_at: i64,
    last_tier1_seq: u64,
    last_tier1_kind: &'static str,
}

/// `--cam-recovery` state of one service on the DDCI path, keyed by SID.
struct ServiceRun {
    pmt_id: usize,
    generation: u64,
    joined: i64,
    capmt_joined: i64,
    stuck_since: i64,
    used: bool,
    warned: bool,
    tp_key: Option<TransponderKey>,
    ever_clean: bool,
    regressed_at: i64,
    regressed_seq: u64,
    last_stuck_at: i64,
    last_tier1_at: i64,
    last_tier1_seq: u64,
    last_tier1_kind: &'static str,
    post_windows: u32,
    stuck_post_windows: u32,
    post_join_stuck_windows: u32,
    cold_post_tier1_windows: u32,
    saw_in_join_window: bool,
    pre_wedge_non_clean: bool,
    latest_stuck: bool,
    latest_clean_100: bool,
}

/// One CI slot, host side.
pub struct CaDevice {
    pub id: usize,
    pub enabled: bool,
    pub state: CaState,
    pub mode: LinkMode,
    /// `/dev/ciN` and tsmux slot; may differ from `id` for `CaMode::EnigmaDdci`.
    pub ci_slot: u32,
    /// CI stack ownership mode (set at `init_dev`).
    pub ca_mode: CaMode,
    pub(super) link: Option<Box<dyn CaLink>>,
    pub(super) sock: Option<u64>,
    generation: u64,
    tpdu_buf: Vec<u8>,
    pub(super) caids: Vec<u16>,
    pub has_forced_caids: bool,
    pub(super) sessions: [Option<Session>; MAX_SESSIONS],
    pub uri_mask: i32,
    pub force_ci: bool,
    pub(super) ci_name: Vec<u8>,
    pub(super) pin: Vec<u8>,
    pub key: [[u8; 16]; 2],
    pub iv: [[u8; 16]; 2],
    /// Key register of the last `check_new_key` (0 even, 1 odd).
    pub parity: u8,
    #[cfg(feature = "ci-plus")]
    pub(crate) cc: Option<Box<super::ciplus::cc::CcState>>,
    #[cfg(feature = "ci-plus")]
    pub(super) ciplus_cert_dir: String,
    #[cfg(feature = "ci-plus")]
    pub(super) ciplus_cache_dir: String,
    pub datetime_response_interval: u64,
    pub datetime_next_send: i64,
    pub reconnect_next_try: i64,
    pub poll_fails: u32,
    pub pending_tag: u32,
    pub pending_session: u16,
    pub pending_since: i64,
    /// MMI message anchor of the CI+ key watchdog (ms; -1 unarmed).
    pub mmi_error_since: i64,
    /// Last CI+ key delivery (ms; -1 before the first key).
    pub last_key_ms: i64,
    /// Last read that returned data (ms; -1 none), the socket's `rtime`.
    pub last_rx_ms: i64,
    /// CI+ key watchdog timeout (ms; 0 disables it). No C++ equivalent.
    pub recovery_timeout_ms: i64,
    /// `--cam-menu-unsolicited`; the default is the C++ reply.
    pub unsolicited_mmi: UnsolicitedMmi,
    /// Last activity of a `--cam-menu` request (ms; -1 none open).
    pub(super) menu_request_ms: i64,
    /// Since when an unsolicited page is held open (ms; -1 none).
    pub(super) mmi_hold_ms: i64,
    pub(super) mmi_page: Option<MmiPage>,
    /// Latest MMI page received from the CAM (served by `/mmi.json`).
    pub(super) mmi_snapshot: Option<MmiSnapshot>,
    pub(super) mmi_seq: u64,
    /// `--cam-menu-snapshot` paths: `(page text_hash, choice)` steps.
    pub snapshot_paths: Vec<Vec<(u64, u8)>>,
    pub(super) snapshot: Option<super::snapshot::Snapshot>,
    /// When the last snapshot was scheduled (ms; -1 none).
    pub(super) snapshot_last: i64,
    /// `--cam-recovery` in ms; 0 disables the scrambled-output watchdog.
    pub cam_recovery_timeout_ms: i64,
    /// Anchor of the scrambled-output watchdog: the first MMI message (ms; -1 unarmed).
    pub cam_recovery_since: i64,
    /// Start of the current run of judged stuck windows (ms; -1 none). Any other window ends it.
    pub cam_recovery_stuck_since: i64,
    /// True while the last window was clean: an MMI message arms only then, so the
    /// slot was descrambling just before it. A stuck window clears it.
    pub cam_recovery_ok: bool,
    /// Time of the last `cam_recovery` reset (ms; -1 none).
    pub cam_recovery_last: i64,
    /// Zap guard: a CAPMT change clears the arming state (off with `--cam-recovery-no-zap-guard`).
    pub cam_recovery_zap_guard: bool,
    /// Opt-in Step 3 (`--cam-recovery-reset`): escalate confirmed stuck alerts to single-slot `CA_RESET`.
    pub cam_recovery_reset: bool,
    /// Timestamp of the last Step 3 single-slot reset; survives `teardown` (ms; -1 none).
    pub cam_reset_last_ms: i64,
    /// Consecutive Step 3 resets without sustained post-reset clean recovery; survives `teardown`.
    pub cam_reset_backoff_level: u32,
    /// Time of the last CAPMT change the guard saw (ms; -1 none).
    pub cam_recovery_changed: i64,
    /// A recovery fired: the worker re-sends this slot's CAPMTs ([`Self::take_cam_recovery`]).
    cam_recovery_due: bool,
    /// Per-service silent recovery state, keyed by SID.
    cam_recovery_services: BTreeMap<u16, ServiceRun>,
    /// CAPMT pmt ids whose service needs its silent re-send.
    silent_due: Vec<usize>,
    /// SIDs warned about being on more than one PMT.
    cam_recovery_duplicates: BTreeSet<u16>,
    /// When `state` transitioned to `Initialized` (ms; -1 while not initialised).
    pub ready_since: i64,
    /// Start of the current `cam_stuck` episode (ms; -1 none).
    pub cam_stuck_episode_since: i64,
    /// Whether the current `cam_stuck` episode has already alerted or logged held.
    pub cam_stuck_episode_alerted: bool,
    /// Time of the last emitted `cam_stuck` alert; survives `teardown` (ms; -1 none).
    pub cam_stuck_last_alert_ms: i64,
    /// Whether the current single-transponder stuck episode has already alerted or logged held.
    pub cam_single_stuck_episode_alerted: bool,
    /// Time of the last emitted `cam_single_stuck` notice; survives `teardown` (ms; -1 none).
    pub cam_single_stuck_last_alert_ms: i64,
    cam_stuck_batch_clean: bool,
    /// CAPMT join time per `(pmt_id, generation)` recorded when `add_pmt` sends the CAPMT.
    capmt_joined: BTreeMap<(usize, u64), i64>,
    /// `(transponder, sid, last_clean_ms)` previously seen clean on this slot; survives `teardown`.
    known_good: VecDeque<(TransponderKey, u16, i64)>,
    /// Last qualified anchor regression kept across `del_pmt` while the CAM stays initialised.
    latched_regression: Option<LatchedRegression>,
    /// This slot's `cam_state` changes; kept across reconnects.
    cam_states: ms_log::diag::events::CamStateFilter,
    close_requested: bool,
    events: VecDeque<HostEvent>,
    apdu_log: Option<Vec<ApduRecord>>,
    /// `--ddci-capture`: every APDU's header goes here.
    pub apdu_sink: Option<ApduSink>,
    pub(super) clock: Arc<dyn Clock>,
}

impl CaDevice {
    /// `alloc_ca_device`: disabled, no handle.
    pub fn new(id: usize, clock: Arc<dyn Clock>) -> Self {
        Self {
            id,
            enabled: false,
            state: CaState::Inactive,
            mode: LinkMode::Tpdu,
            ci_slot: id as u32,
            ca_mode: CaMode::Dvb,
            link: None,
            sock: None,
            generation: 0,
            tpdu_buf: Vec::new(),
            caids: Vec::new(),
            has_forced_caids: false,
            sessions: [None; MAX_SESSIONS],
            uri_mask: 0,
            force_ci: false,
            ci_name: Vec::new(),
            pin: Vec::new(),
            key: [[0; 16]; 2],
            iv: [[0; 16]; 2],
            parity: 0,
            #[cfg(feature = "ci-plus")]
            cc: None,
            #[cfg(feature = "ci-plus")]
            ciplus_cert_dir: "/etc/ssl/certs".to_owned(),
            #[cfg(feature = "ci-plus")]
            ciplus_cache_dir: "/var/cache/minisatip".to_owned(),
            datetime_response_interval: 0,
            datetime_next_send: 0,
            reconnect_next_try: 0,
            poll_fails: 0,
            pending_tag: 0,
            pending_session: 0,
            pending_since: -1,
            mmi_error_since: -1,
            last_key_ms: -1,
            last_rx_ms: -1,
            recovery_timeout_ms: 0,
            unsolicited_mmi: UnsolicitedMmi::default(),
            snapshot_paths: Vec::new(),
            snapshot: None,
            snapshot_last: -1,
            menu_request_ms: -1,
            mmi_hold_ms: -1,
            mmi_page: None,
            mmi_snapshot: None,
            mmi_seq: 0,
            cam_recovery_timeout_ms: 0,
            cam_recovery_since: -1,
            cam_recovery_stuck_since: -1,
            cam_recovery_ok: false,
            cam_recovery_last: -1,
            cam_recovery_zap_guard: true,
            cam_recovery_reset: false,
            cam_reset_last_ms: -1,
            cam_reset_backoff_level: 0,
            cam_recovery_changed: -1,
            cam_recovery_due: false,
            cam_recovery_services: BTreeMap::new(),
            silent_due: Vec::new(),
            cam_recovery_duplicates: BTreeSet::new(),
            ready_since: -1,
            cam_stuck_episode_since: -1,
            cam_stuck_episode_alerted: false,
            cam_stuck_last_alert_ms: -1,
            cam_single_stuck_episode_alerted: false,
            cam_single_stuck_last_alert_ms: -1,
            cam_stuck_batch_clean: false,
            capmt_joined: BTreeMap::new(),
            known_good: VecDeque::new(),
            latched_regression: None,
            cam_states: Default::default(),
            close_requested: false,
            events: VecDeque::new(),
            apdu_log: None,
            apdu_sink: None,
            clock,
        }
    }

    pub(super) fn now(&self) -> i64 {
        self.clock.tick_ms()
    }

    pub fn has_link(&self) -> bool {
        self.link.is_some()
    }

    /// Underlying OS fd for `poll(2)` when the link is backed by a real fd or socket.
    pub fn raw_fd(&self) -> Option<i32> {
        self.link.as_deref().and_then(CaLink::raw_fd)
    }

    /// Enigma CA devices signal module removal via `POLLPRI`.
    pub fn wants_pollpri(&self) -> bool {
        self.mode == LinkMode::Enigma
    }

    /// Replaces the device handle (`d->fd`).
    pub fn set_link(&mut self, link: Option<Box<dyn CaLink>>) {
        self.link = link;
    }

    /// The current socket generation (`d->sock`); `None` when closed.
    pub fn sock(&self) -> Option<u64> {
        self.sock
    }

    /// Opens a new socket generation, as `sockets_add` does.
    pub(super) fn new_sock(&mut self) -> u64 {
        self.generation += 1;
        self.sock = Some(self.generation);
        self.generation
    }

    pub fn caids(&self) -> &[u16] {
        &self.caids
    }

    /// `-ca-channels` CAIDs: kept over what the CAM reports.
    pub fn set_forced_caids(&mut self, caids: &[u16]) {
        self.caids = caids.iter().copied().take(MAX_CAID).collect();
        self.has_forced_caids = !self.caids.is_empty();
    }

    /// The CAM name from APPLICATION_INFO (`ci_name`), lossily decoded.
    pub fn ci_name(&self) -> String {
        String::from_utf8_lossy(&self.ci_name).into_owned()
    }

    pub fn ci_name_bytes(&self) -> &[u8] {
        &self.ci_name
    }

    pub fn set_ci_name(&mut self, name: &[u8]) {
        self.ci_name = name[..name.len().min(CI_NAME_MAX)].to_vec();
        #[cfg(feature = "ci-plus")]
        if let Some(cc) = self.cc.as_mut() {
            cc.set_ci_name(self.ci_name.clone());
        }
    }

    /// CI+ certificate (`root.pem`, ...) and authdata cache directories.
    #[cfg(feature = "ci-plus")]
    pub fn set_ciplus_paths(&mut self, cert_dir: &str, cache_dir: &str) {
        self.ciplus_cert_dir = cert_dir.to_owned();
        self.ciplus_cache_dir = cache_dir.to_owned();
        if let Some(cc) = self.cc.as_mut() {
            cc.set_paths(self.ciplus_cert_dir.clone(), self.ciplus_cache_dir.clone());
        }
    }

    /// `cc_ctrl_data`: created by `CIPLUS_APP_CC_create`, kept over teardown.
    #[cfg(feature = "ci-plus")]
    pub(crate) fn cc_state(&mut self) -> &mut super::ciplus::cc::CcState {
        let cert_dir = self.ciplus_cert_dir.clone();
        let cache_dir = self.ciplus_cache_dir.clone();
        let slot = self.id as u32;
        let ci_name = self.ci_name.clone();
        let uri_mask = self.uri_mask;
        self.cc.get_or_insert_with(|| {
            Box::new(super::ciplus::cc::CcState::new(
                cert_dir, cache_dir, slot, ci_name, uri_mask,
            ))
        })
    }

    /// `set_ca_pin`: at most 9 bytes are kept.
    pub fn set_pin(&mut self, pin: &[u8]) {
        self.pin = pin[..pin.len().min(PIN_MAX)].to_vec();
    }

    pub fn sessions(&self) -> impl Iterator<Item = &Session> {
        self.sessions.iter().flatten()
    }

    pub fn session(&self, number: u16) -> Option<&Session> {
        let idx = usize::from(number).checked_sub(1)?;
        self.sessions.get(idx)?.as_ref()
    }

    /// Records every APDU in and out from now on.
    pub fn record_apdus(&mut self, on: bool) {
        self.apdu_log = on.then(Vec::new);
    }

    pub fn take_apdu_log(&mut self) -> Vec<ApduRecord> {
        self.apdu_log
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    fn log_apdu(&mut self, dir: ApduDir, session: u16, tag: u32, body: &[u8]) {
        if let Some(sink) = self.apdu_sink.as_ref() {
            sink(self.id, dir, session, tag, body.len());
        }
        if let Some(log) = self.apdu_log.as_mut() {
            log.push(ApduRecord {
                dir,
                session,
                tag,
                body: body.to_vec(),
            });
        }
    }

    pub(super) fn push_event(&mut self, e: HostEvent) {
        self.events.push_back(e);
    }

    pub fn next_event(&mut self) -> Option<HostEvent> {
        self.events.pop_front()
    }

    /// `cam_state` mode: plain CI or CI+.
    pub fn mode_name(&self) -> &'static str {
        if self.force_ci { "ci" } else { "ci+" }
    }

    /// Sends a `cam_state` change for this slot (diagnostics only).
    pub fn report_state(&mut self, state: &str) {
        let (ca, mode) = (i64::try_from(self.id).unwrap_or(0), self.mode_name());
        self.cam_states.send(ca, state, mode);
    }

    /// `ca_request_close`.
    pub fn request_close(&mut self) {
        ms_log::log!("Requesting CA {} close", self.id);
        self.report_state("reset");
        self.close_requested = true;
        self.push_event(HostEvent::CloseRequested);
    }

    /// Whether a close was requested since the last call (`force_close`).
    pub fn take_close_request(&mut self) -> bool {
        std::mem::take(&mut self.close_requested)
    }

    /// `ca_reconnect_due`.
    pub fn reconnect_due(&self, now: i64) -> bool {
        self.enabled && self.link.is_none() && now >= self.reconnect_next_try
    }

    /// `ca_teardown`: drops volatile CAM state; `enabled` stays set.
    pub fn teardown(&mut self) {
        self.push_event(HostEvent::ReleasePmts);
        self.sessions = [None; MAX_SESSIONS];
        self.key = [[0; 16]; 2];
        self.iv = [[0; 16]; 2];
        if !self.has_forced_caids {
            self.caids.clear();
        }
        self.tpdu_buf.clear();
        self.poll_fails = 0;
        self.datetime_next_send = 0;
        self.pending_tag = 0;
        self.pending_session = 0;
        self.pending_since = -1;
        self.mmi_error_since = -1;
        self.last_key_ms = -1;
        self.last_rx_ms = -1;
        self.end_menu();
        self.mmi_snapshot = None;
        self.snapshot = None;
        self.cam_recovery_since = -1;
        self.cam_recovery_stuck_since = -1;
        self.cam_recovery_services.clear();
        self.silent_due.clear();
        self.cam_recovery_duplicates.clear();
        self.ready_since = -1;
        self.cam_stuck_episode_since = -1;
        self.cam_stuck_episode_alerted = false;
        self.cam_single_stuck_episode_alerted = false;
        self.cam_stuck_batch_clean = false;
        self.capmt_joined.clear();
        self.latched_regression = None;
        self.link = None;
        self.sock = None;
        self.close_requested = false;
        self.state = CaState::Inactive;
    }

    /// `ca_close`: only the current socket generation may tear down.
    pub fn close(&mut self, sock: u64) -> bool {
        if self.sock != Some(sock) {
            return false;
        }
        ms_log::log!("closing CA device {} fd {}", self.id, -1);
        self.teardown();
        true
    }

    /// `ca_init_failed`: drops the handle and stays enabled for the reconnect poller.
    pub fn init_failed(&mut self) {
        self.link = None;
        self.sock = None;
        self.state = CaState::Inactive;
        self.ready_since = -1;
        self.enabled = true;
    }

    /// `ca_init_en50221`: reset, wait for READY, then T_CREATE_TC.
    pub(super) fn init_en50221(&mut self) -> bool {
        let start = self.now();
        let id = self.id;
        let Some(link) = self.link.as_deref_mut() else {
            return false;
        };
        let mut info = SlotInfo::default();
        let reset = reset_and_wait_ready(link, &mut info, id, CA_RESET_ATTEMPTS, CA_READY_POLLS);
        if reset == ResetResult::IoError {
            ms_log::log!("ca_init_en50221: io error on ca {}", id);
            return false;
        }
        ms_log::log!(
            "initializing CA {} fd {} type {} flags 0x{:x}, after {} ms",
            id,
            -1,
            info.kind,
            info.flags,
            self.now() - start
        );
        if info.kind != CA_CI_LINK {
            ms_log::log!("incompatible CA interface");
            return false;
        }
        if info.flags & CA_CI_MODULE_READY == 0 {
            ms_log::log!("CA module not present or not ready");
            return false;
        }
        self.write_tpdu(T_CREATE_TC, &[]);
        self.new_sock();
        self.pending_since = self.now();
        self.mmi_error_since = -1;
        self.last_key_ms = -1;
        self.last_rx_ms = -1;
        true
    }

    /// `ca_init_enigma`.
    pub(super) fn init_enigma(&mut self) -> bool {
        let sock = self.new_sock();
        self.pending_since = self.now();
        self.mmi_error_since = -1;
        self.last_key_ms = -1;
        self.last_rx_ms = -1;
        ms_log::log!("initializing CA {} fd {} sock {}", self.id, -1, sock);
        true
    }

    /// `ca_slot_present`: an ioctl error lets the full init decide.
    pub(super) fn slot_present(&mut self) -> bool {
        match self.link.as_deref_mut().map(|l| l.slot_info()) {
            Some(Ok(info)) => info.has_module(),
            _ => true,
        }
    }

    fn write_raw(&mut self, buf: &[u8], eio_closes: bool) -> bool {
        let mut retries = 0;
        let rc = loop {
            let rc = match self.link.as_deref_mut() {
                Some(l) => l.write(buf),
                None => Err(io::Error::from(io::ErrorKind::NotConnected)),
            };
            match &rc {
                Err(e)
                    if retries < 3
                        && matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                {
                    retries += 1;
                }
                _ => break rc,
            }
        };
        match rc {
            Ok(n) if n == buf.len() => true,
            Ok(n) => {
                // C++ would print the stale errno; a short write has none.
                ms_log::log!(
                    "incomplete write to CA {} fd {} expected {} got {}, errno {} {}",
                    self.id,
                    -1,
                    buf.len(),
                    n,
                    0,
                    "Success"
                );
                false
            }
            Err(e) => {
                ms_log::log!(
                    "incomplete write to CA {} fd {} expected {} got {}, errno {} {}",
                    self.id,
                    -1,
                    buf.len(),
                    -1,
                    ms_log::errno(&e),
                    ms_log::strerror(&e)
                );
                if eio_closes && e.raw_os_error() == Some(EIO) {
                    self.request_close();
                }
                false
            }
        }
    }

    /// `ca_write_tpdu` on slot 0, connection 1; true when it went out.
    pub fn write_tpdu(&mut self, tag: u8, data: &[u8]) -> bool {
        if self.mode == LinkMode::Enigma {
            return self.write_raw(data, false);
        }
        let mut p = vec![0, 1, tag];
        match tag {
            T_RCV | T_CREATE_TC | T_CTC_REPLY | T_DELETE_TC | T_DTC_REPLY | T_REQUEST_TC => {
                p.extend_from_slice(&[1, 1]);
            }
            T_NEW_TC | T_TC_ERROR => {
                p.extend_from_slice(&[2, 1, data.first().copied().unwrap_or(0)])
            }
            T_DATA_LAST | T_DATA_MORE => {
                encode_len(data.len() + 1, &mut p);
                p.push(1);
                p.extend_from_slice(data);
            }
            _ => p.clear(),
        }
        if tag != T_DATA_LAST || !data.is_empty() {
            ms_log::hexdump!("WRITE TPDU: ", &p);
        }
        self.write_raw(&p, true)
    }

    /// `ca_write_spdu`; a session number of -1 goes out as 0xFFFF.
    pub fn write_spdu(&mut self, session_number: i32, tag: u8, data: &[u8], apdu: &[u8]) -> bool {
        let mut pkt = vec![tag];
        encode_len(data.len() + 2, &mut pkt);
        pkt.extend_from_slice(data);
        pkt.extend_from_slice(&(session_number as u16).to_be_bytes());
        pkt.extend_from_slice(apdu);
        let name = if session_number > 0 {
            self.sessions
                .get(session_number as usize - 1)
                .and_then(|s| *s)
                .map_or("(null)", |s| s.handler.name)
        } else {
            "none"
        };
        ms_log::debugm!(
            "ca_write_spdu: CA {}, session {}, name {}, write tag {:02X}, data length {}",
            self.id,
            session_number,
            name,
            tag,
            pkt.len()
        );
        if !pkt.is_empty() {
            ms_log::hexdump!("WRITE SPDU: ", &pkt);
        }
        self.write_tpdu(T_DATA_LAST, &pkt)
    }

    /// `ca_write_apdu` on the session at `idx`; a successful tracked command arms the watchdog.
    pub fn write_apdu(&mut self, idx: usize, tag: u32, body: &[u8]) -> bool {
        let Some(session) = self.sessions.get(idx).copied().flatten() else {
            return false;
        };
        let number = session.number;
        let mut pkt = tag.to_be_bytes()[1..].to_vec();
        encode_len(body.len(), &mut pkt);
        pkt.extend_from_slice(body);
        ms_log::log!(
            "ca_write_apdu: CA {}, session {}, name {}, write tag {:06X}, data length {}",
            self.id,
            number,
            session.handler.name,
            tag,
            body.len()
        );
        self.log_apdu(ApduDir::HostToCam, number, tag, body);
        let ok = self.write_spdu(i32::from(number), ST_SESSION_NUMBER, &[], &pkt);
        if ok {
            self.track_command(number, tag);
        }
        ok
    }

    fn track_command(&mut self, number: u16, tag: u32) {
        if !cmd_tracked(tag) || (self.pending_tag == tag && self.pending_session == number) {
            return;
        }
        self.pending_tag = tag;
        self.pending_session = number;
        self.pending_since = self.now();
    }

    fn match_reply(&mut self, number: u16, tag: u32) {
        if self.pending_tag != 0
            && number == self.pending_session
            && cmd_reply(self.pending_tag, tag)
        {
            self.clear_pending();
        }
    }

    fn clear_pending(&mut self) {
        self.pending_tag = 0;
        self.pending_session = 0;
    }

    /// `ca_read_tpdu`: one read of the device, answering CTC_REPLY and T_SB on the spot.
    pub fn read_tpdu(&mut self) -> ReadOutcome {
        let Some(link) = self.link.as_deref_mut() else {
            return ReadOutcome::Eof;
        };
        let mut data = [0u8; MAX_TPDU];
        let len = match link.read(&mut data) {
            Ok(0) => return ReadOutcome::Eof,
            Ok(n) => n.min(MAX_TPDU),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return ReadOutcome::Again;
            }
            Err(_) => return ReadOutcome::Eof,
        };
        self.poll_fails = 0;
        if !(len == 6 && data[5] == 0) {
            ms_log::hexdump!("READ TPDU: ", &data[..len]);
        }
        let mut out = Vec::new();
        let mut d = &data[len.min(2)..len];
        while let Some(&tag) = d.first() {
            let Some((asn_len, lfl)) = decode_len(&d[1..]) else {
                ms_log::log!(
                    "Received data with invalid asn from module on device {}",
                    self.id
                );
                ms_log::hexdump(Some("INVALID LENGTH: "), &data[..len]);
                break;
            };
            if asn_len < 1 || asn_len > d.len() - (1 + lfl) {
                ms_log::log!(
                    "Received data with invalid length from module on device {}",
                    self.id
                );
                ms_log::hexdump(Some("INVALID LENGTH: "), &data[..len]);
                break;
            }
            if out.len() + self.tpdu_buf.len() + asn_len > MAX_TPDU {
                // C++ prints the socket buffer bound (`*rb + buf_len`).
                ms_log::log!(
                    "Received data for CA {} larger than socket buffer (len {})",
                    self.id,
                    MAX_TPDU
                );
                self.tpdu_buf.clear();
                break;
            }
            let body = &d[2 + lfl..1 + lfl + asn_len];
            match tag {
                T_CTC_REPLY => {
                    ms_log::debugm!("Got CTC Replay (CA {})", self.id);
                    if self.state == CaState::Inactive {
                        self.state = CaState::Active;
                    }
                    self.write_tpdu(T_DATA_LAST, &[]);
                }
                T_DELETE_TC => {
                    ms_log::log!("Got \"Delete Transport Connection\" from module ");
                    return ReadOutcome::Eof;
                }
                T_DTC_REPLY => {
                    ms_log::log!("Got \"Delete Transport Connection Replay\" from module!\n");
                }
                T_REQUEST_TC => {
                    ms_log::log!(
                        "Got \"Request Transport Connection\" from Module ->currently not handled!"
                    );
                }
                T_DATA_MORE => self.tpdu_buf.extend_from_slice(body),
                T_DATA_LAST => {
                    if self.tpdu_buf.is_empty() {
                        out.extend_from_slice(body);
                    } else {
                        self.tpdu_buf.extend_from_slice(body);
                        out.append(&mut self.tpdu_buf);
                    }
                }
                T_SB => {
                    if body.first().is_some_and(|b| b & 0x80 != 0) {
                        self.write_tpdu(T_RCV, &[]);
                    }
                }
                _ => ms_log::log!("unhandled tpdu_tag 0x{:x}\n", tag),
            }
            d = &d[1 + lfl + asn_len..];
        }
        ReadOutcome::Data(out)
    }

    /// `ca_read_enigma`: SPDUs straight from the device; POLLPRI without data is a removal.
    pub fn read_enigma(&mut self, pri: bool) -> ReadOutcome {
        let Some(link) = self.link.as_deref_mut() else {
            return ReadOutcome::Eof;
        };
        let mut buf = [0u8; MAX_TPDU];
        if let Ok(n) = link.read(&mut buf)
            && n > 0
        {
            let len = n.min(buf.len());
            return ReadOutcome::Data(buf[..len].to_vec());
        }
        if pri && self.state != CaState::Inactive {
            self.request_close();
        }
        ReadOutcome::Again
    }

    /// Runs the read callback and `ca_read` until the device has nothing left; false on EOF.
    pub fn service(&mut self) -> bool {
        self.service_checked().0
    }

    /// Like [`Self::service`], also reporting whether any packet or EOF was consumed from the link.
    pub fn service_checked(&mut self) -> (bool, bool) {
        let mut consumed = false;
        loop {
            let r = match self.mode {
                LinkMode::Tpdu => self.read_tpdu(),
                LinkMode::Enigma => {
                    let pri = self
                        .link
                        .as_deref_mut()
                        .is_some_and(|l| l.priority_pending());
                    self.read_enigma(pri)
                }
            };
            match r {
                ReadOutcome::Data(d) if !d.is_empty() => {
                    consumed = true;
                    self.last_rx_ms = self.now();
                    self.handle_spdu(&d);
                }
                ReadOutcome::Data(_) => {
                    consumed = true;
                }
                ReadOutcome::Again => return (true, consumed),
                ReadOutcome::Eof => return (false, true),
            }
        }
    }

    /// `new_session`: refuses resources without a handler and a full table.
    fn new_session(&mut self, resource: u32) -> Option<usize> {
        let Some(handler) = find_handler(resource) else {
            ms_log::log!("CA {}: resource {:06X} is not supported", self.id, resource);
            return None;
        };
        let Some(idx) = self.sessions.iter().position(Option::is_none) else {
            ms_log::log!("Could not allocate a new session id for CA {}", self.id);
            return None;
        };
        self.sessions[idx] = Some(Session {
            number: idx as u16 + 1,
            resource,
            handler,
            ai_version: 0,
        });
        Some(idx)
    }

    /// `find_session_for_resource`: scans every session slot starting from index 0.
    pub fn find_session_for_resource(&self, resource: u32) -> Option<usize> {
        (0..MAX_SESSIONS).find(|&i| self.sessions[i].is_some_and(|s| s.resource == resource))
    }

    /// `ca_read`: all complete SPDUs carried by a CAM buffer.
    pub fn handle_spdu(&mut self, data: &[u8]) {
        ms_log::hexdump!("CAREAD", data);
        if data.is_empty() {
            return;
        }
        if self.state == CaState::Inactive {
            self.state = CaState::Active;
        }
        self.poll_fails = 0;
        let mut rest = data;
        while let Some(&tag) = rest.first() {
            let Some((len, llen)) = decode_len(&rest[1..]) else {
                ms_log::log!(
                    "Invalid SPDU length {:02X} {:02X} {:02X}",
                    rest.get(1).copied().unwrap_or(0),
                    rest.get(2).copied().unwrap_or(0),
                    rest.get(3).copied().unwrap_or(0)
                );
                return;
            };
            let start = 1 + llen + len;
            if start > rest.len() {
                return;
            }
            match tag {
                ST_OPEN_SESSION_REQUEST => {
                    let Some(r) = rest.get(1 + llen..1 + llen + 4) else {
                        return;
                    };
                    let resource = u32::from_be_bytes([r[0], r[1], r[2], r[3]]);
                    let idx = self.new_session(resource);
                    let status = if idx.is_some() { 0 } else { SS_NOT_FOUND };
                    let number = idx.map_or(-1, |i| i as i32 + 1);
                    let name = idx
                        .and_then(|i| self.sessions[i])
                        .map_or("none", |s| s.handler.name);
                    ms_log::log!(
                        "Found session_number {} for resource {:06X}, name {}, status {:02X}",
                        number,
                        resource,
                        name,
                        status
                    );
                    let mut pkt = vec![status];
                    pkt.extend_from_slice(&resource.to_be_bytes());
                    self.write_spdu(number, ST_OPEN_SESSION_RESPONSE, &pkt, &[]);
                    if let Some(idx) = idx {
                        self.app_create(idx, resource);
                    }
                    rest = &rest[start..];
                }
                ST_CLOSE_SESSION_REQUEST => {
                    let Some(b) = rest.get(1 + llen..1 + llen + 2) else {
                        return;
                    };
                    let number = u16::from_be_bytes([b[0], b[1]]);
                    if number < 1 || usize::from(number) > MAX_SESSIONS {
                        ms_log::log!("CA {}: bad session {}, dropping", self.id, number);
                        return;
                    }
                    let idx = usize::from(number) - 1;
                    // C++ prints a zeroed `handler.name` as glibc's "(null)".
                    let name = self.sessions[idx].map_or("(null)", |s| s.handler.name);
                    ms_log::log!("Received close session {}", name);
                    if self.sessions[idx].is_some() {
                        self.app_close(idx);
                    }
                    if self.pending_session == number {
                        self.clear_pending();
                    }
                    if self.pending_tag == 0 {
                        self.pending_since = self.now();
                    }
                    self.sessions[idx] = None;
                    let mut pkt = vec![0];
                    pkt.extend_from_slice(&number.to_be_bytes());
                    self.write_spdu(i32::from(number), ST_CLOSE_SESSION_RESPONSE, &pkt, &[]);
                    rest = &rest[start..];
                }
                ST_SESSION_NUMBER => {
                    let Some(b) = rest.get(1 + llen..3 + llen) else {
                        return;
                    };
                    let number = u16::from_be_bytes([b[0], b[1]]);
                    ms_log::debugm!("got ST_SESSION_NUMBER for session_number {}", number);
                    if number < 1 || usize::from(number) > MAX_SESSIONS {
                        ms_log::log!("CA {}: bad session {}, dropping", self.id, number);
                        return;
                    }
                    let idx = usize::from(number) - 1;
                    let tail = &rest[start..];
                    let consumed = if self.sessions[idx].is_some() {
                        self.read_apdu(idx, tail)
                    } else {
                        ms_log::log!("CA {}: session {} is not registered", self.id, number);
                        apdu_chain_len(tail)
                    };
                    rest = &rest[start + consumed..];
                }
                ST_OPEN_SESSION_RESPONSE
                | ST_CREATE_SESSION
                | ST_CREATE_SESSION_RESPONSE
                | ST_CLOSE_SESSION_RESPONSE => rest = &rest[start..],
                _ => return,
            }
        }
    }

    /// `ca_read_apdu`: every APDU of the SPDU goes to the session's handler; returns bytes consumed.
    pub fn read_apdu(&mut self, idx: usize, mut data: &[u8]) -> usize {
        ms_log::hexdump!("APDU", data);
        let total = data.len();
        while data.len() >= 4 && data[0] == 0x9F {
            let Some((len, llen)) = decode_len(&data[3..]) else {
                ms_log::log!(
                    "Invalid APDU length {:02X} {:02X} {:02X}",
                    data.get(3).copied().unwrap_or(0),
                    data.get(4).copied().unwrap_or(0),
                    data.get(5).copied().unwrap_or(0)
                );
                break;
            };
            let tag = u32::from_be_bytes([0, data[0], data[1], data[2]]);
            let Some(body) = data.get(3 + llen..3 + llen + len) else {
                break;
            };
            let Some(session) = self.sessions[idx] else {
                break;
            };
            let number = session.number;
            ms_log::log!(
                "ca_read_apdu: CA {}, session {}, name {}, read tag {:06X}, data length {}",
                self.id,
                number,
                session.handler.name,
                tag,
                len
            );
            if len > 0 {
                ms_log::hexdump!("data: ", body);
            }
            self.log_apdu(ApduDir::CamToHost, number, tag, body);
            self.match_reply(number, tag);
            self.app_apdu(idx, tag, body);
            data = &data[3 + llen + len..];
        }
        total - data.len()
    }

    /// `ca_timeout`, run every second: keepalive poll, DATE_TIME resend, watchdog.
    pub fn timeout(&mut self) {
        if self.mode == LinkMode::Tpdu {
            let ok = match self.state {
                CaState::Inactive => self.write_tpdu(T_CREATE_TC, &[]),
                _ => self.write_tpdu(T_DATA_LAST, &[]),
            };
            if ok {
                self.poll_fails = 0;
            } else {
                self.poll_fails += 1;
                if self.poll_fails >= CA_MAX_POLL_FAILS {
                    self.poll_fails = 0;
                    self.request_close();
                }
            }
        }
        if self.state == CaState::Initialized
            && self.datetime_response_interval != 0
            && self.now() > self.datetime_next_send
        {
            self.send_datetime();
        }
        let now = self.now();
        self.cmd_watchdog(now);
        self.mmi_recovery_watchdog(now);
        self.snapshot_tick(now);
        self.menu_idle_timeout(now);
    }

    /// The first open session of `app`, any resource version.
    pub(super) fn session_for_app(&self, app: App) -> Option<usize> {
        self.sessions
            .iter()
            .position(|s| s.is_some_and(|s| s.handler.app == app))
    }

    /// An Application Information session is open (`--cam-menu` enter).
    pub fn has_ai_session(&self) -> bool {
        self.session_for_app(App::AppInfo).is_some()
    }

    /// An MMI session is open (`--cam-menu` answer and close).
    pub fn has_mmi_session(&self) -> bool {
        self.session_for_app(App::Mmi).is_some()
    }

    /// A `--cam-menu` request is open: MMI pages wait for the requester.
    pub fn menu_open(&self) -> bool {
        self.menu_request_ms >= 0
    }

    /// Current or most recent MMI page received from this CAM.
    pub fn mmi_snapshot(&self) -> Option<&MmiSnapshot> {
        self.mmi_snapshot.as_ref()
    }

    pub(super) fn record_mmi(&mut self, mut snapshot: MmiSnapshot) {
        self.mmi_seq = self.mmi_seq.saturating_add(1);
        snapshot.seq = self.mmi_seq;
        snapshot.updated_ms = self.now();
        self.mmi_snapshot = Some(snapshot);
    }

    /// `--cam-menu`: sends `enter_menu` and opens a request. No C++ equivalent.
    pub fn enter_menu(&mut self) -> Result<(), MenuError> {
        self.snapshot_cancel();
        let idx = self
            .session_for_app(App::AppInfo)
            .ok_or(MenuError::NoSession)?;
        ms_log::log!("CA {}: entering the CAM menu on request", self.id);
        if !self.write_apdu(idx, TAG_ENTER_MENU, &[]) {
            return Err(MenuError::NoSession);
        }
        self.menu_request_ms = self.now();
        self.mmi_hold_ms = -1;
        self.mmi_page = None;
        if let Some(snap) = self.mmi_snapshot.as_mut() {
            snap.open = false;
        }
        Ok(())
    }

    /// `--cam-menu`: answers the waiting menu (0 = back) or list (0 only).
    pub fn menu_answer(&mut self, choice: u8) -> Result<(), MenuError> {
        if !self.menu_open() {
            return Err(MenuError::NotOpen);
        }
        let valid = match self.mmi_page {
            Some(MmiPage::Menu { items }) => usize::from(choice) <= items,
            Some(MmiPage::List) => choice == 0,
            None => return Err(MenuError::NotOpen),
        };
        if !valid {
            return Err(MenuError::BadChoice);
        }
        let idx = self.session_for_app(App::Mmi).ok_or(MenuError::NoSession)?;
        self.snapshot_cancel();
        ms_log::log!("CA {}: menu answer {} on request", self.id, choice);
        self.write_apdu(idx, TAG_MENU_ANSWER, &[choice]);
        self.menu_request_ms = self.now();
        self.mmi_page = None;
        if let Some(snap) = self.mmi_snapshot.as_mut() {
            snap.open = false;
            snap.action = format!("choice:{choice}");
        }
        Ok(())
    }

    /// `--cam-menu`: closes the MMI and ends the request or a held page.
    pub fn close_mmi(&mut self) -> Result<(), MenuError> {
        // Closing a held page before a snapshot starts is no takeover.
        if self.snapshot_started() {
            self.snapshot_cancel();
        }
        let idx = self.session_for_app(App::Mmi).ok_or(MenuError::NoSession)?;
        ms_log::log!("CA {}: closing the CAM menu on request", self.id);
        self.write_apdu(idx, TAG_CLOSE_MMI, &[MMI_CLOSE_MMI_CMD_ID_IMMEDIATE]);
        self.end_menu();
        Ok(())
    }

    pub(super) fn end_menu(&mut self) {
        self.menu_request_ms = -1;
        self.mmi_hold_ms = -1;
        self.mmi_page = None;
        if let Some(snap) = self.mmi_snapshot.as_mut() {
            snap.open = false;
        }
    }

    /// An idle request or held page gets choice 0 (when a page waits) and a close.
    fn menu_idle_timeout(&mut self, now: i64) {
        let since = if self.menu_request_ms >= 0 {
            self.menu_request_ms
        } else {
            self.mmi_hold_ms
        };
        if since < 0 || now - since < MENU_IDLE_MS {
            return;
        }
        ms_log::log!(
            "CA {}: CAM menu idle for {} ms, answering 0 and closing",
            self.id,
            now - since
        );
        if let Some(idx) = self.session_for_app(App::Mmi) {
            if self.mmi_page.is_some() {
                self.write_apdu(idx, TAG_MENU_ANSWER, &[0x00]);
            }
            self.write_apdu(idx, TAG_CLOSE_MMI, &[MMI_CLOSE_MMI_CMD_ID_IMMEDIATE]);
        }
        self.end_menu();
    }

    /// `ca_cmd_watchdog`: resets a CAM that leaves a command or its initialization hanging.
    pub fn cmd_watchdog(&mut self, now: i64) {
        if self.pending_since < 0 || now - self.pending_since < CA_CMD_TIMEOUT_MS {
            return;
        }
        if self.pending_tag != 0 {
            ms_log::log!(
                "CA {}: command {:06X} unanswered after {} ms, resetting",
                self.id,
                self.pending_tag,
                now - self.pending_since
            );
        } else if self.state != CaState::Initialized {
            ms_log::log!(
                "CA {}: initialization stalled after {} ms, resetting",
                self.id,
                now - self.pending_since
            );
        } else {
            return;
        }
        self.clear_pending();
        self.pending_since = -1;
        self.request_close();
    }

    /// CI+ recovery: a CAM that sent an MMI message and then stopped delivering
    /// keys is wedged; reset it. No C++ equivalent, disabled unless configured.
    pub fn mmi_recovery_watchdog(&mut self, now: i64) {
        if self.mmi_error_since < 0 {
            return;
        }
        if self.last_key_ms > self.mmi_error_since {
            self.mmi_error_since = -1;
            return;
        }
        if now - self.mmi_error_since < self.recovery_timeout_ms {
            return;
        }
        ms_log::log!(
            "CA {}: no CI+ key {} ms after a CAM MMI message, resetting the CAM (CI+ recovery)",
            self.id,
            now - self.mmi_error_since
        );
        self.report_state("mmi_recovery");
        self.mmi_error_since = -1;
        self.request_close();
    }

    /// Arms the scrambled-output watchdog on an MMI message (`--cam-recovery`), only
    /// after a clean window; a repeat keeps the first anchor. No C++ equivalent.
    pub fn note_cam_recovery_mmi(&mut self) {
        if self.cam_recovery_timeout_ms > 0 && self.cam_recovery_since < 0 && self.cam_recovery_ok {
            self.cam_recovery_since = self.now();
        }
    }

    /// Zap guard: a CAPMT change (a service joins or leaves) clears the arming
    /// state, so only a clean window that starts after it arms the watchdog again.
    pub fn cam_recovery_pmts_changed(&mut self) {
        if !self.cam_recovery_zap_guard {
            return;
        }
        self.cam_recovery_ok = false;
        self.cam_recovery_since = -1;
        self.cam_recovery_stuck_since = -1;
        self.cam_recovery_changed = self.now();
    }

    /// Judges one window without a sequence tag (unit tests).
    pub fn cam_recovery_window(
        &mut self,
        window_ms: i64,
        scrambled: u64,
        clear: u64,
        active: bool,
    ) {
        self.cam_recovery_window_seq(0, window_ms, scrambled, clear, active);
    }

    /// Judges one window (`seq` tags any MMI CAPMT re-send for `cam_stuck`).
    pub fn cam_recovery_window_seq(
        &mut self,
        seq: u64,
        window_ms: i64,
        scrambled: u64,
        clear: u64,
        active: bool,
    ) {
        if self.cam_recovery_timeout_ms <= 0 {
            return;
        }
        if !active {
            self.cam_recovery_since = -1;
            self.cam_recovery_stuck_since = -1;
            return;
        }
        let now = self.now();
        let start = now - window_ms;
        let total = scrambled + clear;
        let stuck =
            scrambled >= CAM_RECOVERY_MIN_PKTS && scrambled * 100 >= total * CAM_RECOVERY_SHARE;
        let clean = clear >= CAM_RECOVERY_MIN_PKTS && scrambled * 100 < total * CAM_RECOVERY_SHARE;
        let judged =
            self.cam_recovery_since >= 0 && start >= self.cam_recovery_since + CAM_RECOVERY_LAG_MS;
        if clean {
            self.cam_stuck_episode_since = -1;
            self.cam_stuck_episode_alerted = false;
            self.cam_single_stuck_episode_alerted = false;
            self.latched_regression = None;
            self.maybe_decay_cam_reset_backoff(start, now);
            // A window that starts before the last CAPMT change does not re-arm.
            let after_change = self.cam_recovery_changed < 0
                || start >= self.cam_recovery_changed + CAM_RECOVERY_LAG_MS;
            self.cam_recovery_ok |= after_change;
            self.cam_recovery_stuck_since = -1;
            if judged {
                self.cam_recovery_since = -1;
            }
            return;
        }
        if !stuck {
            // Neutral: too few packets to call it stuck, so it ends the run.
            self.cam_recovery_stuck_since = -1;
            return;
        }
        // A stuck window clears the guard: no re-arm until a clean window.
        self.cam_recovery_ok = false;
        if !judged {
            return;
        }
        if self.cam_recovery_stuck_since < 0 {
            self.cam_recovery_stuck_since = start;
        }
        let run = now - self.cam_recovery_stuck_since;
        if run < self.cam_recovery_timeout_ms {
            return;
        }
        if self.cam_recovery_last >= 0 && now - self.cam_recovery_last < CAM_RECOVERY_MIN_GAP_MS {
            ms_log::log!(
                "CA {}: {} of {} packets still scrambled, not re-sending: the last CAM recovery was less than 10 minutes ago",
                self.id,
                scrambled,
                total
            );
            self.cam_recovery_since = -1;
            self.cam_recovery_stuck_since = -1;
            return;
        }
        ms_log::log!(
            "CA {}: {} of {} packets still scrambled for {} ms after a CAM MMI message, re-sending the CAPMTs (CAM recovery)",
            self.id,
            scrambled,
            total,
            run
        );
        self.cam_recovery_last = now;
        self.report_state("cam_recovery");
        self.cam_recovery_since = -1;
        self.cam_recovery_stuck_since = -1;
        self.cam_recovery_due = true;
        self.latched_regression = None;
        for svc in self.cam_recovery_services.values_mut() {
            svc.last_tier1_at = now;
            svc.last_tier1_seq = seq;
            svc.last_tier1_kind = "mmi";
            svc.post_windows = 0;
            svc.stuck_post_windows = 0;
            svc.cold_post_tier1_windows = 0;
        }
    }

    /// Records the exact timestamp when `(pmt_id, generation)` joined the CAM's CAPMT.
    pub fn note_capmt_added(&mut self, pmt_id: usize, generation: u64) {
        let now = self.now();
        self.capmt_joined.entry((pmt_id, generation)).or_insert(now);
    }

    /// Drops stored CAPMT join timestamps for a released `pmt_id`.
    pub fn note_capmt_removed(&mut self, pmt_id: usize) {
        self.capmt_joined.retain(|&(id, _), _| id != pmt_id);
    }

    fn record_known_good(&mut self, tp: TransponderKey, sid: u16, now: i64) {
        self.known_good.retain(|&(entry_tp, entry_sid, seen_at)| {
            now.saturating_sub(seen_at) <= KNOWN_GOOD_TTL_MS
                && !(entry_sid == sid && entry_tp.same_transponder(tp))
        });
        if self.known_good.len() >= MAX_KNOWN_GOOD {
            self.known_good.pop_front();
        }
        self.known_good.push_back((tp, sid, now));
    }

    fn is_known_good(&self, tp: TransponderKey, sid: u16, now: i64) -> bool {
        self.known_good
            .iter()
            .any(|&(entry_tp, entry_sid, seen_at)| {
                entry_sid == sid
                    && now.saturating_sub(seen_at) <= KNOWN_GOOD_TTL_MS
                    && entry_tp.same_transponder(tp)
            })
    }

    /// Whether `--cam-recovery` fired since the last call; the worker then re-sends the CAPMTs.
    pub fn take_cam_recovery(&mut self) -> bool {
        std::mem::take(&mut self.cam_recovery_due)
    }

    /// Syncs the per-service map with the CAPMT's `(pmt_id, sid, generation)`
    /// triples; an inactive CAM restarts every join time.
    pub fn cam_recovery_sync_services(&mut self, services: &[(usize, u16, u64)], active: bool) {
        let now = self.now();
        let mut counts = BTreeMap::new();
        for &(_, sid, _) in services {
            *counts.entry(sid).or_insert(0usize) += 1;
        }
        let duplicated: BTreeSet<u16> = counts
            .into_iter()
            .filter(|&(_, n)| n > 1)
            .map(|(sid, _)| sid)
            .collect();
        for &sid in &duplicated {
            self.cam_recovery_services.remove(&sid);
            if self.cam_recovery_duplicates.insert(sid) {
                ms_log::log!(
                    "CA {}: SID {} is on more than one PMT, no silent recovery for it",
                    self.id,
                    sid
                );
            }
        }
        self.cam_recovery_duplicates
            .retain(|sid| duplicated.contains(sid));
        self.cam_recovery_services.retain(|sid, _| {
            !duplicated.contains(sid) && services.iter().any(|&(_, s, _)| s == *sid)
        });
        self.capmt_joined.retain(|&(id, generation), _| {
            services.iter().any(|&(p, _, g)| p == id && g == generation)
        });
        for &(pmt_id, sid, generation) in services {
            if duplicated.contains(&sid) {
                continue;
            }
            if self
                .cam_recovery_services
                .get(&sid)
                .is_none_or(|run| run.pmt_id != pmt_id || run.generation != generation)
            {
                let capmt_joined = self
                    .capmt_joined
                    .get(&(pmt_id, generation))
                    .copied()
                    .unwrap_or(now);
                self.cam_recovery_services.insert(
                    sid,
                    ServiceRun {
                        pmt_id,
                        generation,
                        joined: now,
                        capmt_joined,
                        stuck_since: -1,
                        used: false,
                        warned: false,
                        tp_key: None,
                        ever_clean: false,
                        regressed_at: -1,
                        regressed_seq: 0,
                        last_stuck_at: -1,
                        last_tier1_at: -1,
                        last_tier1_seq: 0,
                        last_tier1_kind: "none",
                        post_windows: 0,
                        stuck_post_windows: 0,
                        post_join_stuck_windows: 0,
                        cold_post_tier1_windows: 0,
                        saw_in_join_window: false,
                        pre_wedge_non_clean: false,
                        latest_stuck: false,
                        latest_clean_100: false,
                    },
                );
            }
        }
        if self.state != CaState::Initialized {
            self.latched_regression = None;
            self.cam_single_stuck_episode_alerted = false;
        }
        if !active {
            self.capmt_joined.clear();
        }
        self.cam_stuck_batch_clean = false;
        for run in self.cam_recovery_services.values_mut() {
            run.latest_stuck = false;
            run.latest_clean_100 = false;
            if !active {
                run.joined = now;
                run.capmt_joined = now;
                run.stuck_since = -1;
                run.used = false;
                run.warned = false;
                run.ever_clean = false;
                run.regressed_at = -1;
                run.regressed_seq = 0;
                run.last_stuck_at = -1;
                run.last_tier1_at = -1;
                run.last_tier1_seq = 0;
                run.last_tier1_kind = "none";
                run.post_windows = 0;
                run.stuck_post_windows = 0;
                run.post_join_stuck_windows = 0;
                run.cold_post_tier1_windows = 0;
                run.saw_in_join_window = false;
                run.pre_wedge_non_clean = false;
            }
        }
    }

    /// Judges one service's window without sequence or transponder key (unit tests).
    pub fn cam_recovery_service_window(
        &mut self,
        sid: u16,
        window_ms: i64,
        scrambled: u64,
        clear: u64,
    ) {
        self.cam_recovery_service_window_seq(
            0,
            window_ms,
            ServiceWindow::unkeyed(sid, scrambled, clear),
        );
    }

    /// Judges one service's window by its ES pids and updates `cam_stuck` confirmation state.
    pub fn cam_recovery_service_window_seq(
        &mut self,
        seq: u64,
        window_ms: i64,
        window: ServiceWindow,
    ) {
        if self.cam_recovery_timeout_ms <= 0 {
            for run in self.cam_recovery_services.values_mut() {
                run.stuck_since = -1;
            }
            return;
        }
        let ServiceWindow {
            sid,
            tp_key,
            scrambled,
            clear,
            input_healthy,
        } = window;
        let total = scrambled + clear;
        let clean_1000 = clear >= SERVICE_CLEAN_MIN_PKTS
            && scrambled * 100 < total * SERVICE_CLEAN_MAX_SCRAMBLED_PCT;
        let clean_100 = clear >= VETO_CLEAN_MIN_PKTS
            && scrambled * 100 < total * SERVICE_CLEAN_MAX_SCRAMBLED_PCT;
        let stuck =
            scrambled >= CAM_RECOVERY_MIN_PKTS && scrambled * 100 >= total * CAM_RECOVERY_SHARE;
        let stuck_healthy = stuck && input_healthy;
        if clean_100
            && (self.cam_recovery_services.contains_key(&sid)
                || self.cam_recovery_duplicates.contains(&sid))
        {
            self.cam_stuck_batch_clean = true;
        }
        let now = self.now();
        let start = now - window_ms;
        let slot_id = self.id;
        let timeout = self.cam_recovery_timeout_ms.max(SILENT_MIN_RUN_MS);
        let Some(joined) = self.cam_recovery_services.get(&sid).map(|run| run.joined) else {
            return;
        };
        let in_join = start >= joined;
        let clean_in_join = clean_1000 && in_join;
        if clean_in_join {
            self.maybe_decay_cam_reset_backoff(start, now);
            if let Some(tp) = tp_key {
                self.record_known_good(tp, sid, now);
            }
        }
        let Some(run) = self.cam_recovery_services.get_mut(&sid) else {
            return;
        };
        run.tp_key = tp_key;
        run.latest_clean_100 = clean_100;
        run.latest_stuck = stuck_healthy;
        if in_join {
            run.saw_in_join_window = true;
        }
        if clean_in_join {
            run.ever_clean = true;
            run.pre_wedge_non_clean = false;
            run.regressed_at = -1;
            run.regressed_seq = 0;
            run.last_stuck_at = -1;
            run.post_windows = 0;
            run.stuck_post_windows = 0;
            run.post_join_stuck_windows = 0;
            run.cold_post_tier1_windows = 0;
        } else if stuck_healthy {
            run.last_stuck_at = now;
            if run.ever_clean && run.regressed_at < 0 {
                run.regressed_at = start;
                run.regressed_seq = seq;
                run.post_windows = 0;
                run.stuck_post_windows = 0;
            }
            if in_join && start >= run.capmt_joined + CAM_RECOVERY_LAG_MS {
                run.post_join_stuck_windows = run.post_join_stuck_windows.saturating_add(1);
            }
        }
        let mut silent_pmt = None;
        if start >= run.joined + CAM_RECOVERY_LAG_MS {
            if !stuck {
                run.stuck_since = -1;
            } else {
                if run.stuck_since < 0 {
                    run.stuck_since = start;
                }
                let run_ms = now - run.stuck_since;
                if run_ms >= timeout {
                    let pmt_id = run.pmt_id;
                    if run.used {
                        if !run.warned {
                            ms_log::log!(
                                "CA {}: PMT {} ES packets still scrambled; its CAPMT was already re-sent once",
                                slot_id,
                                pmt_id
                            );
                            run.warned = true;
                        }
                    } else {
                        run.used = true;
                        run.last_tier1_at = now;
                        run.last_tier1_seq = seq;
                        run.last_tier1_kind = "rejoin";
                        run.post_windows = 0;
                        run.stuck_post_windows = 0;
                        run.cold_post_tier1_windows = 0;
                        ms_log::log!(
                            "CA {}: PMT {} {} of {} ES packets still scrambled for {} ms with no CAM message, re-sending its CAPMT (CAM recovery)",
                            slot_id,
                            pmt_id,
                            scrambled,
                            total,
                            run_ms
                        );
                        silent_pmt = Some(pmt_id);
                    }
                }
            }
        }
        if !clean_in_join && input_healthy {
            if run.regressed_at >= 0 {
                let anchor_seq = run.regressed_seq.max(run.last_tier1_seq);
                if seq > anchor_seq {
                    run.post_windows = run.post_windows.saturating_add(1);
                    if stuck_healthy {
                        run.stuck_post_windows = run.stuck_post_windows.saturating_add(1);
                    }
                }
            } else if !run.ever_clean
                && run.used
                && run.last_tier1_seq > 0
                && seq > run.last_tier1_seq
                && stuck_healthy
            {
                run.cold_post_tier1_windows = run.cold_post_tier1_windows.saturating_add(1);
            }
        }
        if let Some(pmt_id) = silent_pmt {
            self.silent_due.push(pmt_id);
            self.report_state("cam_recovery");
        }
    }

    /// Checks `cam_stuck` and `cam_single_stuck` conditions after an active `ServiceWindows` batch.
    pub fn cam_recovery_check_stuck(&mut self) {
        if self.cam_recovery_timeout_ms <= 0 || self.state != CaState::Initialized {
            return;
        }
        let now = self.now();
        if self.cam_stuck_episode_since >= 0
            && now - self.cam_stuck_episode_since >= CAM_STUCK_EPISODE_MS
        {
            self.cam_stuck_episode_since = -1;
            self.cam_stuck_episode_alerted = false;
        }
        if self
            .latched_regression
            .is_some_and(|l| now - l.last_stuck_at > CAM_STUCK_LATCH_TTL_MS)
        {
            self.latched_regression = None;
        }
        let batch_clean = self.cam_stuck_batch_clean
            || self
                .cam_recovery_services
                .values()
                .any(|run| run.latest_clean_100);
        if batch_clean {
            self.latched_regression = None;
            self.cam_single_stuck_episode_alerted = false;
            for run in self.cam_recovery_services.values_mut() {
                if !run.ever_clean && run.saw_in_join_window {
                    run.pre_wedge_non_clean = true;
                }
            }
            return;
        }
        if self.ready_since < 0 || now - self.ready_since < CAM_STUCK_READY_MIN_MS {
            return;
        }
        let mut open_anchors: Vec<(LatchedRegression, u32)> = Vec::new();
        for (&sid, run) in &self.cam_recovery_services {
            let Some(tp) = run.tp_key else {
                continue;
            };
            if !run.ever_clean
                || run.regressed_at < 0
                || run.last_stuck_at < 0
                || now - run.last_stuck_at > CAM_STUCK_LATCH_TTL_MS
            {
                continue;
            }
            let tier1_done =
                run.used || (run.regressed_seq > 0 && run.last_tier1_seq >= run.regressed_seq);
            if !tier1_done || run.post_windows < CAM_STUCK_POST_WINDOWS || !run.latest_stuck {
                continue;
            }
            open_anchors.push((
                LatchedRegression {
                    pmt_id: run.pmt_id,
                    sid,
                    tp,
                    regressed_at: run.regressed_at,
                    regressed_seq: run.regressed_seq,
                    last_stuck_at: run.last_stuck_at,
                    last_tier1_at: run.last_tier1_at,
                    last_tier1_seq: run.last_tier1_seq,
                    last_tier1_kind: run.last_tier1_kind,
                },
                run.stuck_post_windows,
            ));
        }
        if let Some((freshest, _)) = open_anchors.iter().max_by_key(|(a, _)| a.last_stuck_at) {
            self.latched_regression = Some(*freshest);
        }
        let mut anchors: Vec<(LatchedRegression, bool)> =
            open_anchors.iter().map(|&(a, _)| (a, false)).collect();
        if let Some(latched) = self.latched_regression {
            let still_present = self.cam_recovery_services.iter().any(|(&sid, run)| {
                sid == latched.sid || run.tp_key.is_some_and(|tp| tp.same_transponder(latched.tp))
            });
            if !still_present {
                anchors.push((latched, true));
            }
        }

        let mut detail_entries: Vec<(u8, u16, String)> = Vec::new();
        let mut matched_anchor_tps: Vec<TransponderKey> = Vec::new();
        for &(anchor, is_latched) in &anchors {
            let mut anchor_corroborated = false;
            for (&sid, run) in &self.cam_recovery_services {
                let Some(tp) = run.tp_key else {
                    continue;
                };
                if tp.same_transponder(anchor.tp) || !run.latest_stuck {
                    continue;
                }
                let tier1_done =
                    run.used || (run.regressed_seq > 0 && run.last_tier1_seq >= run.regressed_seq);
                let co_regressed = run.ever_clean
                    && run.regressed_at >= 0
                    && run.last_stuck_at >= 0
                    && now - run.last_stuck_at <= CAM_STUCK_LATCH_TTL_MS
                    && tier1_done
                    && run.post_windows >= CAM_STUCK_POST_WINDOWS;
                let known_good_probe = !run.ever_clean
                    && !run.pre_wedge_non_clean
                    && self.is_known_good(tp, sid, now)
                    && run.post_join_stuck_windows >= 1;
                let cold_tier1_probe = !run.ever_clean
                    && !run.pre_wedge_non_clean
                    && run.used
                    && run.last_tier1_at >= anchor.regressed_at
                    && run.cold_post_tier1_windows >= 1;
                if !co_regressed && !known_good_probe && !cold_tier1_probe {
                    continue;
                }
                anchor_corroborated = true;
                if !co_regressed && !detail_entries.iter().any(|&(k, s, _)| k == 1 && s == sid) {
                    let joined_s = now.saturating_sub(run.joined) / 1000;
                    let text = if known_good_probe {
                        format!(
                            "PMT {} sid 0x{:04x} ({}) probe=known_good(joined={}s_ago,stuck_win={})",
                            run.pmt_id, sid, tp, joined_s, run.post_join_stuck_windows
                        )
                    } else {
                        let tier1_s = now.saturating_sub(run.last_tier1_at) / 1000;
                        format!(
                            "PMT {} sid 0x{:04x} ({}) probe=cold_tier1(joined={}s_ago,tier1=rejoin({}s_ago,seq={}),post_win={})",
                            run.pmt_id,
                            sid,
                            tp,
                            joined_s,
                            tier1_s,
                            run.last_tier1_seq,
                            run.cold_post_tier1_windows
                        )
                    };
                    detail_entries.push((1, sid, text));
                }
            }
            if anchor_corroborated {
                matched_anchor_tps.push(anchor.tp);
                let kind_rank = u8::from(is_latched) * 2;
                if !detail_entries
                    .iter()
                    .any(|&(k, s, _)| k == kind_rank && s == anchor.sid)
                {
                    detail_entries.push((
                        kind_rank,
                        anchor.sid,
                        format_anchor_detail(&anchor, is_latched, now),
                    ));
                }
            }
        }
        if !matched_anchor_tps.is_empty() {
            detail_entries.sort_by_key(|&(rank, sid, _)| (rank, sid));
            if self.cam_stuck_episode_since < 0 {
                self.cam_stuck_episode_since = now;
                self.cam_stuck_episode_alerted = false;
            }
            if self.cam_stuck_episode_alerted {
                return;
            }
            self.cam_stuck_episode_alerted = true;
            self.cam_single_stuck_episode_alerted = true;
            let detail = detail_entries
                .into_iter()
                .map(|(_, _, text)| text)
                .collect::<Vec<_>>()
                .join(", ");
            if self.cam_stuck_last_alert_ms >= 0
                && now - self.cam_stuck_last_alert_ms < CAM_STUCK_HOLD_MS
            {
                ms_log::log!(
                    "CA {}: cam_stuck held ({}s since last alert): [{}]",
                    self.id,
                    now.saturating_sub(self.cam_stuck_last_alert_ms) / 1000,
                    detail
                );
                return;
            }
            self.cam_stuck_last_alert_ms = now;
            ms_log::log!(
                "CA {}: cam_stuck: [{}]; manual CAM reset may be needed",
                self.id,
                detail
            );
            self.report_state("cam_stuck");
            self.maybe_cam_recovery_reset("cam_stuck", &detail, now);
            return;
        }

        if self.cam_stuck_episode_alerted || self.cam_single_stuck_episode_alerted {
            return;
        }
        let single: Vec<String> = open_anchors
            .iter()
            .filter(|&&(_, stuck_post)| stuck_post >= CAM_SINGLE_STUCK_POST_WINDOWS)
            .map(|(anchor, _)| format_anchor_detail(anchor, false, now))
            .collect();
        if single.is_empty() {
            return;
        }
        self.cam_single_stuck_episode_alerted = true;
        let detail = single.join(", ");
        if self.cam_single_stuck_last_alert_ms >= 0
            && now - self.cam_single_stuck_last_alert_ms < CAM_STUCK_HOLD_MS
        {
            ms_log::log!(
                "CA {}: cam_single_stuck held ({}s since last alert): [{}]",
                self.id,
                now.saturating_sub(self.cam_single_stuck_last_alert_ms) / 1000,
                detail
            );
            return;
        }
        self.cam_single_stuck_last_alert_ms = now;
        ms_log::log!(
            "CA {}: cam_single_stuck: [{}]; single transponder stuck with healthy input",
            self.id,
            detail
        );
        self.report_state("cam_single_stuck");
        self.maybe_cam_recovery_reset("cam_single_stuck", &detail, now);
    }

    /// Current exponential backoff cooldown (ms) for Step 3 `--cam-recovery-reset`.
    pub fn cam_reset_cooldown_ms(&self) -> i64 {
        if self.cam_reset_backoff_level == 0 {
            return 0;
        }
        let shift = (self.cam_reset_backoff_level - 1).min(CAM_RESET_MAX_SHIFT);
        (CAM_RESET_BASE_COOLDOWN_MS << shift).min(CAM_RESET_MAX_COOLDOWN_MS)
    }

    fn maybe_decay_cam_reset_backoff(&mut self, start: i64, now: i64) {
        if self.cam_reset_backoff_level == 0 || self.cam_reset_last_ms < 0 {
            return;
        }
        if self.ready_since < 0 || start < self.ready_since + CAM_RECOVERY_LAG_MS {
            return;
        }
        let decay_ms = self.cam_reset_cooldown_ms().saturating_mul(2);
        if now - self.cam_reset_last_ms >= decay_ms {
            self.cam_reset_backoff_level = 0;
        }
    }

    fn maybe_cam_recovery_reset(&mut self, reason: &str, detail: &str, now: i64) {
        if !self.cam_recovery_reset {
            return;
        }
        let cooldown = self.cam_reset_cooldown_ms();
        if self.cam_reset_last_ms >= 0 && now - self.cam_reset_last_ms < cooldown {
            ms_log::log!(
                "CA {}: cam_recovery_reset held ({}s/{}s backoff_level={}, reason={}): [{}]",
                self.id,
                now.saturating_sub(self.cam_reset_last_ms) / 1000,
                cooldown / 1000,
                self.cam_reset_backoff_level,
                reason,
                detail
            );
            return;
        }
        self.cam_reset_last_ms = now;
        self.cam_reset_backoff_level = self
            .cam_reset_backoff_level
            .saturating_add(1)
            .min(CAM_RESET_MAX_SHIFT + 1);
        let next_cooldown_s = self.cam_reset_cooldown_ms() / 1000;
        ms_log::log!(
            "CA {}: cam_recovery_reset (reason={}, backoff_level={}, next_cooldown={}s): [{}]; requesting single-slot CA_RESET",
            self.id,
            reason,
            self.cam_reset_backoff_level,
            next_cooldown_s,
            detail
        );
        self.report_state("cam_recovery_reset");
        self.request_close();
    }

    /// The CAPMT pmt ids queued by the silent path since the last call.
    pub fn take_silent_recovery(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.silent_due)
    }
}

fn format_anchor_detail(q: &LatchedRegression, is_latched: bool, now: i64) -> String {
    let regressed_s = now.saturating_sub(q.regressed_at) / 1000;
    let kind = if q.regressed_seq > 0 && q.last_tier1_seq >= q.regressed_seq {
        q.last_tier1_kind
    } else {
        "used"
    };
    let tier1 = if q.last_tier1_at >= 0 {
        let tier1_s = now.saturating_sub(q.last_tier1_at) / 1000;
        format!("{}({}s_ago,seq={})", kind, tier1_s, q.last_tier1_seq)
    } else {
        format!("{}(seq={})", kind, q.last_tier1_seq)
    };
    if is_latched {
        let stuck_s = now.saturating_sub(q.last_stuck_at) / 1000;
        format!(
            "PMT {} sid 0x{:04x} ({}) latched regressed={}s_ago last_stuck={}s_ago tier1={}",
            q.pmt_id, q.sid, q.tp, regressed_s, stuck_s, tier1
        )
    } else {
        format!(
            "PMT {} sid 0x{:04x} ({}) regressed={}s_ago tier1={}",
            q.pmt_id, q.sid, q.tp, regressed_s, tier1
        )
    }
}

/// `--cam-recovery` per-window thresholds: stuck is at least CAM_RECOVERY_MIN_PKTS
/// scrambled at CAM_RECOVERY_SHARE percent or more; clean is the reverse. No C++ equivalent.
pub const CAM_RECOVERY_MIN_PKTS: u64 = 1000;
pub const CAM_RECOVERY_SHARE: u64 = 90;
/// Maximum host continuity-error delta in one 10 s window that still counts as healthy RF input.
pub const CAM_STUCK_MAX_CC_DELTA: u64 = 50;
const SERVICE_CLEAN_MIN_PKTS: u64 = 1000;
const VETO_CLEAN_MIN_PKTS: u64 = 100;
const SERVICE_CLEAN_MAX_SCRAMBLED_PCT: u64 = 10;
const CAM_STUCK_POST_WINDOWS: u32 = 3;
const CAM_SINGLE_STUCK_POST_WINDOWS: u32 = 18;
const CAM_STUCK_READY_MIN_MS: i64 = 5 * 60_000;
const CAM_STUCK_LATCH_TTL_MS: i64 = 60 * 60_000;
const CAM_STUCK_EPISODE_MS: i64 = 15 * 60_000;
const CAM_STUCK_HOLD_MS: i64 = 30 * 60_000;
const KNOWN_GOOD_TTL_MS: i64 = 24 * 60 * 60_000;
const MAX_KNOWN_GOOD: usize = 512;
/// Minimum time between two recoveries of one slot (ms), against a recovery loop.
pub const CAM_RECOVERY_MIN_GAP_MS: i64 = 600_000;
/// Stats reach the watchdog up to two STATS_MS late, so a window must start this long after the anchor.
pub const CAM_RECOVERY_LAG_MS: i64 = 2_000;
/// The silent per-service path needs at least this long a stuck run (ms).
pub const SILENT_MIN_RUN_MS: i64 = 30_000;
/// Base and maximum cooldowns (ms) for opt-in Step 3 `--cam-recovery-reset` (30m -> 1h -> 2h -> 4h).
pub const CAM_RESET_BASE_COOLDOWN_MS: i64 = 30 * 60_000;
pub const CAM_RESET_MAX_COOLDOWN_MS: i64 = 4 * 60 * 60_000;
const CAM_RESET_MAX_SHIFT: u32 = 3;

fn apdu_chain_len(mut data: &[u8]) -> usize {
    let total = data.len();
    while data.len() >= 4 && data[0] == 0x9F {
        let Some((len, llen)) = decode_len(&data[3..]) else {
            break;
        };
        let Some(rest) = data.get(3 + llen + len..) else {
            break;
        };
        data = rest;
    }
    total - data.len()
}

/// Hook the CAM transport (dvbca) uses to hand CA_PMT bodies to this CAM.
pub trait CaPmtSink {
    /// A CA support session is open (`find_session_for_resource`).
    fn has_ca_session(&self) -> bool;
    /// Writes one CA_PMT APDU body; false when there is no session or the write failed.
    fn send_ca_pmt(&mut self, body: &[u8]) -> bool;
}

impl CaPmtSink for CaDevice {
    fn has_ca_session(&self) -> bool {
        self.find_session_for_resource(EN50221_APP_CA_RESOURCEID)
            .is_some()
    }

    fn send_ca_pmt(&mut self, body: &[u8]) -> bool {
        match self.find_session_for_resource(EN50221_APP_CA_RESOURCEID) {
            Some(idx) => self.write_apdu(idx, TAG_CA_PMT, body),
            None => false,
        }
    }
}
