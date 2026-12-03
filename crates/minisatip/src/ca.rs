//! CA wiring on the control thread (`pmt_process_stream`): sections feed the PMT
//! tables, which offer services to the CA drivers; CWs go to the data planes.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use ms_ca::{CaEvent, CaService, CwAlgo, FilterId, TablesResult};
use ms_ca_drivers::descramble::{
    AdapterPid, CipherRegistry, DescramblerCommand, DescramblerStage, DescramblerStats, StageConfig,
};
use ms_ca_drivers::dvbapi::transport::{self, Stream};
use ms_ca_drivers::dvbapi::{DvbapiClient, DvbapiConfig, PmtStatus, PollAction};
use ms_ca_drivers::en50221::AdapterInfo;
use ms_config::{CaBalance, DropEncrypted, Options};

use crate::ddci::{DdciCapture, DdciHub, DdciSink, DdciStage};
use crate::dvbca::{DeviceView, Dvbca, DvbcaSettings, DvbcaSink, Notice, PendingOffers};
use ms_ca_drivers::ddci::{CamBalancePolicy, CamInfo, DDCI_SID};
use ms_net::dataplane::{AdapterHandle, Command};
use ms_net::web::{CaDeviceState, KeyChannel, KeyState, MmiState};
use ms_sched::ca_policy::{CaPolicyConfig, PolicySink};
use ms_sched::pmt::{
    CaSink, FILTER_ADD_REMOVE, FILTER_CRC, FILTER_EMM, FILTER_REVERSE, FilterTarget, PmtState,
};
use ms_sched::{AdapterType, MAX_ADAPTERS, PidState, Scheduler};
use ms_ts::{EmmAssembler, SectionAssembler, TsStage, crc32_mpeg2};
use ms_tuner::PidSet;
use std::collections::BTreeSet;

/// `DEFAULT_LOG` of the `pmt.cpp` sites ported in this module.
const DEFAULT_LOG: u32 = ms_log::LOG_PMT;

/// `connect_dvbapi` runs from a 1 s timer (dvbapi.cpp).
const DVBAPI_POLL_MS: i64 = 1000;
/// `dvbapi_ts` runs the watchdog at most every 100 ms per adapter.
const WATCHDOG_MS: i64 = 100;
/// How often every descrambler is asked for its statistics (`ad_decerr`).
const STATS_MS: i64 = 1000;
/// Period of the decrypt windows: the `ci_decrypt` diagnostics and the `--cam-recovery` counts.
const DECRYPT_WINDOW_MS: i64 = 10_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const DVBAPI_CONNECT_DEADLINE: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_millis(200);
/// Cap on queued non-blocking DVBAPI writes before tearing down the socket.
const DVBAPI_MAX_TX_BUF: usize = 256 * 1024;
/// PID that requests the whole transport stream.
const PID_ALL: i32 = 8192;

/// Last synced service state pushed to an adapter's descrambler.
struct AdapterService {
    generation: u64,
    start_count: u64,
    pids: Vec<u16>,
    name: String,
}

/// CA state of one adapter as last pushed to its data plane.
struct AdapterCa {
    descrambler: Sender<DescramblerCommand>,
    services: BTreeMap<usize, AdapterService>,
    ca_active: bool,
    pids_all: bool,
    stats: DescramblerStats,
    pending_stats: Option<(Receiver<DescramblerStats>, BTreeMap<usize, u64>)>,
    /// PMT generations the current `stats` reply was requested for.
    stats_generations: BTreeMap<usize, u64>,
    /// Pid table last sent to the descrambler (pid, active, claiming PMT).
    pid_table: Vec<AdapterPid>,
}

/// Owns every CA driver and the section routing of all adapters.
pub struct CaRuntime {
    origin: Instant,
    stage_config: StageConfig,
    adapters: BTreeMap<usize, AdapterCa>,
    /// Section PIDs last sent to each data plane.
    section_pids: BTreeMap<usize, Vec<u16>>,
    router: SectionRouter,
    dvbapi: Option<Dvbapi>,
    dvbca: Option<DvbcaState>,
    ddci: Option<DdciLink>,
    ddci_attached: Rc<Cell<bool>>,
    ci_adapters: Rc<RefCell<BTreeSet<usize>>>,
    dvbca_settings: DvbcaSettings,
    ca_policy: CaPolicyConfig,
    balance_policy: CamBalancePolicy,
    /// `--cam-ecm-trace`: the DDCI hub counts ECM/EMM packets.
    ecm_trace: bool,
    /// `--hw-descrambler`: cipher registry for `(aid, pa, fe)` and the CA id.
    hw: Option<(HwRegistryFactory, i32)>,
    /// Physical adapter and frontend of each DVB adapter.
    hw_nodes: BTreeMap<usize, (i32, i32)>,
    /// PMTs offered to a CA since the last drain (`disable_cw` in `send_pmt_to_ca`).
    offered: Rc<RefCell<Vec<(usize, usize)>>>,
    /// EN 50221 device fields for the status page, by adapter id.
    ca_views: BTreeMap<usize, DeviceView>,
    adapter_timeout_ms: i64,
    adapter_timeouts: BTreeMap<usize, i64>,
    dvbapi_active_until: Option<i64>,
    next_poll: i64,
    next_watchdog: i64,
    next_stats: i64,
    /// Next decrypt window (ms).
    next_decrypt_window: i64,
    /// Cumulative `dec_err` already reported per adapter.
    diag_dec_err: BTreeMap<usize, u64>,
    /// Cumulative `clear_pkts` already reported per adapter.
    diag_clear_pkts: BTreeMap<usize, u64>,
    /// `--ddci-capture`: rolling DDCI TS buffers and the MMI-triggered writer.
    #[cfg(feature = "diag-log")]
    capture: Option<std::sync::Arc<crate::ddci_capture::CaptureTap>>,
    /// Counters of each CI adapter at its last decrypt window (`--cam-recovery`).
    window_base: BTreeMap<usize, WindowBase>,
    /// Per-DDCI-pid totals at the last service window (`--cam-recovery`).
    service_window_base: BTreeMap<(usize, u16), (u64, u64)>,
    /// Per-`(ci_aid, host_aid)` RF/CC snapshot at the last service window.
    host_input_base: BTreeMap<(usize, usize), ms_net::dataplane::InputHealthSnapshot>,
    /// Per-`(ci_aid, host_ad)` DDCI mapped ECM total at the last service window.
    ecm_window_base: BTreeMap<(usize, u16), u64>,
    #[cfg(test)]
    test_input_health: BTreeMap<usize, ms_net::dataplane::InputHealthSnapshot>,
    /// Per-adapter window sequence number shared by `ScrambledWindow` and `ServiceWindows`.
    window_seq: BTreeMap<usize, u64>,
    sync_dirty: bool,
    synced_sched_version: u64,
    synced_ddci_version: usize,
    requested_sched_version: u64,
    synced_handles_mask: u128,
    #[cfg(test)]
    sync_runs: u64,
}

/// Cumulative counters of one CI adapter and when they were read (ms).
#[derive(Clone, Copy, Debug)]
struct WindowBase {
    scrambled: u64,
    clear: u64,
    at: i64,
}

impl CaRuntime {
    /// CA settings from the command line (`-o`, `--send-all-ecm`, `-E`).
    pub fn new(opts: &Options) -> Self {
        let origin = Instant::now();
        let offered = Rc::new(RefCell::new(Vec::new()));
        let cfg = DvbapiConfig::from_options(opts);
        let dvbapi = cfg.is_configured().then(|| Dvbapi::new(cfg));
        #[cfg(feature = "diag-log")]
        let capture = opts
            .ddci_capture
            .as_deref()
            .and_then(|dir| crate::ddci_capture::CaptureTap::new(dir, opts.ddci_capture_max_mb));
        #[allow(unused_mut)]
        let mut dvbca_settings = DvbcaSettings::from_options(opts);
        #[cfg(feature = "diag-log")]
        if let Some(tap) = capture.as_ref() {
            dvbca_settings.set_apdu_sink(tap.apdu_sink());
        }
        let adapter_timeouts = opts
            .adapter_timeouts
            .iter()
            .map(|entry| (usize::from(entry.adapter), i64::from(entry.timeout_ms)))
            .collect();
        let ca_policy = CaPolicyConfig {
            lazy_leave_ms: i64::from(opts.ca_lazy_leave).max(0) * 1000,
            rejoin_debounce_ms: i64::from(opts.ca_rejoin_debounce).max(0),
        };
        let balance_policy = match opts.ca_balance {
            CaBalance::Slots => CamBalancePolicy::Slots,
            CaBalance::Bandwidth => CamBalancePolicy::Bandwidth,
            CaBalance::Pack => CamBalancePolicy::Pack,
        };
        Self {
            #[cfg(feature = "diag-log")]
            capture,
            origin,
            stage_config: StageConfig {
                drop_encrypted: opts.drop_encrypted,
                pids_all_no_dec: opts.pids_all_no_dec != 0,
                report_pid_totals: false,
            },
            adapters: BTreeMap::new(),
            section_pids: BTreeMap::new(),
            router: SectionRouter::default(),
            dvbapi,
            dvbca: None,
            ddci: None,
            ddci_attached: Rc::new(Cell::new(false)),
            ci_adapters: Rc::new(RefCell::new(BTreeSet::new())),
            dvbca_settings,
            ca_policy,
            balance_policy,
            ecm_trace: cfg!(feature = "diag-log") && opts.cam_ecm_trace,
            hw: None,
            hw_nodes: BTreeMap::new(),
            offered,
            ca_views: BTreeMap::new(),
            adapter_timeout_ms: i64::from(opts.adapter_timeout),
            adapter_timeouts,
            dvbapi_active_until: None,
            next_poll: 0,
            next_watchdog: 0,
            next_stats: 0,
            next_decrypt_window: 0,
            diag_dec_err: BTreeMap::new(),
            diag_clear_pkts: BTreeMap::new(),
            window_base: BTreeMap::new(),
            service_window_base: BTreeMap::new(),
            host_input_base: BTreeMap::new(),
            ecm_window_base: BTreeMap::new(),
            #[cfg(test)]
            test_input_health: BTreeMap::new(),
            window_seq: BTreeMap::new(),
            sync_dirty: true,
            synced_sched_version: 0,
            synced_ddci_version: 0,
            requested_sched_version: u64::MAX,
            synced_handles_mask: 0,
            #[cfg(test)]
            sync_runs: 0,
        }
    }

    fn now(&self) -> i64 {
        self.origin.elapsed().as_millis() as i64
    }

    /// Settings for the `Dvbca` worker, with the `--ddci-capture` APDU hook.
    pub fn dvbca_settings(&self) -> DvbcaSettings {
        self.dvbca_settings.clone()
    }

    /// Whether `--ddci-capture` created a tap (tests).
    #[cfg(all(test, feature = "diag-log"))]
    pub(crate) fn capture_enabled(&self) -> bool {
        self.capture.is_some()
    }

    /// A CI device's writer and CAM-output reader, wrapped for `--ddci-capture`.
    #[cfg(feature = "diag-log")]
    pub fn ci_io(
        &self,
        aid: usize,
        writer: Box<dyn ms_ca_drivers::ddci::CiWriter + Send>,
        reader: Box<dyn ms_tuner::Tuner + Send>,
    ) -> (
        Box<dyn ms_ca_drivers::ddci::CiWriter + Send>,
        Box<dyn ms_tuner::Tuner + Send>,
    ) {
        match self.capture.as_ref() {
            Some(tap) => (tap.writer(aid, writer), tap.reader(aid, reader)),
            None => (writer, reader),
        }
    }

    /// Without diag-log the CI devices are used unwrapped.
    #[cfg(not(feature = "diag-log"))]
    pub fn ci_io(
        &self,
        _aid: usize,
        writer: Box<dyn ms_ca_drivers::ddci::CiWriter + Send>,
        reader: Box<dyn ms_tuner::Tuner + Send>,
    ) -> (
        Box<dyn ms_ca_drivers::ddci::CiWriter + Send>,
        Box<dyn ms_tuner::Tuner + Send>,
    ) {
        (writer, reader)
    }

    /// An MMI menu or enquiry in CA `id`: starts a `--ddci-capture` when `id` is a DDCI device.
    #[cfg(feature = "diag-log")]
    fn ddci_mmi_trigger(&self, id: usize, kind: &'static str) {
        let (Some(tap), Some(link)) = (self.capture.as_ref(), self.ddci.as_ref()) else {
            return;
        };
        // The hub lock is released before the tap is touched (hub, then tap, never back).
        let pid_map: Vec<(u16, u16)> = {
            let state = link.hub.lock();
            let Some(device) = state.ddci.devices.get(&id) else {
                return;
            };
            device
                .mapping
                .values()
                .filter(|m| m.rewrite)
                .map(|m| (m.pid, m.ddci_pid as u16))
                .collect()
        };
        tap.trigger(id, kind, pid_map);
    }

    /// The clock the CA sinks use inside scheduler calls (`getTick()`).
    fn set_driver_time(&self, now: i64) {
        if let Some(dvbapi) = self.dvbapi.as_ref() {
            dvbapi.shared.borrow_mut().client.set_time(now);
        }
    }

    /// In-place stages for a new adapter data plane, in C++ order:
    /// `ddci_ts` (via `tables_ca_ts`), then decrypt and null marking.
    pub fn stages(&mut self, aid: usize) -> Vec<Box<dyn TsStage>> {
        let mut stages: Vec<Box<dyn TsStage>> = Vec::new();
        if let Some(link) = self.ddci.as_ref() {
            stages.push(Box::new(DdciStage::new(link.hub.clone(), aid)));
        }
        stages.push(self.descrambler_stage(aid, self.stage_config));
        stages
    }

    /// Registers the adapter's descrambler and returns its stage.
    fn descrambler_stage(&mut self, aid: usize, config: StageConfig) -> Box<dyn TsStage> {
        let registry = match (self.hw.as_ref(), self.hw_nodes.get(&aid)) {
            (Some((factory, _)), Some(&(pa, fe))) => factory(aid, pa, fe),
            _ => CipherRegistry::software(),
        };
        let (sender, stage) = DescramblerStage::new(registry, config, self.origin);
        self.adapters.insert(
            aid,
            AdapterCa {
                descrambler: sender,
                services: BTreeMap::new(),
                ca_active: false,
                pids_all: false,
                stats: DescramblerStats::default(),
                pending_stats: None,
                stats_generations: BTreeMap::new(),
                pid_table: Vec::new(),
            },
        );
        self.sync_dirty = true;
        Box::new(stage)
    }

    /// Registers `hw_ca_op` and the hardware ciphers (`init_hw_descrambler`).
    pub fn attach_hw<D>(&mut self, sched: &mut Scheduler, hw: crate::hw::Hw<D>)
    where
        D: ms_ca_drivers::hw_descrambler::CaDevice + Send + 'static,
    {
        let ca_id = sched.add_ca(Box::new(Offering::new(hw.sink(), &self.offered)));
        for aid in 0..MAX_ADAPTERS {
            sched.init_ca_for_adapter(aid, ca_id);
        }
        self.hw = Some((Box::new(move |aid, pa, fe| hw.registry(aid, pa, fe)), ca_id));
    }

    /// The `/dev/dvb/adapter<pa>/ca<fe>` node of a DVB adapter, before [`Self::stages`].
    pub fn set_hw_node(&mut self, aid: usize, pa: i32, fe: i32) {
        self.hw_nodes.insert(aid, (pa, fe));
    }

    /// Registers the DDCI CA (`ddci_init`); call before spawning tuner adapters.
    pub fn attach_ddci(&mut self, sched: &mut Scheduler, hub: DdciHub) {
        self.ddci_attached.set(true);
        {
            let mut state = hub.lock();
            state.ddci.balance_policy = self.balance_policy;
            if self.ecm_trace {
                state.ddci.table_trace = Some(Default::default());
            }
            self.ci_adapters
                .borrow_mut()
                .extend(state.ddci.devices.keys().copied());
        }
        let offered = Offering::new(DdciSink { hub: hub.clone() }, &self.offered);
        let sink: Box<dyn CaSink> = if self.ca_policy.is_active() {
            Box::new(PolicySink::new(offered, self.ca_policy).with_cross_adapter_evict(true))
        } else {
            Box::new(offered)
        };
        let ca_id = sched.add_ca(sink);
        ms_log::log!("Registered DDCI CA {}", ca_id);
        // ddci_init_dev accepts every adapter.
        for aid in 0..MAX_ADAPTERS {
            sched.init_ca_for_adapter(aid, ca_id);
        }
        self.ddci = Some(DdciLink {
            hub,
            ca_id,
            mirrored: BTreeSet::new(),
            cat_filters: BTreeMap::new(),
        });
        self.sync_dirty = true;
    }

    /// Stages of a DDCI adapter: decrypt, then the device FIFO
    /// (`ddci_read_sec_data` runs `read_dmx` before `fifo_push_force`).
    pub fn ci_stages(&mut self, aid: usize) -> Vec<Box<dyn TsStage>> {
        let Some(hub) = self.ddci.as_ref().map(|link| link.hub.clone()) else {
            return Vec::new();
        };
        // ddci.cpp:1678: DDCI adapters never drop encrypted packets.
        let config = StageConfig {
            drop_encrypted: DropEncrypted::Send,
            report_pid_totals: self.dvbca_settings.cam_recovery_ms > 0,
            ..self.stage_config
        };
        vec![
            self.descrambler_stage(aid, config),
            Box::new(DdciCapture::new(hub, aid)),
        ]
    }

    /// PMT ids whose PIDs were pushed to the adapter's descrambler.
    #[cfg(test)]
    pub(crate) fn descrambler_services(&self, aid: usize) -> Vec<usize> {
        self.adapters
            .get(&aid)
            .map(|ca| ca.services.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Sends changed adapter pid tables to the EN 50221 worker: a multiple-PMT
    /// CAPMT lists only these ES pids (`added_only`, ca.cpp:895).
    fn sync_requested_pids(&mut self, sched: &Scheduler) {
        let ver = sched.sync_version();
        let Some(state) = self.dvbca.as_mut() else {
            return;
        };
        if state.requested.is_some() && self.requested_sched_version == ver {
            return;
        }
        self.requested_sched_version = ver;
        let pids: BTreeSet<(u16, u16)> = (0..MAX_ADAPTERS)
            .filter(|aid| sched.adapter(*aid).is_some())
            .flat_map(|aid| {
                adapter_pid_table(sched, aid)
                    .into_keys()
                    .map(move |pid| (aid as u16, pid))
            })
            .collect();
        if state.requested.as_ref() != Some(&pids) {
            state.dvbca.set_requested_pids(pids.clone());
            state.requested = Some(pids);
        }
    }

    /// Mirrors DDCI's PID subscriptions and CAT filters into the scheduler
    /// (DDCI calls `mark_pid_add`/`add_filter` directly in C++).
    fn sync_ddci(&mut self, sched: &mut Scheduler) -> bool {
        let Some(link) = self.ddci.as_mut() else {
            return true;
        };
        let mut ok = true;
        {
            let mut state = link.hub.lock();
            for (aid, adapter) in state.ddci.adapters.iter_mut() {
                adapter.transponder_id = sched.adapter_transponder_id(usize::from(*aid));
            }
        }
        {
            // The SDT often arrives after the PMT was offered to DDCI: refresh its
            // copies, then name the CI-side PMTs (ddci_update_pmt_name, ddci.cpp:1020).
            let mut guard = link.hub.lock();
            let state = &mut *guard;
            for (dev, device) in &state.ddci.devices {
                for slot in device.pmt.iter().filter(|slot| slot.id >= 0) {
                    let Some(source) = sched.pmt(slot.id) else {
                        continue;
                    };
                    let (sid, sdt) = (source.sid, source.sdt);
                    let (name, provider) = (source.name.clone(), source.provider.clone());
                    if let Some(program) = state.programs.get_mut(slot.id) {
                        if program.name.is_empty() && !name.is_empty() {
                            program.name = name.clone();
                            program.provider = provider.clone();
                        }
                        // ddci_create_sdt reads the live SDT fields (ddci.cpp:741).
                        if sdt.is_some() && program.sdt != sdt {
                            program.sdt = sdt;
                        }
                    }
                    if !name.is_empty()
                        && let Some(id) =
                            sched.name_pmt_for_sid(*dev as i32, sid, slot.id, &name, &provider)
                    {
                        ms_log::log!("DD {}: naming PMT {} (sid {}) {}", dev, id, sid, name);
                    }
                }
            }
        }
        let wanted: BTreeSet<(usize, u16)> = link.hub.ddci_pids().into_iter().collect();
        let mut touched = BTreeSet::new();
        let removed: Vec<(usize, u16)> = link.mirrored.difference(&wanted).copied().collect();
        for (aid, pid) in removed {
            sched.unmark_pid(aid, DDCI_SID, i32::from(pid));
            link.mirrored.remove(&(aid, pid));
            touched.insert(aid);
        }
        let added: Vec<(usize, u16)> = wanted.difference(&link.mirrored).copied().collect();
        for (aid, pid) in added {
            if sched.mark_pid_add(aid as i32, DDCI_SID, i32::from(pid)) >= 0 {
                link.mirrored.insert((aid, pid));
                touched.insert(aid);
            } else if sched
                .adapter(aid)
                .is_some_and(|a| a.config.enabled && !sched.is_disabled(aid))
            {
                ok = false;
            }
        }
        let filters: BTreeMap<usize, u16> = link
            .hub
            .lock()
            .ddci
            .filters
            .iter()
            .map(|(id, (aid, _))| (*id, *aid))
            .collect();
        let known: BTreeSet<usize> = link.cat_filters.values().map(|(id, _)| *id).collect();
        for (&id, &aid) in &filters {
            if !known.contains(&id) {
                let fid = sched.add_filter(i32::from(aid), 1, FilterTarget::Other, FILTER_CRC);
                if fid >= 0 {
                    link.cat_filters.insert(fid, (id, i32::from(aid)));
                } else {
                    ok = false;
                }
            }
        }
        let gone: Vec<i32> = link
            .cat_filters
            .iter()
            .filter(|(_, (id, _))| !filters.contains_key(id))
            .map(|(fid, _)| *fid)
            .collect();
        for fid in gone {
            link.cat_filters.remove(&fid);
            sched.del_filter(fid);
        }
        for aid in touched {
            sched.update_adapter_pids(aid);
        }
        // Refresh after `update_adapter_pids` so removed DDCI-only pids are gone, not `(pid, false)`.
        for (aid, adapter) in link.hub.lock().ddci.adapters.iter_mut() {
            adapter.client_pids = adapter_pid_table(sched, usize::from(*aid));
        }
        ok
    }

    /// CAM state of a DDCI adapter as `ddci.cpp` reads it from `ca_devices[]`.
    fn ddci_cam(&self, aid: usize, update: impl FnOnce(&mut CamInfo, &mut Vec<(u16, u16)>)) {
        let Some(link) = self.ddci.as_ref() else {
            return;
        };
        let (max_ca_pmt, multiple_pmt) = self.dvbca_settings.limits(aid);
        let mut state = link.hub.lock();
        if !state.ddci.devices.contains_key(&aid) {
            return;
        }
        let cam = state.ddci.cams.entry(aid).or_insert(CamInfo {
            enabled: false,
            initialized: false,
            multiple_pmt,
            max_ca_pmt,
        });
        let mut cam_info = *cam;
        let mut masks = state.ddci.caid_masks.remove(&aid).unwrap_or_default();
        update(&mut cam_info, &mut masks);
        state.ddci.cams.insert(aid, cam_info);
        state.ddci.caid_masks.insert(aid, masks);
        let max = state.ddci.max_pmt_for_ca(aid);
        if let Some(device) = state.ddci.devices.get_mut(&aid) {
            // ddci_post_init caps max_channels at MAX_CHANNELS_ON_CI.
            device.max_channels = max.min(ms_ca_drivers::ddci::MAX_CHANNELS_ON_CI);
        }
    }

    /// Registers the EN 50221 CA (`dvbca_init`, first in `tables_init`).
    pub fn attach_dvbca(&mut self, sched: &mut Scheduler, dvbca: Dvbca) {
        let dvbca = Rc::new(dvbca);
        let caids = Rc::new(RefCell::new(BTreeMap::new()));
        let pending = PendingOffers::default();
        let sink = DvbcaSink::new(Rc::clone(&dvbca), Rc::clone(&caids), Rc::clone(&pending));
        let offered = Offering::new(sink, &self.offered);
        let boxed: Box<dyn CaSink> = if self.ca_policy.is_active() {
            let ddci_attached = Rc::clone(&self.ddci_attached);
            let ci_adapters = Rc::clone(&self.ci_adapters);
            Box::new(
                PolicySink::new(offered, self.ca_policy)
                    .with_cross_adapter_evict(false)
                    .with_bypass(move |aid| {
                        ddci_attached.get() && ci_adapters.borrow().contains(&aid)
                    }),
            )
        } else {
            Box::new(offered)
        };
        let ca_id = sched.add_ca(boxed);
        self.dvbca = Some(DvbcaState {
            dvbca,
            caids,
            pending,
            ca_id,
            requested: None,
        });
        self.sync_dirty = true;
    }

    /// Marks `/dev/ci{slot}` as claimed by an Enigma2 loopback DDCI adapter.
    #[cfg_attr(not(all(feature = "linux-dvb", target_os = "linux")), allow(dead_code))]
    pub fn dvbca_claim_loopback_slot(&self, slot: u32) {
        if let Some(state) = self.dvbca.as_ref() {
            state.dvbca.claim_loopback_slot(slot);
        }
    }

    /// `dvbca_init_dev` for an opened DVB adapter.
    pub fn dvbca_init_dev(&self, info: AdapterInfo) {
        if info.kind == ms_ca_drivers::en50221::AdapterKind::Ci
            && let Ok(aid) = usize::try_from(info.id)
        {
            self.ci_adapters.borrow_mut().insert(aid);
        }
        if let Some(state) = self.dvbca.as_ref() {
            state.dvbca.init_dev(info);
            // C++ inits the CAM before any PMT is read; the worker does it later, so a DDCI
            // CAM counts as initialising from here and early PMTs are retried, not dropped.
            if let Ok(aid) = usize::try_from(info.id) {
                self.ddci_cam(aid, |cam, _| cam.enabled = true);
            }
        }
    }

    fn dvbca_notices(&mut self, sched: &mut Scheduler) {
        let Some(state) = self.dvbca.as_ref() else {
            return;
        };
        // An unanswered offer whose PMT stopped or changed is released.
        state.dvbca.sweep_pending(&state.pending, |id, program| {
            sched.pmt(id as i32).is_some_and(|pmt| {
                matches!(pmt.state, PmtState::Running | PmtState::Starting)
                    && pmt.generation == program.generation
                    && pmt.adapter == i32::from(program.adapter)
                    && pmt.sid == i32::from(program.sid)
                    && pmt.pid == i32::from(program.pid)
            })
        });
        // Drain first: the CI+ arms call `sync_adapter` with `&mut self`.
        let notices: Vec<Notice> = std::iter::from_fn(|| state.dvbca.try_notice()).collect();
        for notice in notices {
            self.handle_dvbca_notice(sched, notice);
        }
    }

    /// One worker notice on the control thread.
    fn handle_dvbca_notice(&mut self, sched: &mut Scheduler, notice: Notice) {
        let Some(state) = self.dvbca.as_ref() else {
            return;
        };
        let ca_id = state.ca_id;
        let caids = Rc::clone(&state.caids);
        match notice {
            Notice::State(aid, view) => {
                // ca_teardown and APP_CA_close leave CA_STATE_INITIALIZED (ca.cpp): the CAM
                // is initialising again, so new PMTs wait for its CA_INFO instead of old masks.
                if view.state != 2 {
                    self.ddci_cam(aid, |cam, _| cam.initialized = false);
                }
                self.ca_views.insert(aid, view);
            }
            Notice::Usable(aid) => {
                sched.init_ca_for_adapter(aid, ca_id);
                self.ddci_cam(aid, |cam, _| cam.enabled = true);
            }
            Notice::InitFailed(aid, seq) => {
                if state.dvbca.is_current_init(aid, seq) {
                    self.ddci_cam(aid, |cam, _| {
                        cam.enabled = false;
                        cam.initialized = false;
                    });
                }
            }
            Notice::Caids(aid, new_caids) => {
                // `tables.cpp add_caid_mask` for every supported CAID.
                let adapter_known = sched.adapter(aid).is_some();
                if !adapter_known {
                    ms_log::log!("add_caid_mask: No adapter {} found ", aid);
                }
                caids.borrow_mut().insert(aid, new_caids.clone());
                self.ddci_cam(aid, |cam, masks| {
                    cam.initialized = true;
                    *masks = new_caids.iter().map(|c| (*c, 0xFFFF)).collect();
                });
                if adapter_known {
                    for (i, caid) in new_caids.iter().enumerate() {
                        ms_log::logl!(
                            ms_log::LOG_TABLES,
                            "CA {} can handle CAID {:04X} mask {:04X} on adapter {} at position {}",
                            ca_id,
                            caid,
                            0xFFFF,
                            aid,
                            i
                        );
                    }
                }
            }
            Notice::Released(ids) => {
                for (pmt_id, generation) in ids {
                    if let Ok(id) = usize::try_from(pmt_id) {
                        let _ = sched.drop_ca_policy_pending(ca_id, id, generation);
                    }
                    let Some(pmt) = sched.pmt(pmt_id) else {
                        ms_log::debugm!(
                            "CA {}: notice for pmt {} gen {} dropped, slot is gone",
                            ca_id,
                            pmt_id,
                            generation
                        );
                        continue;
                    };
                    if pmt.generation != generation {
                        ms_log::debugm!(
                            "CA {}: notice for pmt {} gen {} dropped, slot now gen {}",
                            ca_id,
                            pmt_id,
                            generation,
                            pmt.generation
                        );
                        continue;
                    }
                    sched.clear_pmt_ca_masks(pmt_id, ca_id, true);
                    let aid = sched
                        .pmt(pmt_id)
                        .and_then(|pmt| usize::try_from(pmt.adapter).ok());
                    if let Some(ca) = aid.and_then(|aid| self.adapters.get(&aid)) {
                        let _ = ca.descrambler.send(DescramblerCommand::DisableCw {
                            pmt_id: pmt_id as usize,
                        });
                    }
                }
            }
            Notice::CcKey {
                pmt_ids,
                parity,
                key,
                iv,
                expiry_s,
            } => {
                for (pmt_id, generation) in pmt_ids {
                    let Some(pmt) = sched.pmt(pmt_id as i32) else {
                        // `send_cw` (pmt.cpp:830-831): C++ logs the missing PMT.
                        ms_log::log!("send_cw: pmt not found {}", pmt_id);
                        ms_log::debugm!(
                            "CA {}: notice for pmt {} gen {} dropped, slot is gone",
                            ca_id,
                            pmt_id,
                            generation
                        );
                        continue;
                    };
                    if pmt.generation != generation {
                        ms_log::debugm!(
                            "CA {}: notice for pmt {} gen {} dropped, slot now gen {}",
                            ca_id,
                            pmt_id,
                            generation,
                            pmt.generation
                        );
                        continue;
                    }
                    let Some(aid) = usize::try_from(pmt.adapter).ok() else {
                        continue;
                    };
                    self.sync_adapter(sched, aid);
                    if let Some(ca) = self.adapters.get(&aid) {
                        let _ = ca.descrambler.send(DescramblerCommand::CwWithIv {
                            pmt_id,
                            algo: CwAlgo::Aes128Cbc,
                            parity,
                            cw: key.0.to_vec(),
                            iv: iv.0,
                            expiry_s,
                            redact: true,
                        });
                        ms_log::diag::events::cw(
                            i64::try_from(pmt_id).unwrap_or(0),
                            i64::from(parity),
                            None,
                            "ci+",
                        );
                    }
                }
            }
            Notice::MmiTrigger { id, kind } => {
                #[cfg(feature = "diag-log")]
                self.ddci_mmi_trigger(id, kind);
                #[cfg(not(feature = "diag-log"))]
                let _ = (id, kind);
            }
            Notice::DisableCws(pmt_ids) => {
                for (pmt_id, generation) in pmt_ids {
                    let Some(pmt) = sched.pmt(pmt_id as i32) else {
                        ms_log::debugm!(
                            "CA {}: notice for pmt {} gen {} dropped, slot is gone",
                            ca_id,
                            pmt_id,
                            generation
                        );
                        continue;
                    };
                    if pmt.generation != generation {
                        ms_log::debugm!(
                            "CA {}: notice for pmt {} gen {} dropped, slot now gen {}",
                            ca_id,
                            pmt_id,
                            generation,
                            pmt.generation
                        );
                        continue;
                    }
                    let Some(aid) = usize::try_from(pmt.adapter).ok() else {
                        continue;
                    };
                    self.sync_adapter(sched, aid);
                    if let Some(ca) = self.adapters.get(&aid) {
                        let _ = ca
                            .descrambler
                            .send(DescramblerCommand::DisableCw { pmt_id });
                    }
                }
            }
        }
    }

    /// Feeds one worker notice through the control-thread path (tests).
    #[cfg(test)]
    pub(crate) fn handle_notice_for_test(&mut self, sched: &mut Scheduler, notice: Notice) {
        self.handle_dvbca_notice(sched, notice);
    }

    /// One descrambler's current statistics, for the data-plane tests.
    #[cfg(test)]
    pub(crate) fn descrambler_stats(&mut self, aid: usize) -> Option<DescramblerStats> {
        let ca = self.adapters.get(&aid)?;
        let (tx, rx) = mpsc::channel();
        ca.descrambler.send(DescramblerCommand::Query(tx)).ok()?;
        rx.recv_timeout(Duration::from_secs(2)).ok()
    }

    /// An adapter joined the scheduler: registered CAs may handle it (`pmt_init_device`).
    pub fn adapter_added(&mut self, sched: &mut Scheduler, aid: usize) {
        if let Some(id) = self.dvbapi.as_ref().and_then(|d| d.ca_id) {
            sched.init_ca_for_adapter(aid, id);
        }
        if let Some(link) = self.ddci.as_ref() {
            sched.init_ca_for_adapter(aid, link.ca_id);
        }
        if let Some((_, ca_id)) = self.hw.as_ref() {
            sched.init_ca_for_adapter(aid, *ca_id);
        }
    }

    /// An adapter left the scheduler; its data plane is gone.
    pub fn adapter_removed(&mut self, aid: usize) {
        let aid_i32 = aid as i32;
        self.adapters.remove(&aid);
        self.section_pids.remove(&aid);
        self.hw_nodes.remove(&aid);
        self.ca_views.remove(&aid);
        self.window_base.remove(&aid);
        self.service_window_base.retain(|&(a, _), _| a != aid);
        self.host_input_base
            .retain(|&(ci, h), _| ci != aid && h != aid);
        self.ecm_window_base
            .retain(|&(ci, h), _| ci != aid && usize::from(h) != aid);
        if let Some(dvbapi) = self.dvbapi.as_mut() {
            let gone: Vec<i32> = dvbapi
                .filter_owner
                .iter()
                .filter(|(_, (ad, _))| *ad == aid_i32)
                .map(|(fid, _)| *fid)
                .collect();
            for fid in gone {
                dvbapi.filter_owner.remove(&fid);
                if let Some(id) = dvbapi.filters.remove(&fid) {
                    dvbapi.by_id.remove(&id);
                }
            }
        }
        if let Some(link) = self.ddci.as_mut() {
            link.cat_filters.retain(|_, (_, ad)| *ad != aid_i32);
        }
        self.router.forget_adapter(aid_i32);
        self.sync_dirty = true;
    }

    /// Packets tapped from a batch (`process_filters`), then `start_active_pmts`.
    pub fn on_table_packets(
        &mut self,
        sched: &mut Scheduler,
        handles: &[Option<AdapterHandle>],
        aid: usize,
        generation: u64,
        packets: &[u8],
    ) {
        // A PMT handled below builds its CAPMT from the pid tables as they are now.
        self.sync_requested_pids(sched);
        let current = handles
            .get(aid)
            .and_then(Option::as_ref)
            .map_or(generation, AdapterHandle::tune_generation);
        // A batch read before the last tune belongs to the previous mux.
        if generation < current {
            return;
        }
        let now = self.now();
        self.set_driver_time(now);
        for packet in packets.as_chunks::<188>().0 {
            for (filter, section) in self.router.feed(sched, aid as i32, packet) {
                self.dispatch(sched, filter, &section, now);
            }
        }
        sched.start_active_pmts(aid as i32);
        self.after_scheduler(sched, handles);
    }

    fn dispatch(&mut self, sched: &mut Scheduler, filter: i32, section: &[u8], now: i64) {
        let Some(target) = sched.filter_slot(filter).map(|f| f.target) else {
            return;
        };
        match target {
            FilterTarget::Pat => {
                sched.process_pat(filter, section);
            }
            FilterTarget::Pmt(_) => {
                sched.process_pmt(filter, section);
            }
            FilterTarget::Sdt => {
                sched.process_sdt(filter, section);
            }
            FilterTarget::Other => {
                if let Some(link) = self.ddci.as_ref()
                    && let Some(&(id, _)) = link.cat_filters.get(&filter)
                {
                    link.hub.lock().ddci.process_cat_filter(id, section);
                    return;
                }
                let Some(dvbapi) = self.dvbapi.as_ref() else {
                    return;
                };
                let Some(&id) = dvbapi.filters.get(&filter) else {
                    return;
                };
                let shared = Rc::clone(&dvbapi.shared);
                let pmt = shared.borrow().client.pmt_for_filter(id);
                let cw_valid = pmt.is_some_and(|pmt_id| self.cw_valid(pmt_id));
                shared
                    .borrow_mut()
                    .client
                    .deliver_section(id, section, cw_valid, now);
            }
        }
    }

    /// `pmt->cw != NULL` as last reported by the adapter's descrambler.
    fn cw_valid(&self, pmt_id: usize) -> bool {
        self.adapters.values().any(|ca| {
            ca.stats
                .services
                .iter()
                .any(|s| s.pmt_id == pmt_id && s.cw.is_some())
        })
    }

    /// `ca_sym` and `dvbapi_sym` values for `/state.json`.
    pub fn web_state(
        &self,
        sched: &Scheduler,
    ) -> (Vec<Option<CaDeviceState>>, Vec<Option<KeyState>>) {
        let mut ca = vec![None; MAX_ADAPTERS];
        for (&aid, view) in &self.ca_views {
            if let Some(slot) = ca.get_mut(aid) {
                *slot = Some(CaDeviceState {
                    enabled: i32::from(view.enabled),
                    state: view.state,
                    caids: view.caids.clone(),
                    ci_name: view.ci_name.clone(),
                    ai_session: view.ai_session,
                    mmi_session: view.mmi_session,
                    menu_open: view.menu_open,
                    mmi: view.mmi.as_ref().map(|mmi| MmiState {
                        kind: mmi.kind.as_str().to_owned(),
                        open: mmi.open,
                        solicited: mmi.solicited,
                        title: mmi.title.clone(),
                        subtitle: mmi.subtitle.clone(),
                        bottom: mmi.bottom.clone(),
                        choices: mmi.choices.clone(),
                        blind: mmi.blind,
                        answer_len: mmi.answer_len,
                        text_hash: format!("{:016x}", mmi.text_hash),
                        action: mmi.action.clone(),
                        seq: mmi.seq,
                        updated_ms: mmi.updated_ms,
                    }),
                });
            }
        }
        let mut keys = Vec::new();
        if let Some(dvbapi) = self.dvbapi.as_ref() {
            let shared = dvbapi.shared.borrow();
            for key in shared.client.keys() {
                if keys.len() <= key.id {
                    keys.resize(key.id + 1, None);
                }
                keys[key.id] = Some(key_state(key, sched));
            }
        }
        (ca, keys)
    }

    /// Mirrors `is_adapter_active()` (`dvbapi.cpp:608`): true while a stream runs or
    /// within the adapter's `-Z` idle grace window (`0` keeps an opened adapter active).
    fn dvbapi_adapters_active(&mut self, sched: &Scheduler, now: i64) -> bool {
        let mut any_active = false;
        for aid in 0..MAX_ADAPTERS {
            if sched.adapter(aid).is_some_and(|a| a.sid_cnt > 0) {
                any_active = true;
                let timeout_ms = self
                    .adapter_timeouts
                    .get(&aid)
                    .copied()
                    .unwrap_or(self.adapter_timeout_ms);
                let until = if timeout_ms <= 0 {
                    i64::MAX
                } else {
                    now.saturating_add(timeout_ms)
                };
                self.dvbapi_active_until =
                    Some(self.dvbapi_active_until.map_or(until, |cur| cur.max(until)));
            }
        }
        if self.dvbapi_active_until.is_some_and(|until| now >= until) {
            self.dvbapi_active_until = None;
        }
        any_active || self.dvbapi_active_until.is_some()
    }

    /// True when a DVBAPI client is configured (needs fast ECM wakeups).
    pub fn has_dvbapi(&self) -> bool {
        self.dvbapi.is_some()
    }

    /// True when the control loop should keep a short tick (OSCam socket or pending CA sync).
    pub fn needs_fast_tick(&self) -> bool {
        self.dvbapi.is_some() || self.sync_dirty
    }

    pub fn tick(&mut self, sched: &mut Scheduler, handles: &[Option<AdapterHandle>]) {
        let now = self.now();
        self.set_driver_time(now);
        #[cfg(feature = "diag-log")]
        if let Some(tap) = self.capture.as_ref() {
            tap.tick();
        }
        self.collect_stats();
        if now >= self.next_decrypt_window {
            self.next_decrypt_window = now + DECRYPT_WINDOW_MS;
            self.decrypt_windows(sched, handles, now);
        }
        self.dvbca_notices(sched);
        if self.dvbapi.is_some() {
            let active = self.dvbapi_adapters_active(sched, now);
            if let Some(dvbapi) = self.dvbapi.as_mut() {
                dvbapi.service_socket(now);
                if now >= self.next_poll {
                    self.next_poll = now + DVBAPI_POLL_MS;
                    dvbapi.poll(now, active);
                }
            }
        }
        if now >= self.next_watchdog {
            self.next_watchdog = now + WATCHDOG_MS;
            self.watchdog(sched, now);
        }
        if now >= self.next_stats {
            self.next_stats = now + STATS_MS;
            self.request_stats();
        }
        self.after_scheduler(sched, handles);
    }

    /// Handles driver events until none are left, then pushes the new state
    /// to the data planes.
    pub fn after_scheduler(&mut self, sched: &mut Scheduler, handles: &[Option<AdapterHandle>]) {
        if sched.tick_ca_policies() > 0 {
            self.sync_dirty = true;
        }
        loop {
            let event = self
                .dvbapi
                .as_ref()
                .and_then(|d| d.shared.borrow_mut().client.next_event());
            let Some(event) = event else {
                break;
            };
            self.handle_dvbapi_event(sched, event);
        }
        let ddci_ver = self.ddci.as_ref().map_or(0, |link| link.hub.sync_version());
        let handles_mask = handles.iter().enumerate().fold(0u128, |mask, (i, h)| {
            if h.is_some() && i < 128 {
                mask | (1u128 << i)
            } else {
                mask
            }
        });
        if self.sync_dirty
            || sched.sync_version() != self.synced_sched_version
            || ddci_ver != self.synced_ddci_version
            || handles_mask != self.synced_handles_mask
        {
            #[cfg(test)]
            {
                self.sync_runs += 1;
            }
            let ddci_ok = self.sync_ddci(sched);
            self.sync_requested_pids(sched);
            let sync_ok = self.sync(sched, handles);
            if ddci_ok && sync_ok {
                self.sync_dirty = false;
                self.synced_sched_version = sched.sync_version();
                self.synced_ddci_version = ddci_ver;
                self.synced_handles_mask = handles_mask;
            } else {
                // Retry next 20 ms tick if a CAT filter slot or section-pid send failed.
                self.sync_dirty = true;
            }
        }
        let offered: Vec<(usize, usize)> = self.offered.borrow_mut().drain(..).collect();
        for (aid, pmt_id) in offered {
            if let Some(ca) = self.adapters.get(&aid) {
                let _ = ca
                    .descrambler
                    .send(DescramblerCommand::DisableCw { pmt_id });
            }
        }
        if self.dvbapi.is_some() {
            let now = self.now();
            let _ = self.dvbapi_adapters_active(sched, now);
            if let Some(dvbapi) = self.dvbapi.as_mut() {
                dvbapi.flush(now);
            }
        }
    }

    fn handle_dvbapi_event(&mut self, sched: &mut Scheduler, event: CaEvent) {
        let Some(dvbapi) = self.dvbapi.as_mut() else {
            return;
        };
        match event {
            CaEvent::Ready => {
                // add_ca() first drops a stale registration of the same op (tables.cpp:64).
                if let Some(id) = dvbapi.ca_id.take() {
                    sched.del_ca(id);
                }
                let sink = DvbapiSink {
                    shared: Rc::clone(&dvbapi.shared),
                };
                let id = sched.add_ca(Box::new(Offering::new(sink, &self.offered)));
                dvbapi.ca_id = Some(id);
                for aid in 0..MAX_ADAPTERS {
                    sched.init_ca_for_adapter(aid, id);
                }
                for aid in 0..MAX_ADAPTERS {
                    if sched.adapter(aid).is_some() {
                        sched.start_active_pmts(aid as i32);
                    }
                }
            }
            CaEvent::Closed => {
                if let Some(id) = dvbapi.ca_id.take() {
                    sched.del_ca(id);
                }
            }
            // The C++ `LOG0` is emitted in `dvbapi.cpp`'s SERVER_INFO case.
            CaEvent::Unsupported { .. } => {}
            CaEvent::SetFilter {
                id,
                slot,
                adapter,
                pid,
                filter,
                mask,
                emm,
                ..
            } => {
                let flags = FILTER_ADD_REMOVE | if emm { FILTER_EMM } else { 0 };
                let fid = sched.add_filter_mask(
                    adapter as i32,
                    i32::from(pid),
                    FilterTarget::Other,
                    flags,
                    &filter,
                    &mask,
                );
                if fid >= 0 {
                    // A reused slot may still map an older DVBAPI filter.
                    if let Some(old) = dvbapi.filters.insert(fid, id) {
                        dvbapi.by_id.remove(&old);
                    }
                    dvbapi
                        .filter_owner
                        .insert(fid, (adapter as i32, i32::from(pid)));
                    dvbapi.by_id.insert(id, fid);
                    sched.update_adapter_pids(adapter);
                } else {
                    // `dvbapi.cpp` (`#define DEFAULT_LOG LOG_DVBAPI`).
                    ms_log::logl!(
                        ms_log::LOG_DVBAPI,
                        "dvbapi: DMX_SET_FILTER failed, fid {}, index {}",
                        fid,
                        slot
                    );
                }
            }
            CaEvent::StopFilter { id } => {
                if let Some(fid) = dvbapi.by_id.remove(&id) {
                    dvbapi.filters.remove(&fid);
                    dvbapi.filter_owner.remove(&fid);
                    sched.del_filter(fid);
                }
            }
            CaEvent::ControlWord { pmt_id, .. } => {
                let Some(aid) = sched
                    .pmt(pmt_id as i32)
                    .and_then(|pmt| usize::try_from(pmt.adapter).ok())
                else {
                    return;
                };
                // The service must be known before its first CW arrives.
                self.sync_adapter(sched, aid);
                if let Some(ca) = self.adapters.get(&aid) {
                    let _ = ca.descrambler.send(DescramblerCommand::Ca(event));
                }
            }
            CaEvent::Restart { pmt_id } => {
                if let Some(id) = dvbapi.ca_id {
                    sched.restart_pmt_for_ca(id, pmt_id as i32);
                }
            }
            CaEvent::Gone => {}
        }
    }

    /// `dvbapi_descramble_watchdog` with the stamps of the last stats reply.
    fn watchdog(&mut self, sched: &Scheduler, now: i64) {
        let Some(dvbapi) = self.dvbapi.as_mut() else {
            return;
        };
        for (aid, ca) in &mut self.adapters {
            let statuses: Vec<PmtStatus> = ca
                .stats
                .services
                .iter()
                .filter_map(|s| {
                    let pmt = sched.pmt(s.pmt_id as i32)?;
                    if ca.stats_generations.get(&s.pmt_id) != Some(&pmt.generation) {
                        return None;
                    }
                    Some(PmtStatus {
                        pmt_id: s.pmt_id,
                        adapter: usize::try_from(pmt.adapter).ok()?,
                        enabled: pmt.enabled,
                        running: pmt.state == PmtState::Running,
                        last_decrypt_ok: s.last_decrypt_ok,
                        last_scrambled_pkt: s.last_scrambled_pkt,
                    })
                })
                .collect();
            dvbapi
                .shared
                .borrow_mut()
                .client
                .watchdog(*aid, now, &statuses);
            if ca.pending_stats.is_none() {
                let generations = ca
                    .services
                    .iter()
                    .map(|(&id, svc)| (id, svc.generation))
                    .collect();
                let (tx, rx) = mpsc::channel();
                if ca.descrambler.send(DescramblerCommand::Query(tx)).is_ok() {
                    ca.pending_stats = Some((rx, generations));
                }
            }
        }
    }

    /// Asks every descrambler without a pending query for its statistics.
    fn request_stats(&mut self) {
        for ca in self.adapters.values_mut() {
            if ca.pending_stats.is_none() {
                let generations = ca
                    .services
                    .iter()
                    .map(|(&id, svc)| (id, svc.generation))
                    .collect();
                let (tx, rx) = mpsc::channel();
                if ca.descrambler.send(DescramblerCommand::Query(tx)).is_ok() {
                    ca.pending_stats = Some((rx, generations));
                }
            }
        }
    }

    /// `ad_decerr` of each adapter from the last statistics (`get_adapter_decerrs`).
    pub fn web_decerr(&self) -> Vec<i32> {
        let mut decerr = vec![0; MAX_ADAPTERS];
        for (&aid, ca) in &self.adapters {
            if let Some(slot) = decerr.get_mut(aid) {
                *slot = i32::try_from(ca.stats.ad_decerr).unwrap_or(i32::MAX);
            }
        }
        decerr
    }

    fn collect_stats(&mut self) {
        for ca in self.adapters.values_mut() {
            let Some((rx, generations)) = ca.pending_stats.as_ref() else {
                continue;
            };
            match rx.try_recv() {
                Ok(stats) => {
                    let generations = generations.clone();
                    ca.stats = stats;
                    ca.stats_generations = generations;
                    ca.pending_stats = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => ca.pending_stats = None,
            }
        }
    }

    fn host_input_snapshot(
        &self,
        handles: &[Option<AdapterHandle>],
        host_aid: usize,
    ) -> Option<ms_net::dataplane::InputHealthSnapshot> {
        #[cfg(test)]
        if let Some(snapshot) = self.test_input_health.get(&host_aid).copied() {
            return Some(snapshot);
        }
        handles
            .get(host_aid)
            .and_then(Option::as_ref)
            .map(AdapterHandle::input_health)
    }

    /// Per decrypt window of every CI adapter: `ci_decrypt` diagnostics, and the
    /// counts to its CAM when `--cam-recovery` is set.
    fn decrypt_windows(&mut self, sched: &Scheduler, handles: &[Option<AdapterHandle>], now: i64) {
        let aids: Vec<usize> = self.adapters.keys().copied().collect();
        let mut windows = Vec::new();
        let mut service_windows = Vec::new();
        for aid in aids {
            let is_ci = sched
                .adapter(aid)
                .is_some_and(|adapter| adapter.config.adapter_type == AdapterType::Ci);
            if !is_ci {
                continue;
            }
            let Some(ca) = self.adapters.get(&aid) else {
                continue;
            };
            let keys = ca.stats.services.iter().filter(|s| s.cw.is_some()).count();
            let total = ca.stats.dec_err;
            let clear_total = ca.stats.clear_pkts;
            let pid_totals =
                (self.dvbca_settings.cam_recovery_ms > 0).then(|| ca.stats.pid_totals.clone());
            let (errors, packets) = self.decrypt_deltas(aid, total, clear_total);
            if cfg!(feature = "diag-log") && (keys > 0 || errors > 0) {
                let period_s = (DECRYPT_WINDOW_MS / 1000) as u64;
                ms_log::diag::events::ci_decrypt(
                    aid as i64,
                    keys as u64,
                    errors,
                    packets,
                    period_s,
                );
            }
            if let Some(sample) = self.window_sample(aid, total, clear_total, now) {
                let seq = if self.dvbca_settings.cam_recovery_ms > 0 {
                    let s = self.window_seq.entry(aid).or_insert(0);
                    *s = s.wrapping_add(1);
                    *s
                } else {
                    0
                };
                windows.push((aid, seq, sample));
                let is_ddci = self
                    .ddci
                    .as_ref()
                    .is_some_and(|link| link.hub.lock().ddci.devices.contains_key(&aid));
                if let Some(pid_totals) = pid_totals.as_ref()
                    && is_ddci
                    && let Some(link) = self.ddci.as_ref()
                {
                    let (services, ecm_totals) = ddci_services(link, sched, aid);
                    let active_hosts: BTreeSet<usize> =
                        services.iter().filter_map(|s| s.host_aid).collect();
                    self.host_input_base
                        .retain(|&(ci, h), _| ci != aid || active_hosts.contains(&h));
                    self.ecm_window_base
                        .retain(|&(ci, h), _| ci != aid || active_hosts.contains(&usize::from(h)));
                    let mut host_healthy = BTreeMap::new();
                    for &host_aid in &active_hosts {
                        let rf_ok = if let Some(curr) = self.host_input_snapshot(handles, host_aid)
                        {
                            let prev = self.host_input_base.insert((aid, host_aid), curr);
                            prev.is_some_and(|p| {
                                p.current_locked == Some(true)
                                    && curr.current_locked == Some(true)
                                    && curr.unlock_seq == p.unlock_seq
                                    && curr.cc_errors >= p.cc_errors
                                    && curr.cc_errors - p.cc_errors
                                        <= ms_ca_drivers::en50221::CAM_STUCK_MAX_CC_DELTA
                            })
                        } else {
                            self.host_input_base.remove(&(aid, host_aid));
                            false
                        };
                        let ecm_ok = if let Ok(ad_u16) = u16::try_from(host_aid) {
                            let curr_ecm = ecm_totals.get(&ad_u16).copied().unwrap_or(0);
                            let prev_ecm = self.ecm_window_base.insert((aid, ad_u16), curr_ecm);
                            prev_ecm.is_some_and(|prev| curr_ecm > prev)
                        } else {
                            false
                        };
                        host_healthy.insert(host_aid, rf_ok && ecm_ok);
                    }
                    let deltas = Self::service_window_deltas(
                        &mut self.service_window_base,
                        aid,
                        pid_totals,
                        &services,
                        &host_healthy,
                    );
                    service_windows.push((aid, seq, sample.2, deltas));
                }
            }
        }
        self.diag_tables();
        if self.dvbca_settings.cam_recovery_ms <= 0 {
            return;
        }
        if let Some(state) = self.dvbca.as_ref() {
            for (aid, seq, (scrambled, clear, window_ms)) in windows {
                state
                    .dvbca
                    .report_scrambled(aid, seq, scrambled, clear, window_ms);
            }
            for (aid, seq, window_ms, services) in service_windows {
                state
                    .dvbca
                    .report_service_windows(aid, seq, window_ms, services);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_ci_window_totals_for_test(
        &mut self,
        aid: usize,
        dec_err: u64,
        clear_pkts: u64,
        pid_totals: Vec<(u16, u64, u64)>,
    ) {
        let (descrambler, _rx) = mpsc::channel();
        let adapter = self.adapters.entry(aid).or_insert_with(|| AdapterCa {
            descrambler,
            services: BTreeMap::new(),
            ca_active: false,
            pids_all: false,
            stats: DescramblerStats::default(),
            pending_stats: None,
            stats_generations: BTreeMap::new(),
            pid_table: Vec::new(),
        });
        adapter.stats.dec_err = dec_err;
        adapter.stats.clear_pkts = clear_pkts;
        adapter.stats.pid_totals = pid_totals;
    }

    #[cfg(test)]
    pub(crate) fn reanchor_ci_window_for_test(&mut self, aid: usize, now: i64) {
        let (scrambled, clear) = self
            .adapters
            .get(&aid)
            .map_or((0, 0), |ca| (ca.stats.dec_err, ca.stats.clear_pkts));
        self.window_base.insert(
            aid,
            WindowBase {
                scrambled,
                clear,
                at: now,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn seed_service_pid_for_test(&mut self, aid: usize, pid: u16, totals: (u64, u64)) {
        self.service_window_base.insert((aid, pid), totals);
    }

    #[cfg(test)]
    pub(crate) fn set_host_input_health_for_test(
        &mut self,
        host_aid: usize,
        snapshot: ms_net::dataplane::InputHealthSnapshot,
    ) {
        self.test_input_health.insert(host_aid, snapshot);
    }

    #[cfg(test)]
    pub(crate) fn seed_host_input_for_test(
        &mut self,
        ci_aid: usize,
        host_aid: usize,
        snapshot: ms_net::dataplane::InputHealthSnapshot,
        ecm_total: u64,
    ) {
        self.test_input_health.insert(host_aid, snapshot);
        self.host_input_base.insert((ci_aid, host_aid), snapshot);
        if let Ok(ad) = u16::try_from(host_aid) {
            self.ecm_window_base.insert((ci_aid, ad), ecm_total);
        }
    }

    #[cfg(test)]
    pub(crate) fn run_decrypt_windows_for_test(&mut self, sched: &Scheduler, now: i64) {
        self.decrypt_windows(sched, &[], now);
    }

    /// Window deltas per service from cumulative per-pid totals; a pid is
    /// counted once and a new, missing or rewound pid only reseeds.
    pub(crate) fn service_window_deltas(
        base: &mut BTreeMap<(usize, u16), (u64, u64)>,
        aid: usize,
        totals: &[(u16, u64, u64)],
        services: &[DdciServiceSpec],
        host_healthy: &BTreeMap<usize, bool>,
    ) -> Vec<ms_ca_drivers::en50221::ServiceWindow> {
        let mut deltas: BTreeMap<u16, (u64, u64)> = BTreeMap::new();
        let mut reported = BTreeSet::new();
        for &(pid, scrambled, clear) in totals {
            reported.insert(pid);
            if let Some((previous_scrambled, previous_clear)) =
                base.insert((aid, pid), (scrambled, clear))
                && scrambled >= previous_scrambled
                && clear >= previous_clear
            {
                deltas.insert(
                    pid,
                    (scrambled - previous_scrambled, clear - previous_clear),
                );
            }
        }
        base.retain(|&(a, pid), _| a != aid || reported.contains(&pid));
        services
            .iter()
            .map(|spec| {
                let mut scrambled = 0;
                let mut clear = 0;
                for pid in &spec.pids {
                    if let Some(&(s, c)) = deltas.get(pid) {
                        scrambled += s;
                        clear += c;
                    }
                }
                ms_ca_drivers::en50221::ServiceWindow {
                    sid: spec.sid,
                    tp_key: spec.tp_key,
                    scrambled,
                    clear,
                    input_healthy: spec
                        .host_aid
                        .and_then(|h| host_healthy.get(&h).copied())
                        .unwrap_or(false),
                }
            })
            .collect()
    }

    /// The `(errors, packets)` deltas since this adapter's last window.
    fn decrypt_deltas(&mut self, aid: usize, scrambled: u64, clear: u64) -> (u64, u64) {
        let previous_err = self.diag_dec_err.insert(aid, scrambled).unwrap_or(0);
        let previous_clear = self.diag_clear_pkts.insert(aid, clear).unwrap_or(0);
        let errors = scrambled.saturating_sub(previous_err);
        let packets = errors.saturating_add(clear.saturating_sub(previous_clear));
        (errors, packets)
    }

    /// The `(scrambled, clear, window_ms)` counts since the last window; the first
    /// sample, or counters that went back, only reseed the baseline.
    fn window_sample(
        &mut self,
        aid: usize,
        scrambled: u64,
        clear: u64,
        now: i64,
    ) -> Option<(u64, u64, i64)> {
        let base = self.window_base.insert(
            aid,
            WindowBase {
                scrambled,
                clear,
                at: now,
            },
        )?;
        if scrambled < base.scrambled || clear < base.clear {
            return None;
        }
        Some((
            scrambled - base.scrambled,
            clear - base.clear,
            now - base.at,
        ))
    }

    /// Emits `ca_tables` per DDCI device and `ecm_parity` per change (`--cam-ecm-trace`).
    fn diag_tables(&mut self) {
        let Some(link) = self.ddci.as_ref() else {
            return;
        };
        let Some((counts, changes)) = link
            .hub
            .lock()
            .ddci
            .table_trace
            .as_mut()
            .map(|trace| trace.take())
        else {
            return;
        };
        for (dev, c) in &counts {
            ms_log::diag::events::ca_tables(&ms_log::diag::events::CaTables {
                ddci: i64::from(*dev),
                ecm_pkts: c.ecm_pkts,
                emm_pkts: c.emm_pkts,
                ecm_sections: c.ecm_sections,
                emm_sections: c.emm_sections,
                parity_dropped: c.parity_dropped,
                period_s: (DECRYPT_WINDOW_MS / 1000) as u64,
            });
        }
        for change in changes {
            ms_log::diag::events::ecm_parity(
                i64::from(change.dev),
                i64::from(change.ad),
                u64::from(change.pid),
                u64::from(change.table_id),
                change.wall_ms,
            );
        }
    }

    fn sync(&mut self, sched: &Scheduler, handles: &[Option<AdapterHandle>]) -> bool {
        let mut ok = true;
        let aids: Vec<usize> = self.adapters.keys().copied().collect();
        for aid in aids {
            self.sync_adapter(sched, aid);
        }
        if !self.forget_stale_filters(sched) {
            ok = false;
        }
        // Every data plane with a handle taps its filtered PIDs, CI adapters included.
        for (aid, handle) in handles.iter().enumerate() {
            let Some(handle) = handle else {
                continue;
            };
            let pids = sched.section_pids(aid as i32);
            if self.section_pids.get(&aid) != Some(&pids) {
                if handle.send(Command::SetSectionPids(PidSet::from_pids(
                    pids.iter().copied(),
                ))) {
                    self.section_pids.insert(aid, pids);
                } else {
                    ok = false;
                }
            }
        }
        self.router.retain(sched);
        ok
    }

    /// Drops filter mappings whose scheduler slot was freed or reused, e.g. by
    /// `clear_pmt_for_adapter` on a tune; C++ keeps dangling ids that never fire.
    fn forget_stale_filters(&mut self, sched: &Scheduler) -> bool {
        let live = |fid: i32, aid: i32, pid: i32, expected_flags: i32| {
            sched.filter_slot(fid).is_some_and(|f| {
                f.enabled
                    && f.target == FilterTarget::Other
                    && f.adapter == aid
                    && f.pid == pid
                    && (f.flags & expected_flags) == expected_flags
            })
        };
        if let Some(dvbapi) = self.dvbapi.as_mut() {
            let stale: Vec<i32> = dvbapi
                .filter_owner
                .iter()
                .filter(|(fid, (aid, pid))| !live(**fid, *aid, *pid, FILTER_ADD_REMOVE))
                .map(|(fid, _)| *fid)
                .collect();
            for fid in stale {
                dvbapi.filter_owner.remove(&fid);
                if let Some(id) = dvbapi.filters.remove(&fid) {
                    dvbapi.by_id.remove(&id);
                }
            }
        }
        if let Some(link) = self.ddci.as_mut() {
            let before = link.cat_filters.len();
            link.cat_filters
                .retain(|fid, (_, aid)| live(*fid, *aid, 1, FILTER_CRC));
            if link.cat_filters.len() != before {
                return false;
            }
        }
        true
    }

    /// Pushes claims (`SPid::pmt`), the CA mask and the section PIDs of one adapter.
    fn sync_adapter(&mut self, sched: &Scheduler, aid: usize) {
        let Some(ca) = self.adapters.get_mut(&aid) else {
            return;
        };
        let mut wanted: BTreeMap<usize, AdapterService> = BTreeMap::new();
        let mut pids_all = false;
        let mut ca_active = false;
        let mut pid_table: Vec<AdapterPid> = Vec::new();
        if let Some(adapter) = sched.adapter(aid) {
            // The pid table as find_pid sees it, for the per-pid dec errors.
            for entry in adapter.pid_entries() {
                if entry.state != PidState::Inactive
                    && let Ok(pid) = u16::try_from(entry.pid)
                    && pid < 8192
                {
                    pid_table.push((pid, entry.state == PidState::Active, entry.pmt));
                }
            }
            pid_table.sort_unstable();
            for entry in adapter.pid_entries() {
                if !matches!(entry.state, PidState::Active | PidState::New) {
                    continue;
                }
                if entry.pid == PID_ALL && !entry.sids.is_empty() {
                    pids_all = true;
                }
                let running = sched
                    .pmt(entry.pmt)
                    .is_some_and(|pmt| matches!(pmt.state, PmtState::Running | PmtState::Starting));
                if running
                    && let Some(pmt) = sched.pmt(entry.pmt)
                    && let Ok(pid) = u16::try_from(entry.pid)
                {
                    wanted
                        .entry(entry.pmt as usize)
                        .or_insert_with(|| AdapterService {
                            generation: pmt.generation,
                            start_count: pmt.start_count,
                            pids: Vec::new(),
                            name: pmt.name.clone(),
                        })
                        .pids
                        .push(pid);
                }
            }
            ca_active = sched.adapter_ca_mask(aid) != 0;
        }
        let stale: Vec<usize> = ca
            .services
            .keys()
            .filter(|id| !wanted.contains_key(id))
            .copied()
            .collect();
        for pmt_id in stale {
            ca.services.remove(&pmt_id);
            let _ = ca
                .descrambler
                .send(DescramblerCommand::RemoveService { pmt_id });
        }
        for (pmt_id, mut next) in wanted {
            next.pids.sort_unstable();
            let reused = ca
                .services
                .get(&pmt_id)
                .is_some_and(|known| known.generation != next.generation);
            if reused {
                ca.services.remove(&pmt_id);
                let _ = ca
                    .descrambler
                    .send(DescramblerCommand::RemoveService { pmt_id });
            }
            let prev = ca.services.get(&pmt_id);
            let pids_changed = prev.is_none_or(|known| known.pids != next.pids);
            let restarted = prev.is_some_and(|known| known.start_count != next.start_count);
            let name_changed = prev.map_or(!next.name.is_empty(), |known| known.name != next.name);
            if pids_changed {
                let _ = ca.descrambler.send(DescramblerCommand::UpdatePids {
                    pmt_id,
                    pids: next.pids.clone(),
                });
            }
            if restarted {
                let _ = ca
                    .descrambler
                    .send(DescramblerCommand::ResetStamps { pmt_id });
            }
            if name_changed {
                let _ = ca.descrambler.send(DescramblerCommand::SetServiceName {
                    pmt_id,
                    name: next.name.clone(),
                });
            }
            if pids_changed || restarted || name_changed {
                ca.services.insert(pmt_id, next);
            }
        }
        if ca.pid_table != pid_table {
            let _ = ca
                .descrambler
                .send(DescramblerCommand::SetAdapterPids(pid_table.clone()));
            ca.pid_table = pid_table;
        }
        if ca.ca_active != ca_active {
            ca.ca_active = ca_active;
            let _ = ca
                .descrambler
                .send(DescramblerCommand::SetCaActive(ca_active));
        }
        if ca.pids_all != pids_all {
            ca.pids_all = pids_all;
            let _ = ca
                .descrambler
                .send(DescramblerCommand::SetPidsAll(pids_all));
        }
    }

    /// Closes the DVBAPI connection on shutdown.
    pub fn shutdown(&mut self) {
        if let Some(dvbapi) = self.dvbapi.as_mut() {
            dvbapi.conn = None;
        }
    }
}

/// Per-filter section assembly and matching (`process_filter`).
#[derive(Default)]
struct SectionRouter {
    filters: BTreeMap<i32, RouterFilter>,
}

struct RouterFilter {
    adapter: i32,
    pid: i32,
    matched: bool,
    assembler: SectionAssembler,
    emm: EmmAssembler,
}

impl RouterFilter {
    fn new(adapter: i32, pid: i32) -> Self {
        Self {
            adapter,
            pid,
            matched: false,
            assembler: SectionAssembler::new(false),
            emm: EmmAssembler::default(),
        }
    }
}

impl SectionRouter {
    /// Feeds one packet to every filter on its PID; returns completed sections.
    fn feed(&mut self, sched: &Scheduler, aid: i32, b: &[u8]) -> Vec<(i32, Vec<u8>)> {
        let mut out = Vec::new();
        if b.len() < 188 || b[0] != 0x47 {
            return out;
        }
        let pid = (i32::from(b[1] & 0x1F) << 8) | i32::from(b[2]);
        for id in sched.filters_for_pid(aid, pid) {
            let Some(f) = sched.filter_slot(id) else {
                continue;
            };
            let state = self
                .filters
                .entry(id)
                .or_insert_with(|| RouterFilter::new(aid, pid));
            if state.adapter != aid || state.pid != pid {
                *state = RouterFilter::new(aid, pid);
            }
            let emm = f.flags & FILTER_EMM != 0;
            if b[1] & 0x40 != 0 {
                state.matched =
                    !emm && match_filter(id, f.pid, &f.filter, &f.mask, f.flags, &b[5..]);
                ms_log::debugm_hot!(
                    "matching pid {}, filter {}, match {}, flags {}, isEMM {}",
                    pid,
                    id,
                    u8::from(state.matched),
                    f.flags,
                    u8::from(emm)
                );
            }
            if !state.matched && !emm {
                continue;
            }
            let assembled = if emm {
                state.emm.push(b)
            } else {
                state.assembler.assemble_packet(b)
            };
            ms_log::debugm_hot!(
                "assemble_packet returned {} for pid {}",
                assembled.map_or(0, |section| section.len()),
                pid
            );
            let Some(section) = assembled else {
                continue;
            };
            if f.flags & FILTER_CRC != 0 && crc32_mpeg2(section) != 0 {
                continue;
            }
            if !emm {
                out.push((id, section.to_vec()));
                continue;
            }
            // EMM payloads hold several sections, matched one by one.
            let mut i = 0;
            while i + 3 <= section.len() {
                if !(0x80..=0x8F).contains(&section[i]) {
                    break;
                }
                let len =
                    (usize::from(section[i + 1] & 0xF) << 8) + usize::from(section[i + 2]) + 3;
                let end = (i + len).min(section.len());
                let matched =
                    match_filter(id, f.pid, &f.filter, &f.mask, f.flags, &section[i..end]);
                ms_log::debugm_hot!(
                    "EMM: match {} id: {} len: {}: {:02X} {:02X} {:02X} {:02X} {:02X}",
                    u8::from(matched),
                    id,
                    len,
                    section.get(i).copied().unwrap_or(0),
                    section.get(i + 1).copied().unwrap_or(0),
                    section.get(i + 2).copied().unwrap_or(0),
                    section.get(i + 3).copied().unwrap_or(0),
                    section.get(i + 4).copied().unwrap_or(0)
                );
                if matched {
                    out.push((id, section[i..end].to_vec()));
                }
                i += len;
            }
        }
        out
    }

    /// Drops state of filters that no longer exist.
    fn retain(&mut self, sched: &Scheduler) {
        self.filters.retain(|id, state| {
            sched
                .filter_slot(*id)
                .is_some_and(|f| f.enabled && f.adapter == state.adapter && f.pid == state.pid)
        });
    }

    fn forget_adapter(&mut self, aid: i32) {
        self.filters.retain(|_, state| state.adapter != aid);
    }
}

/// `match_filter`: byte 0 is the table id, the rest skips the length field.
fn match_filter(
    id: i32,
    pid: i32,
    filter: &[u8; 16],
    mask: &[u8; 16],
    flags: i32,
    b: &[u8],
) -> bool {
    let mask_len = mask.iter().rposition(|&m| m != 0).map_or(0, |i| i + 1);
    let mut matched = true;
    for i in 0..mask_len {
        let idx = if i == 0 { 0 } else { i + 2 };
        let want = filter[i] & mask[i];
        if b.get(idx).is_none_or(|&byte| byte & mask[i] != want) {
            ms_log::debugm_hot!(
                "filter {}, pid {}, index {} did not match: {:02X} & {:02X} != {:02X} inital filter: {:02X}",
                id,
                pid,
                i,
                b.get(i + 5).copied().unwrap_or(0),
                mask[i],
                want,
                filter[i]
            );
            matched = false;
            break;
        }
    }
    if flags & FILTER_REVERSE != 0 {
        matched = !matched;
    }
    ms_log::debugm_hot!(
        "filter {}match: id {}: pid {}, flags {}, mask_len {}, filter -> {:02X} {:02X} {:02X} {:02X} {:02X}, mask ->{:02X} {:02X} {:02X} {:02X} {:02X} -> data {:02X} [{:02x} {:02x}] {:02X} {:02X} {:02X} {:02X}",
        if matched { "" } else { "not " },
        id,
        pid,
        flags,
        mask_len,
        filter[0],
        filter[1],
        filter[2],
        filter[3],
        filter[4],
        mask[0],
        mask[1],
        mask[2],
        mask[3],
        mask[4],
        b.first().copied().unwrap_or(0),
        b.get(1).copied().unwrap_or(0),
        b.get(2).copied().unwrap_or(0),
        b.get(3).copied().unwrap_or(0),
        b.get(4).copied().unwrap_or(0),
        b.get(5).copied().unwrap_or(0),
        b.get(6).copied().unwrap_or(0)
    );
    matched
}

type HwRegistryFactory = Box<dyn Fn(usize, i32, i32) -> CipherRegistry>;

/// The registered DDCI CA and what was mirrored into the scheduler.
struct DdciLink {
    hub: DdciHub,
    ca_id: i32,
    mirrored: BTreeSet<(usize, u16)>,
    /// Scheduler filter id -> DDCI CAT filter id and its adapter.
    cat_filters: BTreeMap<i32, (usize, i32)>,
}

/// Builds the host adapter's transponder key, or `None` when default/unknown.
fn host_transponder_key(
    sched: &Scheduler,
    host_aid: i32,
) -> Option<ms_ca_drivers::en50221::TransponderKey> {
    let aid = usize::try_from(host_aid).ok()?;
    let adapter = sched.adapter(aid)?;
    if !adapter.config.enabled {
        return None;
    }
    let tp = &adapter.params;
    if tp.freq <= 0 || tp.sys_number() <= 0 {
        return None;
    }
    if matches!(
        tp.msys,
        ms_tuner::DeliverySystem::DvbS | ms_tuner::DeliverySystem::DvbS2
    ) && tp.pol == ms_tuner::Polarization::None
    {
        return None;
    }
    if tp.src_specified && tp.src <= 0 {
        return None;
    }
    let src = if tp.src_specified { tp.src } else { 1 };
    Some(ms_ca_drivers::en50221::TransponderKey {
        src,
        freq: tp.freq,
        pol: tp.pol_number(),
        msys: tp.sys_number(),
        tsid: sched.adapter_transponder_id(aid),
    })
}

/// One DDCI slot's service metadata and mapped ES PIDs for `ServiceWindows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DdciServiceSpec {
    pub sid: u16,
    pub host_aid: Option<usize>,
    pub tp_key: Option<ms_ca_drivers::en50221::TransponderKey>,
    pub pids: Vec<u16>,
}

/// Services and per-host-adapter ECM totals on a DDCI device; releases hub lock before `sched`.
fn ddci_services(
    link: &DdciLink,
    sched: &Scheduler,
    aid: usize,
) -> (Vec<DdciServiceSpec>, BTreeMap<u16, u64>) {
    let (slots, ecm_totals) = {
        let state = link.hub.lock();
        let slots = state.ddci.slot_pmts(aid);
        let ecm_totals = state
            .ddci
            .devices
            .get(&aid)
            .map_or_else(BTreeMap::new, |d| d.adapter_ecm_pkts.clone());
        (slots, ecm_totals)
    };
    let mut services = Vec::new();
    for id in slots {
        let Some(pmt) = sched.pmt(id) else {
            continue;
        };
        let host_aid = usize::try_from(pmt.adapter).ok();
        let tp_key = host_transponder_key(sched, pmt.adapter);
        let es: Vec<u16> = pmt
            .stream_pids
            .iter()
            .filter(|stream| stream.stream_type != 0 && (stream.is_audio || stream.is_video))
            .filter_map(|stream| u16::try_from(stream.pid).ok())
            .collect();
        let pids = if es.is_empty() {
            Vec::new()
        } else {
            link.hub
                .lock()
                .ddci
                .es_ddci_pids(aid, pmt.adapter as u16, id, &es)
        };
        services.push(DdciServiceSpec {
            sid: pmt.sid as u16,
            host_aid,
            tp_key,
            pids,
        });
    }
    (services, ecm_totals)
}

/// [`ddci_services`] over a bare hub, for the worker tests.
#[cfg(test)]
pub(crate) fn ddci_services_for_test(
    hub: &DdciHub,
    sched: &Scheduler,
    aid: usize,
) -> Vec<DdciServiceSpec> {
    let link = DdciLink {
        hub: hub.clone(),
        ca_id: 0,
        mirrored: BTreeSet::new(),
        cat_filters: BTreeMap::new(),
    };
    ddci_services(&link, sched, aid).0
}

/// The registered EN 50221 CA.
struct DvbcaState {
    dvbca: Rc<Dvbca>,
    caids: Rc<RefCell<BTreeMap<usize, Vec<u16>>>>,
    pending: PendingOffers,
    ca_id: i32,
    /// Requested pids last sent to the worker (`find_pid` for `added_only`).
    requested: Option<BTreeSet<(u16, u16)>>,
}

/// DVBAPI state shared by the runtime and the scheduler's CA sink.
struct DvbapiShared {
    client: DvbapiClient,
}

/// The DVBAPI client, its socket and the filter ids it owns.
struct Dvbapi {
    shared: Rc<RefCell<DvbapiShared>>,
    cfg: DvbapiConfig,
    conn: Option<Stream>,
    connecting: Option<(Receiver<io::Result<Stream>>, Instant)>,
    ca_id: Option<i32>,
    /// Scheduler filter id → DVBAPI filter id, and back.
    filters: BTreeMap<i32, FilterId>,
    /// Adapter and PID each scheduler filter was created for.
    filter_owner: BTreeMap<i32, (i32, i32)>,
    by_id: BTreeMap<FilterId, i32>,
    tx_buf: Vec<u8>,
    tx_offset: usize,
    tx_stalled_since: Option<Instant>,
}

impl Dvbapi {
    fn new(cfg: DvbapiConfig) -> Self {
        Self {
            shared: Rc::new(RefCell::new(DvbapiShared {
                client: DvbapiClient::new(cfg.clone()),
            })),
            cfg,
            conn: None,
            connecting: None,
            ca_id: None,
            filters: BTreeMap::new(),
            filter_owner: BTreeMap::new(),
            by_id: BTreeMap::new(),
            tx_buf: Vec::new(),
            tx_offset: 0,
            tx_stalled_since: None,
        }
    }

    /// `connect_dvbapi`: connects in a helper thread so the control loop never blocks.
    fn poll(&mut self, now: i64, adapters_active: bool) {
        let action = self.shared.borrow_mut().client.poll(now, adapters_active);
        if action == PollAction::Connect && self.connecting.is_none() && self.conn.is_none() {
            let (tx, rx) = mpsc::channel();
            let cfg = self.cfg.clone();
            let spawned = thread::Builder::new()
                .name("dvbapi-connect".to_owned())
                .spawn(move || {
                    ms_log::set_thread_name("dvbapi-connect");
                    let _ = tx.send(transport::connect(&cfg, CONNECT_TIMEOUT));
                });
            if spawned.is_ok() {
                self.connecting = Some((rx, Instant::now()));
            }
        }
    }

    /// Completes a pending connect, reads everything available and writes queued messages.
    fn service_socket(&mut self, now: i64) {
        if let Some((rx, started)) = self.connecting.as_ref() {
            match rx.try_recv() {
                Ok(Ok(stream)) => {
                    self.connecting = None;
                    if stream.set_nonblocking(true).is_ok() {
                        let sock = stream.raw_fd();
                        self.conn = Some(stream);
                        let mut shared = self.shared.borrow_mut();
                        shared.client.set_socket_id(sock);
                        shared.client.on_connected(now);
                    }
                }
                Ok(Err(_)) => {
                    self.connecting = None;
                    ms_log::log!("connect_dvbapi: connect to {} failed", self.cfg.host);
                }
                Err(TryRecvError::Empty) => {
                    if started.elapsed() >= DVBAPI_CONNECT_DEADLINE {
                        self.connecting = None;
                        ms_log::log!("connect_dvbapi: connect to {} timed out", self.cfg.host);
                    }
                }
                Err(TryRecvError::Disconnected) => self.connecting = None,
            }
        }
        let Some(conn) = self.conn.as_mut() else {
            return;
        };
        let mut buf = [0u8; 8192];
        let mut closed = false;
        loop {
            match conn.read(&mut buf) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Ok(n) => self.shared.borrow_mut().client.on_data(&buf[..n], now),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            self.close(now);
        }
    }

    /// Writes queued messages without blocking the control thread.
    fn flush(&mut self, now: i64) {
        let Some(conn) = self.conn.as_mut() else {
            while self.shared.borrow_mut().client.take_output().is_some() {}
            if self.shared.borrow().client.close_requested() {
                self.close(now);
            }
            return;
        };
        let sock = self.shared.borrow().client.socket_id();
        match flush_tx(
            conn,
            &mut self.tx_buf,
            &mut self.tx_offset,
            &mut self.tx_stalled_since,
        ) {
            Ok(true) => {}
            Ok(false) => {
                if self.shared.borrow().client.close_requested() {
                    self.close(now);
                }
                return;
            }
            Err(failure) => {
                log_write_failure(&failure, sock);
                self.close(now);
                return;
            }
        }
        loop {
            let Some(message) = self.shared.borrow_mut().client.take_output() else {
                break;
            };
            if message.len() > DVBAPI_MAX_TX_BUF {
                let failure = WriteFailure {
                    written: 0,
                    total: message.len(),
                    error: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "dvbapi write buffer overflow",
                    ),
                };
                log_write_failure(&failure, sock);
                self.close(now);
                return;
            }
            self.tx_buf.extend_from_slice(&message);
            match flush_tx(
                conn,
                &mut self.tx_buf,
                &mut self.tx_offset,
                &mut self.tx_stalled_since,
            ) {
                Ok(true) => {}
                Ok(false) => break,
                Err(failure) => {
                    log_write_failure(&failure, sock);
                    self.close(now);
                    return;
                }
            }
        }
        if self.shared.borrow().client.close_requested() {
            self.close(now);
        }
    }

    fn close(&mut self, now: i64) {
        self.conn = None;
        self.tx_buf.clear();
        self.tx_offset = 0;
        self.tx_stalled_since = None;
        self.shared.borrow_mut().client.on_closed(now);
    }
}

/// A short or failed write: how much went out (`TEST_WRITE`'s `x`) and why.
struct WriteFailure {
    written: usize,
    total: usize,
    error: io::Error,
}

fn log_write_failure(failure: &WriteFailure, sock: i32) {
    ms_log::log!(
        "write to dvbapi socket failed ({} out of {}), closing socket {}, errno {}, error: {}",
        failure.written,
        failure.total,
        sock,
        ms_log::errno(&failure.error),
        ms_log::strerror(&failure.error)
    );
}

fn flush_tx(
    conn: &mut Stream,
    tx_buf: &mut Vec<u8>,
    tx_offset: &mut usize,
    stalled_since: &mut Option<Instant>,
) -> Result<bool, WriteFailure> {
    while *tx_offset < tx_buf.len() {
        match conn.write(&tx_buf[*tx_offset..]) {
            Ok(0) => {
                return Err(WriteFailure {
                    written: *tx_offset,
                    total: tx_buf.len(),
                    error: io::ErrorKind::WriteZero.into(),
                });
            }
            Ok(n) => {
                *tx_offset += n;
                *stalled_since = None;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                let since = *stalled_since.get_or_insert(now);
                if now.saturating_duration_since(since) > WRITE_TIMEOUT {
                    return Err(WriteFailure {
                        written: *tx_offset,
                        total: tx_buf.len(),
                        error: io::ErrorKind::TimedOut.into(),
                    });
                }
                return Ok(false);
            }
            Err(error) => {
                return Err(WriteFailure {
                    written: *tx_offset,
                    total: tx_buf.len(),
                    error,
                });
            }
        }
    }
    tx_buf.clear();
    *tx_offset = 0;
    *stalled_since = None;
    Ok(true)
}

/// The DVBAPI `SCA_op` (`dvbapi_add_pmt`/`dvbapi_del_pmt`).
struct DvbapiSink {
    shared: Rc<RefCell<DvbapiShared>>,
}

/// Records every offer so the PMT's next CW is re-validated (`disable_cw`, tables.cpp:330).
struct Offering<S> {
    inner: S,
    offered: Rc<RefCell<Vec<(usize, usize)>>>,
}

impl<S> Offering<S> {
    fn new(inner: S, offered: &Rc<RefCell<Vec<(usize, usize)>>>) -> Self {
        Self {
            inner,
            offered: Rc::clone(offered),
        }
    }
}

impl<S: CaSink> CaSink for Offering<S> {
    fn add_pmt(&mut self, service: &CaService, update: bool) -> TablesResult {
        let result = self.inner.add_pmt(service, update);
        self.offered
            .borrow_mut()
            .push((service.adapter, service.pmt_id));
        result
    }

    fn del_pmt(&mut self, service: &CaService) -> TablesResult {
        self.inner.del_pmt(service)
    }

    fn add_pid(&mut self, service: &CaService, pid: i32) -> bool {
        self.inner.add_pid(service, pid)
    }

    fn del_pid(&mut self, service: &CaService, pid: i32) {
        self.inner.del_pid(service, pid);
    }

    fn accepts_service(&self, service: &CaService) -> bool {
        self.inner.accepts_service(service)
    }

    fn close_dev(&mut self, aid: usize) {
        self.inner.close_dev(aid);
    }
}

impl CaSink for DvbapiSink {
    fn add_pmt(&mut self, service: &CaService, update: bool) -> TablesResult {
        let mut shared = self.shared.borrow_mut();
        let now = shared.client.now();
        match shared.client.add_service(service, update, now) {
            Ok(()) => TablesResult::Ok,
            Err(_) => TablesResult::Retry,
        }
    }

    fn del_pmt(&mut self, service: &CaService) -> TablesResult {
        let mut shared = self.shared.borrow_mut();
        let now = shared.client.now();
        shared.client.remove_service(service.pmt_id, now);
        TablesResult::Ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_filter_skips_the_section_length() {
        let mut filter = [0u8; 16];
        let mut mask = [0u8; 16];
        filter[0] = 0x02;
        mask[0] = 0xFF;
        filter[1] = 0x00;
        filter[2] = 0x64;
        mask[1] = 0xFF;
        mask[2] = 0xFF;
        let section = [0x02, 0xB0, 0x20, 0x00, 0x64, 0xC1];
        assert!(match_filter(0, 100, &filter, &mask, 0, &section));
        assert!(!match_filter(
            0,
            100,
            &filter,
            &mask,
            FILTER_REVERSE,
            &section
        ));
        let other = [0x02, 0xB0, 0x20, 0x00, 0x65, 0xC1];
        assert!(!match_filter(0, 100, &filter, &mask, 0, &other));
        assert!(match_filter(0, 100, &[0; 16], &[0; 16], 0, &other));
    }
}

/// The adapter's pid table as `find_pid` sees it: each non-inactive pid, and
/// whether a stream owns it (`!p->sid.empty()`).
fn adapter_pid_table(sched: &Scheduler, aid: usize) -> BTreeMap<u16, bool> {
    sched
        .active_pids(aid as i32)
        .filter_map(|p| Some((u16::try_from(p.pid).ok()?, !p.sids.is_empty())))
        .collect()
}

/// One `dvbapi_sym` key slot (dvbapi.cpp:1122-1201); the channel follows
/// `get_channel_for_key` (dvbapi.cpp:1079-1111).
fn key_state(key: &ms_ca_drivers::dvbapi::Key, sched: &Scheduler) -> KeyState {
    let text = |bytes: &[u8]| {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    };
    let channel = key
        .enabled
        .then(|| sched.pmt(key.pmt_id as i32))
        .flatten()
        .filter(|pmt| pmt.enabled)
        .map(|pmt| KeyChannel {
            name: pmt.name.clone(),
            sid: pmt.sid,
        });
    KeyState {
        enabled: i32::from(key.enabled),
        hops: i32::from(key.hops),
        ecmtime: key.ecm_time,
        pmt_pid: i32::from(key.pmt_pid),
        adapter: key.adapter,
        cardsystem: text(&key.cardsystem),
        reader: text(&key.reader),
        from: text(&key.from),
        protocol: text(&key.protocol),
        channel,
    }
}

#[cfg(test)]
mod wiring_tests {
    use super::*;
    use ms_sched::pmt::{FILTER_CRC, FILTER_PERMANENT};
    use ms_sched::{AdapterConfig, AdapterTuner, TuneError};
    use ms_tuner::{DeliverySystem, TuneParams};

    struct NoTune;

    impl AdapterTuner for NoTune {
        fn tune(&mut self, _params: &TuneParams) -> Result<(), TuneError> {
            Ok(())
        }
    }

    fn sched() -> Scheduler {
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            AdapterConfig::new(DeliverySystem::DvbS2),
            Box::new(NoTune),
        );
        sched
    }

    fn packet(pid: u16, payload: &[u8]) -> Vec<u8> {
        let mut b = vec![0xFF; 188];
        b[..5].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0]);
        b[5..5 + payload.len()].copy_from_slice(payload);
        b
    }

    fn section(mut body: Vec<u8>) -> Vec<u8> {
        let len = body.len() + 1;
        body[1] = 0xB0 | (len >> 8) as u8;
        body[2] = len as u8;
        let crc = crc32_mpeg2(&body);
        body.extend_from_slice(&crc.to_be_bytes());
        body
    }

    fn pat() -> Vec<u8> {
        section(vec![0, 0, 0, 0, 1, 0xC1, 0, 0, 0, 0x64, 0xE1, 0x00])
    }

    fn pmt() -> Vec<u8> {
        section(vec![
            2, 0, 0, 0, 0x64, 0xC1, 0, 0, 0xE1, 0x01, 0xF0, 0x06, //
            9, 4, 0x0B, 0x00, 0xE5, 0x00, //
            2, 0xE1, 0x01, 0xF0, 0,
        ])
    }

    // ca_sym: the CI row shows the CAM name, state and CAIDs of its adapter only.
    #[test]
    fn web_state_reports_the_cam_on_its_adapter() {
        let mut ca = CaRuntime::new(&Options::default());
        let view = DeviceView {
            enabled: true,
            state: 2,
            caids: vec![0x0664],
            ci_name: "Irdeto Access".to_owned(),
            mmi_session: true,
            ..DeviceView::default()
        };
        ca.ca_views.insert(8, view);
        let (slots, keys) = ca.web_state(&sched());
        assert_eq!(slots.len(), MAX_ADAPTERS);
        assert_eq!(
            slots[8],
            Some(CaDeviceState {
                enabled: 1,
                state: 2,
                caids: vec![0x0664],
                ci_name: "Irdeto Access".to_owned(),
                mmi_session: true,
                ..CaDeviceState::default()
            })
        );
        assert!(slots.iter().enumerate().all(|(i, s)| i == 8 || s.is_none()));
        assert!(keys.is_empty(), "no DVBAPI client");
        ca.adapter_removed(8);
        assert!(ca.web_state(&sched()).0[8].is_none());
    }

    #[test]
    fn web_state_maps_mmi_snapshot_for_mmi_json() {
        let mut ca = CaRuntime::new(&Options::default());
        ca.ca_views.insert(
            8,
            DeviceView {
                enabled: true,
                state: 2,
                mmi_session: true,
                menu_open: true,
                mmi: Some(ms_ca_drivers::en50221::MmiSnapshot {
                    kind: ms_ca_drivers::en50221::MmiKind::Menu,
                    open: true,
                    solicited: true,
                    title: "Main".to_owned(),
                    subtitle: "Sub".to_owned(),
                    bottom: "OK".to_owned(),
                    choices: vec!["Status".to_owned()],
                    blind: false,
                    answer_len: 0,
                    text_hash: 0x00ab_cdef_0123_4567,
                    action: "request".to_owned(),
                    seq: 2,
                    updated_ms: 900,
                }),
                ..DeviceView::default()
            },
        );
        let (slots, _) = ca.web_state(&sched());
        let mmi = slots[8]
            .as_ref()
            .and_then(|c| c.mmi.as_ref())
            .expect("mapped mmi");
        assert_eq!(mmi.kind, "menu");
        assert!(mmi.open && mmi.solicited);
        assert_eq!(mmi.text_hash, "00abcdef01234567");
        assert_eq!(mmi.choices, ["Status"]);
        assert_eq!(mmi.seq, 2);
    }

    // dvbapi_sym and get_channel_for_key: a named PMT, an unnamed one and a disabled key.
    #[test]
    fn key_state_resolves_the_channel_like_get_channel_for_key() {
        let mut sched = sched();
        let named = sched.pmt_add(0, 0x409E, 67);
        sched.name_pmt_for_sid(0, 0x409E, -1, "Service 1", "Provider");
        let unnamed = sched.pmt_add(0, 0x2000, 100);
        let key = |pmt_id: i32, enabled: bool| ms_ca_drivers::dvbapi::Key {
            enabled,
            pmt_id: pmt_id as usize,
            adapter: 0,
            pmt_pid: 67,
            hops: 1,
            ecm_time: 250,
            cardsystem: b"Irdeto\0\0".to_vec(),
            reader: b"local".to_vec(),
            ..Default::default()
        };
        let state = key_state(&key(named, true), &sched);
        assert_eq!(
            (state.enabled, state.hops, state.ecmtime, state.pmt_pid),
            (1, 1, 250, 67)
        );
        assert_eq!(
            (state.cardsystem.as_str(), state.reader.as_str()),
            ("Irdeto", "local")
        );
        assert_eq!(
            state.channel,
            Some(KeyChannel {
                name: "Service 1".to_owned(),
                sid: 0x409E
            })
        );
        let state = key_state(&key(unnamed, true), &sched);
        assert_eq!(state.channel.unwrap().name, "", "rendered as SID n");
        assert!(key_state(&key(named, false), &sched).channel.is_none());
    }

    #[test]
    fn router_drops_bad_crc_and_splits_packed_emms() {
        let mut sched = sched();
        let mut router = SectionRouter::default();
        let pat_filter = sched.add_filter(0, 0, FilterTarget::Pat, FILTER_PERMANENT | FILTER_CRC);
        let good = packet(0, &pat());
        assert_eq!(router.feed(&sched, 0, &good), vec![(pat_filter, pat())]);
        let mut bad = pat();
        bad[8] ^= 1;
        assert!(router.feed(&sched, 0, &packet(0, &bad)).is_empty());

        let mut filter = [0u8; 16];
        let mut mask = [0u8; 16];
        filter[0] = 0x82;
        mask[0] = 0xFF;
        let emm = sched.add_filter_mask(0, 0x600, FilterTarget::Other, FILTER_EMM, &filter, &mask);
        let mut payload = vec![0x82, 0x70, 0x02, 0xAA, 0xBB];
        payload.extend_from_slice(&[0x83, 0x70, 0x01, 0xCC]);
        payload.extend_from_slice(&[0x82, 0x70, 0x01, 0xDD]);
        let out = router.feed(&sched, 0, &packet(0x600, &payload));
        assert_eq!(
            out,
            vec![
                (emm, vec![0x82, 0x70, 0x02, 0xAA, 0xBB]),
                (emm, vec![0x82, 0x70, 0x01, 0xDD]),
            ],
            "every matching EMM of the payload is delivered"
        );
    }

    #[test]
    fn claims_reach_the_descrambler_as_a_diff() {
        let mut sched = sched();
        let mut ca = CaRuntime::new(&Options::default());
        let (tx, rx) = mpsc::channel();
        ca.adapters.insert(
            0,
            AdapterCa {
                descrambler: tx,
                services: BTreeMap::new(),
                ca_active: false,
                pids_all: false,
                stats: DescramblerStats::default(),
                pending_stats: None,
                stats_generations: BTreeMap::new(),
                pid_table: Vec::new(),
            },
        );
        for pid in [0, 0x100, 0x101] {
            sched.mark_pid_add(0, 1, pid);
        }
        sched.post_tune_adapter(0);
        let packets = [packet(0, &pat()), packet(0x100, &pmt())].concat();
        ca.on_table_packets(&mut sched, &[], 0, 0, &packets);
        let commands: Vec<DescramblerCommand> = rx.try_iter().collect();
        assert!(
            commands.iter().any(|c| matches!(
                c,
                DescramblerCommand::UpdatePids { pids, .. } if pids == &[0x101]
            )),
            "the running PMT's claim must be pushed"
        );
        // The same state again sends nothing.
        ca.after_scheduler(&mut sched, &[]);
        assert_eq!(rx.try_iter().count(), 0);
        // The client leaves: the PMT stops and its service goes away.
        for pid in [0x100, 0x101] {
            sched.unmark_pid(0, 1, pid);
        }
        sched.update_adapter_pids(0);
        ca.after_scheduler(&mut sched, &[]);
        let commands: Vec<DescramblerCommand> = rx.try_iter().collect();
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, DescramblerCommand::RemoveService { .. }))
        );
    }

    fn ca_with_descrambler() -> (CaRuntime, Receiver<DescramblerCommand>) {
        let mut ca = CaRuntime::new(&Options::default());
        let (tx, rx) = mpsc::channel();
        ca.adapters.insert(
            0,
            AdapterCa {
                descrambler: tx,
                services: BTreeMap::new(),
                ca_active: false,
                pids_all: false,
                stats: DescramblerStats::default(),
                pending_stats: None,
                stats_generations: BTreeMap::new(),
                pid_table: Vec::new(),
            },
        );
        (ca, rx)
    }

    fn ca_with_dvbca() -> (CaRuntime, Receiver<DescramblerCommand>) {
        let (mut ca, rx) = ca_with_descrambler();
        let (_notices, notices_rx) = mpsc::channel();
        ca.dvbca = Some(DvbcaState {
            dvbca: Rc::new(Dvbca::from_notices(notices_rx)),
            caids: Rc::new(RefCell::new(BTreeMap::new())),
            pending: PendingOffers::default(),
            ca_id: 0,
            requested: None,
        });
        (ca, rx)
    }

    fn start_pmt(sched: &mut Scheduler, sid: i32, pmt_pid: i32, pids: &[i32]) -> i32 {
        let id = sched.pmt_add(0, sid, pmt_pid);
        for &pid in pids {
            assert_eq!(sched.mark_pid_add(0, 1, pid), 0);
            sched.find_pid_mut(0, pid).unwrap().pmt = id;
        }
        sched.pmt_slot_mut(id).unwrap().state = PmtState::Running;
        id
    }

    #[test]
    fn reused_pmt_id_drops_old_cw_slots() {
        for same_sid in [true, false] {
            let mut sched = sched();
            let (mut ca, rx) = ca_with_descrambler();
            let old = start_pmt(&mut sched, 100, 0x100, &[0x101]);
            let old_gen = sched.pmt(old).unwrap().generation;
            ca.sync_adapter(&sched, 0);
            let _: Vec<_> = rx.try_iter().collect();

            // A version update keeps the generation: only UpdatePids.
            sched.unmark_pid(0, 1, 0x101);
            assert_eq!(sched.mark_pid_add(0, 1, 0x102), 0);
            sched.find_pid_mut(0, 0x102).unwrap().pmt = old;
            sched.pmt_slot_mut(old).unwrap().state = PmtState::Running;
            ca.sync_adapter(&sched, 0);
            let commands: Vec<_> = rx.try_iter().collect();
            assert!(
                commands.iter().any(|c| matches!(
                    c,
                    DescramblerCommand::UpdatePids { pmt_id, pids }
                        if *pmt_id == old as usize && pids == &[0x102]
                )),
                "version update should send UpdatePids"
            );
            assert!(
                !commands
                    .iter()
                    .any(|c| matches!(c, DescramblerCommand::RemoveService { .. })),
                "version update must not remove the service"
            );

            // Reuse the id: a new generation must clear the old CW slots.
            sched.unmark_pid(0, 1, 0x102);
            sched.pmt_del(old);
            // Same SID re-adds the same program with identical pids, the case with no other signal.
            let (sid, pid) = if same_sid { (100, 0x102) } else { (200, 0x103) };
            let reused = start_pmt(&mut sched, sid, 0x200, &[pid]);
            assert_eq!(reused, old, "the freed id should be reused");
            assert_ne!(
                sched.pmt(reused).unwrap().generation,
                old_gen,
                "a reused id gets a new generation"
            );
            ca.sync_adapter(&sched, 0);
            let commands: Vec<_> = rx.try_iter().collect();
            let remove = commands.iter().position(|c| {
                matches!(c, DescramblerCommand::RemoveService { pmt_id } if *pmt_id == old as usize)
            });
            let update = commands.iter().position(|c| {
                matches!(
                    c,
                    DescramblerCommand::UpdatePids { pmt_id, pids }
                        if *pmt_id == old as usize && pids == &[pid as u16]
                )
            });
            let removes = commands
                .iter()
                .filter(|c| matches!(c, DescramblerCommand::RemoveService { .. }))
                .count();
            assert_eq!(removes, 1, "reused id should RemoveService once");
            assert!(update.is_some(), "reused id should get UpdatePids");
            assert!(
                remove < update,
                "RemoveService must come before the new-id commands"
            );
        }
    }

    #[test]
    fn stale_cckey_notice_is_dropped_after_pmt_reuse() {
        use ms_ca_drivers::en50221::device::CcKeyBytes;
        let mut sched = sched();
        let (mut ca, rx) = ca_with_dvbca();
        let old = sched.pmt_add(0, 100, 0x100);
        let old_gen = sched.pmt(old).unwrap().generation;
        sched.pmt_del(old);
        let reused = sched.pmt_add(0, 200, 0x200);
        assert_eq!(reused, old, "the freed id should be reused");

        ca.handle_notice_for_test(
            &mut sched,
            Notice::CcKey {
                pmt_ids: vec![(old as usize, old_gen)],
                parity: 0,
                key: CcKeyBytes([0x11; 16]),
                iv: CcKeyBytes([0x22; 16]),
                expiry_s: 3720,
            },
        );
        assert!(
            !rx.try_iter()
                .any(|c| matches!(c, DescramblerCommand::CwWithIv { .. })),
            "a key for the old generation must not reach the reused slot"
        );

        let new_gen = sched.pmt(reused).unwrap().generation;
        ca.handle_notice_for_test(
            &mut sched,
            Notice::CcKey {
                pmt_ids: vec![(reused as usize, new_gen)],
                parity: 0,
                key: CcKeyBytes([0x33; 16]),
                iv: CcKeyBytes([0x44; 16]),
                expiry_s: 3720,
            },
        );
        assert!(
            rx.try_iter().any(|c| matches!(
                c,
                DescramblerCommand::CwWithIv { pmt_id, .. } if pmt_id == reused as usize
            )),
            "a key for the current generation still applies"
        );
    }

    #[test]
    fn stale_released_notice_keeps_the_reused_pmts_masks() {
        let mut sched = sched();
        let (mut ca, rx) = ca_with_dvbca();
        let old = sched.pmt_add(0, 100, 0x100);
        let old_gen = sched.pmt(old).unwrap().generation;
        sched.pmt_del(old);
        let reused = sched.pmt_add(0, 200, 0x200);
        assert_eq!(reused, old, "the freed id should be reused");
        {
            let pmt = sched.pmt_slot_mut(reused).unwrap();
            pmt.ca_mask = 1;
            pmt.ca_registered_mask = 1;
            pmt.disabled_ca_mask = 1;
        }

        ca.handle_notice_for_test(&mut sched, Notice::Released(vec![(old, old_gen)]));
        let pmt = sched.pmt(reused).unwrap();
        assert_eq!((pmt.ca_mask, pmt.ca_registered_mask), (1, 1));
        assert!(
            !rx.try_iter()
                .any(|c| matches!(c, DescramblerCommand::DisableCw { .. })),
            "a release for the old generation must not touch the reused slot"
        );

        let new_gen = sched.pmt(reused).unwrap().generation;
        ca.handle_notice_for_test(&mut sched, Notice::Released(vec![(reused, new_gen)]));
        let pmt = sched.pmt(reused).unwrap();
        assert_eq!((pmt.ca_mask, pmt.ca_registered_mask), (0, 0));
        assert!(
            rx.try_iter().any(|c| matches!(
                c,
                DescramblerCommand::DisableCw { pmt_id } if pmt_id == reused as usize
            )),
            "a release for the current generation applies"
        );
    }

    #[test]
    fn stale_disable_cws_notice_is_dropped_after_pmt_reuse() {
        let mut sched = sched();
        let (mut ca, rx) = ca_with_dvbca();
        let old = sched.pmt_add(0, 100, 0x100);
        let old_gen = sched.pmt(old).unwrap().generation;
        sched.pmt_del(old);
        let reused = sched.pmt_add(0, 200, 0x200);
        assert_eq!(reused, old, "the freed id should be reused");

        ca.handle_notice_for_test(
            &mut sched,
            Notice::DisableCws(vec![(old as usize, old_gen)]),
        );
        assert!(
            !rx.try_iter()
                .any(|c| matches!(c, DescramblerCommand::DisableCw { .. })),
            "a disable for the old generation must not reach the reused slot"
        );

        let new_gen = sched.pmt(reused).unwrap().generation;
        ca.handle_notice_for_test(
            &mut sched,
            Notice::DisableCws(vec![(reused as usize, new_gen)]),
        );
        assert!(
            rx.try_iter().any(|c| matches!(
                c,
                DescramblerCommand::DisableCw { pmt_id } if pmt_id == reused as usize
            )),
            "a disable for the current generation applies"
        );
    }

    // F5-3: a stats reply from before a PMT slot was reused must not restart
    // the replacement service.
    #[test]
    fn stale_stats_across_pmt_reuse_do_not_restart_the_new_service() {
        use ms_ca::{CaDriver, CapmtDiff, CapmtOp};
        use ms_ca_drivers::descramble::ServiceStats;
        use ms_ca_drivers::dvbapi::proto;

        let opts = Options {
            dvbapi_host: "127.0.0.1".to_owned(),
            dvbapi_port: 9000,
            ..Options::default()
        };
        let mut sched = sched();
        let mut ca = CaRuntime::new(&opts);
        let old = sched.pmt_add(0, 0x100, 0x200);
        sched.pmt_slot_mut(old).unwrap().state = PmtState::Running;
        let old_generation = sched.pmt(old).unwrap().generation;

        let (descrambler, _rx) = mpsc::channel();
        ca.adapters.insert(
            0,
            AdapterCa {
                descrambler,
                services: BTreeMap::new(),
                ca_active: false,
                pids_all: false,
                stats: DescramblerStats::default(),
                pending_stats: None,
                stats_generations: BTreeMap::new(),
                pid_table: Vec::new(),
            },
        );

        {
            let dvbapi = ca.dvbapi.as_mut().unwrap();
            let mut shared = dvbapi.shared.borrow_mut();
            shared.client.on_connected(1000);
            let mut info = proto::DVBAPI_SERVER_INFO.to_be_bytes().to_vec();
            info.extend_from_slice(&2u16.to_be_bytes());
            let text = b"OSCam v1.20, build r11720 (x86_64-linux)";
            info.push(text.len() as u8);
            info.extend_from_slice(text);
            shared.client.on_data(&info, 1000);
            assert_eq!(shared.client.next_event(), Some(CaEvent::Ready));
            let diff = CapmtDiff {
                ops: vec![CapmtOp::Add(CaService {
                    pmt_id: old as usize,
                    adapter: 0,
                    sid: 0x100,
                    pmt_pid: 0x200,
                    ..CaService::default()
                })],
            };
            shared.client.apply(&diff).unwrap();
        }

        // The slot is deleted and reused, bumping its generation.
        sched.pmt_del(old);
        let reused = sched.pmt_add(0, 0x200, 0x300);
        assert_eq!(reused, old, "the PMT id is reused");
        sched.pmt_slot_mut(reused).unwrap().state = PmtState::Running;
        assert_ne!(sched.pmt(reused).unwrap().generation, old_generation);

        // The reply to the query sent before the reuse arrives now.
        let (tx, rx) = mpsc::channel();
        tx.send(DescramblerStats {
            services: vec![ServiceStats {
                pmt_id: old as usize,
                last_decrypt_ok: 1000,
                last_scrambled_pkt: 19500,
                parity: 0,
                cw: None,
            }],
            ..DescramblerStats::default()
        })
        .unwrap();
        let adapter = ca.adapters.get_mut(&0).unwrap();
        adapter.pending_stats = Some((rx, BTreeMap::from([(old as usize, old_generation)])));
        ca.collect_stats();
        assert_eq!(
            ca.adapters[&0].stats_generations.get(&(old as usize)),
            Some(&old_generation)
        );

        ca.watchdog(&sched, 20_000);
        // New scrambled packets keep the stall window open.
        ca.adapters.get_mut(&0).unwrap().stats.services[0].last_scrambled_pkt = 23_000;
        ca.watchdog(&sched, 23_500);
        let mut shared = ca.dvbapi.as_ref().unwrap().shared.borrow_mut();
        assert!(
            !matches!(shared.client.next_event(), Some(CaEvent::Restart { .. })),
            "stale stats must not restart the replacement PMT"
        );
    }

    #[test]
    fn stale_dvbapi_filter_ids_are_forgotten() {
        let opts = Options {
            dvbapi_host: "127.0.0.1".to_owned(),
            dvbapi_port: 9000,
            ..Options::default()
        };
        let mut sched = sched();
        let mut ca = CaRuntime::new(&opts);
        let fid = sched.add_filter(0, 0x500, FilterTarget::Other, FILTER_ADD_REMOVE);
        let dvbapi = ca.dvbapi.as_mut().unwrap();
        dvbapi.filters.insert(fid, FilterId(7));
        dvbapi.filter_owner.insert(fid, (0, 0x500));
        dvbapi.by_id.insert(FilterId(7), fid);
        ca.after_scheduler(&mut sched, &[]);
        assert!(ca.dvbapi.as_ref().unwrap().filters.contains_key(&fid));
        // A tune drops non-permanent filters and the slot is reused elsewhere.
        sched.del_filter(fid);
        let reused = sched.add_filter(0, 0x700, FilterTarget::Other, 0);
        assert_eq!(reused, fid);
        ca.after_scheduler(&mut sched, &[]);
        let dvbapi = ca.dvbapi.as_ref().unwrap();
        assert!(dvbapi.filters.is_empty() && dvbapi.by_id.is_empty());
    }

    // send_cw_to_all_pmts: the worker's CI+ key reaches the descrambler of the
    // adapter holding the PMT, with its IV (DDCI CI-side PMTs included).
    #[test]
    fn ciplus_keys_reach_the_pmts_adapter_descrambler() {
        use ms_ca_drivers::en50221::device::CcKeyBytes;
        let mut sched = sched();
        let pmt_id = sched.pmt_add(0, 0x64, 0x100);
        let mut ca = CaRuntime::new(&Options::default());
        let (tx, rx) = mpsc::channel();
        ca.adapters.insert(
            0,
            AdapterCa {
                descrambler: tx,
                services: BTreeMap::new(),
                ca_active: false,
                pids_all: false,
                stats: DescramblerStats::default(),
                pending_stats: None,
                stats_generations: BTreeMap::new(),
                pid_table: Vec::new(),
            },
        );
        let (notices, notices_rx) = mpsc::channel();
        ca.dvbca = Some(DvbcaState {
            dvbca: Rc::new(Dvbca::from_notices(notices_rx)),
            caids: Rc::new(RefCell::new(BTreeMap::new())),
            pending: PendingOffers::default(),
            ca_id: 0,
            requested: None,
        });
        notices
            .send(Notice::CcKey {
                pmt_ids: vec![(pmt_id as usize, sched.pmt(pmt_id).unwrap().generation)],
                parity: 1,
                key: CcKeyBytes([0x11; 16]),
                iv: CcKeyBytes([0x22; 16]),
                expiry_s: 3720,
            })
            .unwrap();
        ca.dvbca_notices(&mut sched);
        let commands: Vec<DescramblerCommand> = rx.try_iter().collect();
        let key = commands.iter().find_map(|command| match command {
            DescramblerCommand::CwWithIv {
                pmt_id: id,
                algo,
                parity,
                cw,
                iv,
                expiry_s,
                redact,
            } => Some((*id, *algo, *parity, cw, iv, *expiry_s, *redact)),
            _ => None,
        });
        let (id, algo, parity, cw, iv, expiry, redact) = key.expect("a CwWithIv command");
        assert_eq!(id, pmt_id as usize);
        assert_eq!(algo, CwAlgo::Aes128Cbc);
        assert_eq!(parity, 1);
        assert!(cw.as_slice() == [0x11; 16], "the key bytes");
        assert!(*iv == [0x22; 16], "the IV bytes");
        assert_eq!(expiry, 3720, "the 62 minute lifetime");
        assert!(redact, "the CW dump must hide the bytes");
    }

    // disable_cws_for_all_pmts: a DisableCw for the PMT's adapter descrambler.
    #[test]
    fn ciplus_disable_reaches_the_pmts_adapter_descrambler() {
        let mut sched = sched();
        let pmt_id = sched.pmt_add(0, 0x64, 0x100);
        let mut ca = CaRuntime::new(&Options::default());
        let (tx, rx) = mpsc::channel();
        ca.adapters.insert(
            0,
            AdapterCa {
                descrambler: tx,
                services: BTreeMap::new(),
                ca_active: false,
                pids_all: false,
                stats: DescramblerStats::default(),
                pending_stats: None,
                stats_generations: BTreeMap::new(),
                pid_table: Vec::new(),
            },
        );
        let (notices, notices_rx) = mpsc::channel();
        ca.dvbca = Some(DvbcaState {
            dvbca: Rc::new(Dvbca::from_notices(notices_rx)),
            caids: Rc::new(RefCell::new(BTreeMap::new())),
            pending: PendingOffers::default(),
            ca_id: 0,
            requested: None,
        });
        notices
            .send(Notice::DisableCws(vec![(
                pmt_id as usize,
                sched.pmt(pmt_id).unwrap().generation,
            )]))
            .unwrap();
        ca.dvbca_notices(&mut sched);
        let commands: Vec<DescramblerCommand> = rx.try_iter().collect();
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, DescramblerCommand::DisableCw { pmt_id: id } if *id == pmt_id as usize)),
            "disable_cws_for_all_pmts"
        );
    }
}

#[cfg(test)]
mod ci_stage_tests {
    use super::*;
    use ms_ca::CwAlgo;
    use ms_ca_drivers::ddci::CiWriter;
    use ms_ca_drivers::descramble::aes::Aes128;

    struct Sink;

    impl CiWriter for Sink {
        fn writev(&mut self, iov: &[&[u8]]) -> isize {
            iov.iter().map(|part| part.len()).sum::<usize>() as isize
        }
    }

    // A PMT read while the DDCI CAM initialises, at start or on a reconnect, is retried as in
    // C++ (dvbca_init_dev runs before any PMT; ca_teardown resets the state).
    #[test]
    fn a_pmt_before_the_ddci_cam_is_ready_is_retried() {
        let mut sched = Scheduler::new();
        let mut ca = CaRuntime::new(&Options::default());
        let (notices, notices_rx) = mpsc::channel();
        ca.dvbca = Some(DvbcaState {
            dvbca: Rc::new(Dvbca::from_notices(notices_rx)),
            caids: Rc::new(RefCell::new(BTreeMap::new())),
            pending: PendingOffers::default(),
            ca_id: 0,
            requested: None,
        });
        let hub = DdciHub::new();
        ca.attach_ddci(&mut sched, hub.clone());
        hub.open_device(8, Box::new(Sink), false);
        hub.lock().ddci.create_adapter(2);
        let mut program = ms_ca::Program {
            id: 8,
            adapter: 2,
            sid: 0x4286,
            pid: 0x100,
            ..ms_ca::Program::default()
        };
        program.add_caid(0x0B00, 0x500, &[]);
        assert!(
            !hub.lock().ddci.is_ca_initializing(8),
            "nothing requested yet"
        );

        ca.dvbca_init_dev(AdapterInfo::ci(8, 0, 0));
        assert!(hub.lock().ddci.is_ca_initializing(8));
        assert_eq!(
            hub.lock().ddci.process_pmt(2, &program, false),
            TablesResult::Retry,
            "an early PMT waits for the CAM"
        );
        // A non-DDCI adapter is not touched.
        ca.dvbca_init_dev(AdapterInfo::dvb(3, 3, 0));
        assert!(!hub.lock().ddci.cams.contains_key(&3));

        // CA_INFO makes it ready; a teardown or a closed CA session makes it initialising again.
        let ready = |state| {
            Notice::State(
                8,
                DeviceView {
                    enabled: true,
                    state,
                    ..DeviceView::default()
                },
            )
        };
        notices.send(Notice::Caids(8, vec![0x0B00])).unwrap();
        notices.send(ready(2)).unwrap();
        ca.dvbca_notices(&mut sched);
        assert!(!hub.lock().ddci.is_ca_initializing(8), "CA_INFO arrived");
        for state in [0, 1] {
            notices.send(ready(state)).unwrap();
            ca.dvbca_notices(&mut sched);
            assert!(hub.lock().ddci.is_ca_initializing(8), "state {state}");
            program.id += 1;
            assert_eq!(
                hub.lock().ddci.process_pmt(2, &program, false),
                TablesResult::Retry,
                "a PMT during the reconnect waits, state {state}"
            );
            notices.send(Notice::Caids(8, vec![0x0B00])).unwrap();
            ca.dvbca_notices(&mut sched);
            assert!(!hub.lock().ddci.is_ca_initializing(8), "ready again");
        }

        // Stale InitFailed from an earlier init attempt is ignored; current init clears enabled.
        notices.send(Notice::InitFailed(8, 0)).unwrap();
        ca.dvbca_notices(&mut sched);
        assert!(hub.lock().ddci.cams[&8].enabled);
        notices.send(Notice::InitFailed(8, 1)).unwrap();
        ca.dvbca_notices(&mut sched);
        assert!(!hub.lock().ddci.cams[&8].enabled);
        assert!(!hub.lock().ddci.is_ca_initializing(8));
    }

    // ddci_read_sec_data: read_dmx decrypts the CAM output on the CI adapter
    // (pmt_decrypt_stream) before fifo_push_force hands it to the tuners.
    #[test]
    fn ci_adapter_decrypts_before_the_fifo() {
        const PID: u16 = 0x101;
        const PMT: usize = 7;
        let key = [0x11u8; 16];
        let mut sched = Scheduler::new();
        let mut ca = CaRuntime::new(&Options::default());
        let hub = DdciHub::new();
        ca.attach_ddci(&mut sched, hub.clone());
        hub.open_device(1, Box::new(Sink), false);
        let mut stages = ca.ci_stages(1);
        assert_eq!(stages.len(), 2, "descrambler, then the FIFO capture");
        let descrambler = ca
            .adapters
            .get(&1)
            .expect("CI adapter descrambler")
            .descrambler
            .clone();
        for command in [
            DescramblerCommand::AddService {
                pmt_id: PMT,
                pids: vec![PID],
            },
            DescramblerCommand::SetCaActive(true),
            DescramblerCommand::Ca(CaEvent::ControlWord {
                pmt_id: PMT,
                algo: CwAlgo::Aes128Cbc,
                parity: 0,
                cw: key.to_vec(),
                icam_ecm: 0,
            }),
        ] {
            descrambler.send(command).unwrap();
        }

        let mut clear = vec![0u8; 188];
        clear[..4].copy_from_slice(&[0x47, (PID >> 8) as u8, PID as u8, 0x10]);
        for (i, b) in clear[4..].iter_mut().enumerate() {
            *b = i as u8;
        }
        let mut scrambled = clear.clone();
        scrambled[3] = 0x90;
        Aes128::new(&key).encrypt_cbc(&[0; 16], &mut scrambled[4..4 + 176]);
        let mut buf: Vec<u8> = std::iter::repeat_n(scrambled, 64).flatten().collect();
        for stage in stages.iter_mut() {
            stage.process(&mut buf);
        }

        let state = hub.lock();
        let device = &state.ddci.devices[&1];
        let mut fifo = vec![0u8; buf.len()];
        let mut read = 0;
        assert_eq!(device.fifo.pop_offset(&mut fifo, &mut read, 0), buf.len());
        for packet in fifo.chunks(188) {
            assert_eq!(
                packet,
                clear.as_slice(),
                "the FIFO gets the decrypted packet"
            );
        }
    }

    // --cam-ecm-trace (diag-log only) turns the hub's ECM/EMM counters on; the window drains them.
    #[test]
    fn cam_ecm_trace_turns_the_hub_counters_on() {
        for on in [false, true] {
            let opts = Options {
                cam_ecm_trace: on,
                ..Options::default()
            };
            let mut sched = Scheduler::new();
            let mut ca = CaRuntime::new(&opts);
            let hub = DdciHub::new();
            ca.attach_ddci(&mut sched, hub.clone());
            let traced = hub.lock().ddci.table_trace.is_some();
            assert_eq!(traced, on && cfg!(feature = "diag-log"));
            if traced {
                ca.diag_tables();
                assert!(
                    hub.lock().ddci.table_trace.is_some(),
                    "a drain keeps the trace"
                );
            }
        }
    }

    // --ddci-capture hands the CA worker the tap's APDU hook.
    #[cfg(feature = "diag-log")]
    #[test]
    fn ddci_capture_gives_the_worker_an_apdu_hook() {
        let dir = std::env::temp_dir().join(format!("ms-apdu-hook-{}", std::process::id()));
        let opts = Options {
            ddci_capture: Some(dir.to_string_lossy().into_owned()),
            ..Options::default()
        };
        assert!(format!("{:?}", CaRuntime::new(&opts).dvbca_settings()).contains("ApduHook"));
        let plain = CaRuntime::new(&Options::default()).dvbca_settings();
        assert!(!format!("{plain:?}").contains("ApduHook"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ddci.cpp:1678 sets drop_encrypted = 0: packets the CAM left scrambled
    // reach the tuners unchanged, for another CA to decrypt.
    #[test]
    fn ci_adapter_keeps_packets_it_cannot_decrypt() {
        const PID: u16 = 0x102;
        let mut sched = Scheduler::new();
        let mut ca = CaRuntime::new(&Options::default());
        let hub = DdciHub::new();
        ca.attach_ddci(&mut sched, hub.clone());
        hub.open_device(1, Box::new(Sink), false);
        let mut stages = ca.ci_stages(1);
        let descrambler = ca.adapters.get(&1).unwrap().descrambler.clone();
        for command in [
            DescramblerCommand::AddService {
                pmt_id: 3,
                pids: vec![PID],
            },
            DescramblerCommand::SetCaActive(true),
        ] {
            descrambler.send(command).unwrap();
        }
        let mut scrambled = vec![0xA5u8; 188];
        scrambled[..4].copy_from_slice(&[0x47, (PID >> 8) as u8, PID as u8, 0x90]);
        let mut buf: Vec<u8> = std::iter::repeat_n(scrambled.clone(), 16)
            .flatten()
            .collect();
        for stage in stages.iter_mut() {
            stage.process(&mut buf);
        }
        let state = hub.lock();
        let mut fifo = vec![0u8; buf.len()];
        let mut read = 0;
        assert_eq!(
            state.ddci.devices[&1]
                .fifo
                .pop_offset(&mut fifo, &mut read, 0),
            buf.len()
        );
        for packet in fifo.chunks(188) {
            assert_eq!(packet, scrambled.as_slice(), "not nulled");
        }
    }

    // `--cam-recovery` asks the CI adapter's descrambler for per-pid totals, and only then.
    #[test]
    fn ci_stage_reports_pid_totals_only_with_cam_recovery() {
        const PID: u16 = 0x103;
        for (recovery_s, expected) in [(0, Vec::new()), (10, vec![(PID, 1, 0)])] {
            let opts = Options {
                cam_recovery: recovery_s,
                ..Options::default()
            };
            let mut sched = Scheduler::new();
            let mut ca = CaRuntime::new(&opts);
            let hub = DdciHub::new();
            ca.attach_ddci(&mut sched, hub.clone());
            hub.open_device(1, Box::new(Sink), false);
            let mut stages = ca.ci_stages(1);
            let descrambler = ca.adapters.get(&1).unwrap().descrambler.clone();
            descrambler
                .send(DescramblerCommand::SetCaActive(true))
                .unwrap();
            let mut packet = vec![0u8; 188];
            packet[..4].copy_from_slice(&[0x47, (PID >> 8) as u8, PID as u8, 0x90]);
            stages[0].process(&mut packet);
            let (reply, rx) = mpsc::channel();
            descrambler.send(DescramblerCommand::Query(reply)).unwrap();
            stages[0].process(&mut []);
            assert_eq!(
                rx.recv().unwrap().pid_totals,
                expected,
                "--cam-recovery {recovery_s} s"
            );
        }
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;
    use crate::dvbca::WindowRecorder;
    use ms_sched::{AdapterConfig, AdapterTuner, TuneError};
    use ms_tuner::{DeliverySystem, TuneParams};

    // `--cam-recovery`: the first sample seeds the baseline, a window is the change
    // since the previous sample, and counters that went back restart the baseline.
    #[test]
    fn windows_are_the_change_since_the_previous_sample() {
        let mut ca = CaRuntime::new(&Options::default());
        assert_eq!(
            ca.window_sample(1, 100, 10, 1_000),
            None,
            "the first sample seeds"
        );
        assert_eq!(ca.window_sample(1, 150, 40, 11_000), Some((50, 30, 10_000)));
        assert_eq!(
            ca.window_sample(1, 20, 5, 21_000),
            None,
            "a restarted descrambler reseeds"
        );
        assert_eq!(ca.window_sample(1, 25, 9, 31_000), Some((5, 4, 10_000)));
    }

    /// A scheduler whose adapters are all CI adapters.
    fn ci_sched(aids: &[usize]) -> Scheduler {
        struct NoTune;
        impl AdapterTuner for NoTune {
            fn tune(&mut self, _params: &TuneParams) -> Result<(), TuneError> {
                Ok(())
            }
        }
        let mut sched = Scheduler::new();
        for &aid in aids {
            let mut config = AdapterConfig::new(DeliverySystem::DvbS2);
            config.adapter_type = AdapterType::Ci;
            sched.add_adapter(aid, config, Box::new(NoTune));
        }
        sched
    }

    /// Sets the descrambler counters `decrypt_windows` reads for `aid`.
    fn set_counters(ca: &mut CaRuntime, aid: usize, dec_err: u64, clear_pkts: u64) {
        let (descrambler, _rx) = mpsc::channel();
        let adapter = ca.adapters.entry(aid).or_insert_with(|| AdapterCa {
            descrambler,
            services: BTreeMap::new(),
            ca_active: false,
            pids_all: false,
            stats: DescramblerStats::default(),
            pending_stats: None,
            stats_generations: BTreeMap::new(),
            pid_table: Vec::new(),
        });
        adapter.stats.dec_err = dec_err;
        adapter.stats.clear_pkts = clear_pkts;
    }

    /// A runtime whose CAM link records the windows it reports, with `--cam-recovery` at `cam_recovery_ms`.
    fn recording_runtime(cam_recovery_ms: i64) -> (CaRuntime, WindowRecorder) {
        let mut ca = CaRuntime::new(&Options::default());
        ca.dvbca_settings.cam_recovery_ms = cam_recovery_ms;
        let (dvbca, recorder) = Dvbca::recording();
        ca.dvbca = Some(DvbcaState {
            dvbca: Rc::new(dvbca),
            caids: Rc::new(RefCell::new(BTreeMap::new())),
            pending: PendingOffers::default(),
            ca_id: 0,
            requested: None,
        });
        (ca, recorder)
    }

    // `--cam-recovery` off: no window reaches the CAM, while the same counters do with it on.
    #[test]
    fn decrypt_windows_report_nothing_when_cam_recovery_is_off() {
        let sched = ci_sched(&[1]);
        for (cam_recovery_ms, expected) in [(0, 0), (-5_000, 0), (10_000, 1)] {
            let (mut ca, recorder) = recording_runtime(cam_recovery_ms);
            set_counters(&mut ca, 1, 0, 0);
            ca.decrypt_windows(&sched, &[], 1_000);
            set_counters(&mut ca, 1, 50_000, 0);
            ca.decrypt_windows(&sched, &[], 11_000);
            assert_eq!(
                recorder.windows().len(),
                expected,
                "--cam-recovery {cam_recovery_ms} ms"
            );
        }
    }

    // The packet delta counts both scrambled and clear packets since the last window.
    #[test]
    fn decrypt_deltas_add_clear_packets_to_errors() {
        let mut ca = CaRuntime::new(&Options::default());
        assert_eq!(ca.decrypt_deltas(1, 100, 900), (100, 1_000));
        assert_eq!(ca.decrypt_deltas(1, 130, 1_050), (30, 180));
        // Counters that went back (a descrambler restart) report nothing and reseed.
        assert_eq!(ca.decrypt_deltas(1, 10, 20), (0, 0));
        assert_eq!(ca.decrypt_deltas(1, 15, 50), (5, 35));
        assert_eq!(
            ca.decrypt_deltas(2, 7, 3),
            (7, 10),
            "adapter 2 has its own baseline"
        );
    }

    // Each CI adapter has its own baseline, so two adapters' windows do not mix.
    #[test]
    fn decrypt_windows_keep_each_adapters_window_apart() {
        let sched = ci_sched(&[1, 2]);
        let (mut ca, recorder) = recording_runtime(10_000);
        set_counters(&mut ca, 1, 0, 0);
        set_counters(&mut ca, 2, 0, 0);
        ca.decrypt_windows(&sched, &[], 1_000);
        set_counters(&mut ca, 1, 3_000, 40);
        set_counters(&mut ca, 2, 7_000, 90);
        ca.decrypt_windows(&sched, &[], 11_000);
        assert_eq!(
            recorder.windows(),
            vec![(1, 3_000, 40, 10_000), (2, 7_000, 90, 10_000)]
        );
    }

    /// Sets the cumulative pid totals `decrypt_windows` reads for `aid`.
    fn set_pid_totals(ca: &mut CaRuntime, aid: usize, totals: Vec<(u16, u64, u64)>) {
        set_counters(ca, aid, 0, 0);
        ca.adapters.get_mut(&aid).unwrap().stats.pid_totals = totals;
    }

    /// A runtime with a DDCI link to `hub`.
    fn ddci_runtime(cam_recovery_ms: i64, hub: DdciHub) -> (CaRuntime, WindowRecorder) {
        let (mut ca, recorder) = recording_runtime(cam_recovery_ms);
        ca.ddci = Some(DdciLink {
            hub,
            ca_id: 0,
            mirrored: BTreeSet::new(),
            cat_filters: BTreeMap::new(),
        });
        (ca, recorder)
    }

    /// A CI adapter 0 with a DDCI device 0 mirroring one scheduler PMT on adapter 4.
    fn ddci_window_sched() -> (DdciHub, Scheduler) {
        use ms_ca_drivers::ddci::{DdciDevice, Mapping};

        struct NoTune;
        impl AdapterTuner for NoTune {
            fn tune(&mut self, _params: &TuneParams) -> Result<(), TuneError> {
                Ok(())
            }
        }
        let hub = DdciHub::new();
        let mut device = DdciDevice::new(0, 1);
        device.clear_slots();
        let source_pmt = 0;
        device.pmt[0].id = source_pmt;
        for (pid, ddci_pid) in [(601, 1301), (602, 1302)] {
            device.mapping.insert(
                (4, pid),
                Mapping {
                    ad: 4,
                    pid,
                    ddci_pid,
                    ddci: 0,
                    rewrite: false,
                    pmt: BTreeSet::from([source_pmt]),
                    filter_id: None,
                    pid_added: false,
                },
            );
        }
        hub.lock().ddci.devices.insert(0, device);

        let mut sched = Scheduler::new();
        let mut ci = AdapterConfig::new(DeliverySystem::DvbS2);
        ci.adapter_type = AdapterType::Ci;
        sched.add_adapter(0, ci, Box::new(NoTune));
        let mut dvb = AdapterConfig::new(DeliverySystem::DvbS2);
        dvb.adapter_type = AdapterType::Dvb;
        sched.add_adapter(4, dvb, Box::new(NoTune));
        let id = sched.pmt_add(4, 0x1234, 0x100);
        assert_eq!(id, source_pmt);
        sched.pmt_add_stream_pid(id, 601, 2, false, true);
        sched.pmt_add_stream_pid(id, 602, 6, true, false);
        (hub, sched)
    }

    // The silent path reports a service window per DDCI device sharing an incrementing seq with ScrambledWindow.
    #[test]
    fn decrypt_windows_report_ddci_service_windows() {
        use ms_ca_drivers::en50221::ServiceWindow;
        let (hub, sched) = ddci_window_sched();
        let (mut ca, recorder) = ddci_runtime(10_000, hub);
        set_pid_totals(&mut ca, 0, vec![(1301, 2_000, 0), (1302, 50, 0)]);
        ca.decrypt_windows(&sched, &[], 1_000);
        set_pid_totals(&mut ca, 0, vec![(1301, 4_000, 0), (1302, 100, 0)]);
        ca.decrypt_windows(&sched, &[], 2_000);
        let scr1 = recorder.windows_with_seq();
        let svc1 = recorder.service_windows_with_seq();
        assert_eq!(scr1.len(), 1);
        assert_eq!(svc1.len(), 1);
        assert_eq!(scr1[0].1, 1);
        assert_eq!(
            scr1[0].1, svc1[0].1,
            "ScrambledWindow and ServiceWindows share seq"
        );
        assert_eq!(
            (svc1[0].0, svc1[0].2, svc1[0].3.as_slice()),
            (
                0,
                1_000,
                &[ServiceWindow {
                    sid: 0x1234,
                    tp_key: None,
                    scrambled: 0,
                    clear: 0,
                    input_healthy: false,
                }][..]
            ),
            "the first window seeds the per-pid totals and fails input_healthy closed without handles"
        );
        set_pid_totals(&mut ca, 0, vec![(1301, 5_000, 0), (1302, 150, 0)]);
        ca.decrypt_windows(&sched, &[], 15_500);
        let scr2 = recorder.windows_with_seq();
        let svc2 = recorder.service_windows_with_seq();
        assert_eq!(scr2.len(), 1);
        assert_eq!(svc2.len(), 1);
        assert_eq!(scr2[0].1, 2, "window seq increments");
        assert_eq!(
            scr2[0].1, svc2[0].1,
            "ScrambledWindow and ServiceWindows share seq"
        );
        assert_eq!(
            (svc2[0].0, svc2[0].2, svc2[0].3.as_slice()),
            (
                0,
                13_500,
                &[ServiceWindow {
                    sid: 0x1234,
                    tp_key: None,
                    scrambled: 1_050,
                    clear: 0,
                    input_healthy: false,
                }][..]
            )
        );
    }

    // `--cam-recovery` off: no service window reaches the CAM.
    #[test]
    fn decrypt_windows_skip_service_windows_without_cam_recovery() {
        let (hub, sched) = ddci_window_sched();
        for cam_recovery_ms in [0, -5_000] {
            let (mut ca, recorder) = ddci_runtime(cam_recovery_ms, hub.clone());
            set_pid_totals(&mut ca, 0, vec![(1301, 2_000, 0)]);
            ca.decrypt_windows(&sched, &[], 1_000);
            set_pid_totals(&mut ca, 0, vec![(1301, 4_000, 0)]);
            ca.decrypt_windows(&sched, &[], 11_000);
            assert!(
                recorder.service_windows().is_empty(),
                "--cam-recovery {cam_recovery_ms} ms"
            );
        }
    }

    // An adapter without a DDCI device gets no service window.
    #[test]
    fn decrypt_windows_skip_service_windows_for_non_ddci_adapters() {
        use ms_ca_drivers::ddci::DdciDevice;
        let hub = DdciHub::new();
        hub.lock().ddci.devices.insert(0, DdciDevice::new(0, 1));
        let (mut ca, recorder) = ddci_runtime(10_000, hub);
        let sched = ci_sched(&[1]);
        set_pid_totals(&mut ca, 1, vec![(1301, 2_000, 0)]);
        ca.decrypt_windows(&sched, &[], 1_000);
        set_pid_totals(&mut ca, 1, vec![(1301, 4_000, 0)]);
        ca.decrypt_windows(&sched, &[], 11_000);
        assert!(recorder.service_windows().is_empty());
    }

    // `adapter_removed` drops the baseline so a later sample reseeds, while `window_seq` keeps increasing.
    #[test]
    fn adapter_removed_forgets_its_window_baseline() {
        let sched = ci_sched(&[3]);
        let (mut ca, recorder) = recording_runtime(10_000);
        set_counters(&mut ca, 3, 100, 10);
        ca.decrypt_windows(&sched, &[], 1_000);
        assert!(recorder.windows_with_seq().is_empty());
        set_counters(&mut ca, 3, 200, 20);
        ca.decrypt_windows(&sched, &[], 11_000);
        assert_eq!(recorder.windows_with_seq(), vec![(3, 1, 100, 10, 10_000)]);

        ca.adapter_removed(3);
        set_counters(&mut ca, 3, 150, 40);
        ca.decrypt_windows(&sched, &[], 21_000);
        assert!(
            recorder.windows_with_seq().is_empty(),
            "a removed adapter reseeds"
        );
        set_counters(&mut ca, 3, 250, 60);
        ca.decrypt_windows(&sched, &[], 31_000);
        assert_eq!(
            recorder.windows_with_seq(),
            vec![(3, 2, 100, 20, 10_000)],
            "window_seq keeps increasing after adapter_removed"
        );
    }

    fn service_deltas(
        base: &mut BTreeMap<(usize, u16), (u64, u64)>,
        totals: &[(u16, u64, u64)],
        services: &[(u16, Vec<u16>)],
    ) -> Vec<(u16, u64, u64)> {
        let with_keys: Vec<_> = services
            .iter()
            .map(|(sid, pids)| DdciServiceSpec {
                sid: *sid,
                host_aid: None,
                tp_key: None,
                pids: pids.clone(),
            })
            .collect();
        let healthy = BTreeMap::new();
        CaRuntime::service_window_deltas(base, 1, totals, &with_keys, &healthy)
            .into_iter()
            .map(|w| (w.sid, w.scrambled, w.clear))
            .collect()
    }

    // A service window is the per-pid delta since the previous report; a shared
    // pid counts for each service from one delta, and a rewound pid only reseeds.
    #[test]
    fn service_window_deltas_are_per_pid_and_per_service() {
        let mut base = BTreeMap::new();
        let services = [(0x64, vec![100, 101]), (0x65, vec![100])];
        assert_eq!(
            service_deltas(&mut base, &[(100, 10, 5), (101, 3, 7)], &services),
            [(0x64, 0, 0), (0x65, 0, 0)],
            "the first report seeds"
        );
        assert_eq!(
            service_deltas(&mut base, &[(100, 20, 15), (101, 10, 9)], &services),
            [(0x64, 17, 12), (0x65, 10, 10)],
            "pid 100 counts for both services"
        );
        assert_eq!(
            service_deltas(&mut base, &[(100, 5, 15), (101, 12, 9)], &services),
            [(0x64, 2, 0), (0x65, 0, 0)],
            "a rewound pid reseeds and contributes nothing"
        );
    }

    // A pid missing from a report is dropped, so its next appearance only reseeds.
    #[test]
    fn service_window_deltas_drop_missing_pids() {
        let mut base = BTreeMap::new();
        let services = [(0x64, vec![100, 101]), (0x65, vec![100])];
        service_deltas(&mut base, &[(100, 10, 5), (101, 3, 7)], &services);
        assert_eq!(
            service_deltas(&mut base, &[(101, 15, 10)], &services),
            [(0x64, 12, 3), (0x65, 0, 0)]
        );
        assert!(!base.contains_key(&(1, 100)), "the missing pid is dropped");
        assert_eq!(
            service_deltas(&mut base, &[(100, 99, 99), (101, 20, 11)], &services),
            [(0x64, 5, 1), (0x65, 0, 0)],
            "the returning pid seeds"
        );
    }

    struct NullSchedTuner;
    impl ms_sched::AdapterTuner for NullSchedTuner {
        fn tune(&mut self, _params: &ms_tuner::TuneParams) -> Result<(), ms_sched::TuneError> {
            Ok(())
        }
    }

    struct ExitOnRunTuner;
    impl ms_tuner::Tuner for ExitOnRunTuner {
        fn tune(&mut self, _: &ms_tuner::TuneParams) -> ms_tuner::Result<()> {
            Ok(())
        }
        fn set_pids(&mut self, _: &PidSet) -> ms_tuner::Result<()> {
            Ok(())
        }
        fn status(&self) -> ms_tuner::SignalStatus {
            ms_tuner::SignalStatus::default()
        }
        fn read(&mut self, _: &mut ms_tuner::TsBuf) -> ms_tuner::Result<usize> {
            Ok(0)
        }
    }

    #[test]
    fn idle_tick_skips_sync_while_each_versioned_mutation_syncs() {
        use ms_net::rtsp::Protocol;
        use ms_net::session::{Clock, ManualClock, SessionManager};
        use std::sync::Arc;

        let packet = |pid: u16, payload: &[u8]| -> Vec<u8> {
            let mut b = vec![0xFF; 188];
            b[..5].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0]);
            b[5..5 + payload.len()].copy_from_slice(payload);
            b
        };
        let section = |mut body: Vec<u8>| -> Vec<u8> {
            let len = body.len() + 1;
            body[1] = 0xB0 | (len >> 8) as u8;
            body[2] = len as u8;
            let crc = crc32_mpeg2(&body);
            body.extend_from_slice(&crc.to_be_bytes());
            body
        };
        let pat = || section(vec![0, 0, 0, 0, 1, 0xC1, 0, 0, 0, 0x64, 0xE1, 0x00]);
        let pmt = || {
            section(vec![
                2, 0, 0, 0, 0x64, 0xC1, 0, 0, 0xE1, 0x01, 0xF0, 0x06, //
                9, 4, 0x0B, 0x00, 0xE5, 0x00, //
                2, 0xE1, 0x01, 0xF0, 0,
            ])
        };

        let clock = Arc::new(ManualClock::new(1_000));
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            ms_sched::AdapterConfig::new(ms_tuner::DeliverySystem::DvbS2),
            Box::new(NullSchedTuner),
        );
        let mut session = SessionManager::with_scheduler(sched);
        session.set_clock(Arc::clone(&clock) as Arc<dyn Clock>);

        let opts = Options {
            dvbapi_host: "127.0.0.1".to_owned(),
            dvbapi_port: 9_000,
            ..Options::default()
        };
        let mut ca = CaRuntime::new(&opts);
        ca.next_poll = i64::MAX;
        ca.adapter_added(session.scheduler_mut(), 0);
        let hub = DdciHub::new();
        hub.lock().ddci.create_adapter(0);
        ca.attach_ddci(session.scheduler_mut(), hub.clone());
        let _stage = ca.stages(0);
        let handles: Vec<Option<AdapterHandle>> = vec![None];

        ca.tick(session.scheduler_mut(), &handles);
        let mut expected = ca.sync_runs;
        assert_eq!(expected, 1);

        // Idle ticks and per-batch DDCI hub touches (`now_ms`) do zero sync passes.
        ca.tick(session.scheduler_mut(), &handles);
        ca.tick(session.scheduler_mut(), &handles);
        hub.lock().ddci.now_ms += 50;
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected, "idle ticks do no sync work");

        // 1) Stream setup + play (`SessionManager`) bumps `sched.sync_version()` and syncs.
        let url =
            "rtsp://127.0.0.1:554/?src=1&freq=11494&pol=h&msys=dvbs2&sr=22000&pids=0,17,256,257";
        let s1 = session.setup_stream_request(url, None, "SETUP").unwrap();
        session
            .decode_transport(s1, "RTP/AVP/TCP;interleaved=0-1")
            .unwrap();
        session.start_play(s1, Protocol::Rtsp).expect("play s1");
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "stream play synced");
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected);

        // 2) `drain_events` / `on_table_packets`: PAT, PMT (+ repeated PMT dedup), SDT (+ repeated SDT dedup).
        ca.on_table_packets(session.scheduler_mut(), &handles, 0, 0, &packet(0, &pat()));
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "PAT synced");
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected);

        ca.on_table_packets(
            session.scheduler_mut(),
            &handles,
            0,
            0,
            &packet(0x100, &pmt()),
        );
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "first PMT synced");
        let ver_after_pmt = session.scheduler().sync_version();
        ca.on_table_packets(
            session.scheduler_mut(),
            &handles,
            0,
            0,
            &packet(0x100, &pmt()),
        );
        assert_eq!(
            session.scheduler().sync_version(),
            ver_after_pmt,
            "repeated identical PMT does not bump sync_version"
        );
        assert_eq!(ca.sync_runs, expected, "repeated PMT does not sync");

        let sdt = section(vec![
            0x42, 0, 0, 0x00, 0x01, 0xC1, 0, 0, 0x00, 0x01, 0xFF, //
            0x00, 0x64, 0xFC, 0x90, 0x0B, //
            0x48, 0x09, 0x01, 0x03, b'P', b'r', b'v', 0x03, b'S', b'v', b'c',
        ]);
        ca.on_table_packets(session.scheduler_mut(), &handles, 0, 0, &packet(17, &sdt));
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "first SDT synced");
        let ver_after_sdt = session.scheduler().sync_version();
        ca.on_table_packets(session.scheduler_mut(), &handles, 0, 0, &packet(17, &sdt));
        assert_eq!(
            session.scheduler().sync_version(),
            ver_after_sdt,
            "repeated identical SDT does not bump sync_version"
        );
        assert_eq!(ca.sync_runs, expected, "repeated SDT does not sync");

        // 3) DVBAPI Ready + offered drain, SetFilter (`DMX_SET_FILTER`), StopFilter (`DMX_STOP`), Closed.
        {
            let dvbapi = ca.dvbapi.as_ref().unwrap();
            let mut sh = dvbapi.shared.borrow_mut();
            sh.client.on_connected(1_000);
            let info = b"test-dvbapi";
            let mut srv = Vec::from(0xFFFF_0002u32.to_be_bytes());
            srv.extend_from_slice(&2u16.to_be_bytes());
            srv.push(info.len() as u8);
            srv.extend_from_slice(info);
            sh.client.on_data(&srv, 1_001);
        }
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "DVBAPI Ready + offer synced");
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected);

        let mut set_f = [0u8; 65];
        set_f[0..4].copy_from_slice(&0x403C_6F2Bu32.to_be_bytes());
        set_f[7..9].copy_from_slice(&0x0500u16.to_be_bytes());
        set_f[9] = 0x80;
        set_f[25] = 0xF0;
        ca.dvbapi
            .as_ref()
            .unwrap()
            .shared
            .borrow_mut()
            .client
            .on_data(&set_f, 1_010);
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "DVBAPI SetFilter synced");
        assert!(session.scheduler().find_pid(0, 0x0500).is_some());
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected);

        let mut stop_f = [0u8; 9];
        stop_f[0..4].copy_from_slice(&0x0000_6F2Au32.to_be_bytes());
        stop_f[7..9].copy_from_slice(&0x0500u16.to_be_bytes());
        ca.dvbapi
            .as_ref()
            .unwrap()
            .shared
            .borrow_mut()
            .client
            .on_data(&stop_f, 1_020);
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "DVBAPI StopFilter synced");
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected);

        ca.dvbapi.as_mut().unwrap().close(1_030);
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "DVBAPI Closed synced");

        // 4) Stream close (`close_connection` / TEARDOWN) bumps `sched.sync_version()` and syncs.
        session.close_stream(s1);
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "stream close synced");
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected);

        // 5) Stream expire (`expire_streams`) bumps `sched.sync_version()` and syncs.
        let s2 = session.setup_stream_request(url, None, "SETUP").unwrap();
        session
            .decode_transport(s2, "RTP/AVP/TCP;interleaved=0-1")
            .unwrap();
        session.start_play(s2, Protocol::Rtsp).expect("play s2");
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected);
        clock.advance(60_000);
        let expired = session.expired_streams();
        assert_eq!(expired, vec![s2]);
        for id in expired {
            session.close_stream(id);
        }
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected, "expired stream close synced");
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected);

        // 6) Scheduler filter add/del bumps `sched.sync_version()` and syncs.
        let fid = session
            .scheduler_mut()
            .add_filter(0, 18, FilterTarget::Other, FILTER_CRC);
        assert!(fid >= 0);
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected);
        session.scheduler_mut().del_filter(fid);
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected);

        // 7) DDCI hub PID add/delete bumps `ddci.sync_version()` and refreshes `client_pids` after update.
        hub.lock().ddci.mark_pid_add(DDCI_SID, 0, 500);
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected);
        assert!(session.scheduler().find_pid(0, 500).is_some());
        assert_eq!(
            hub.lock().ddci.adapters[&0].client_pids.get(&500),
            Some(&true)
        );
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected, "settled after DDCI PID add");

        hub.lock().ddci.mark_pid_deleted(0, DDCI_SID, 500);
        ca.tick(session.scheduler_mut(), &handles);
        expected += 1;
        assert_eq!(ca.sync_runs, expected);
        assert!(session.scheduler().find_pid(0, 500).is_none());
        assert_eq!(
            hub.lock().ddci.adapters[&0].client_pids.get(&500),
            None,
            "removed DDCI-only pid is purged from client_pids, not left as (500, false)"
        );
        ca.tick(session.scheduler_mut(), &handles);
        assert_eq!(ca.sync_runs, expected, "settled after DDCI PID delete");
    }

    #[test]
    fn failed_cat_filter_and_failed_section_pid_send_stay_dirty_and_retry() {
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            ms_sched::AdapterConfig::new(ms_tuner::DeliverySystem::DvbS2),
            Box::new(NullSchedTuner),
        );
        let mut ca = CaRuntime::new(&Options::default());
        let hub = DdciHub::new();
        hub.open_device(1, Box::new(crate::ddci::NullWriter), false);
        hub.lock().ddci.devices.get_mut(&1).unwrap().enabled = true;
        ca.attach_ddci(&mut sched, hub.clone());
        let _stage = ca.stages(0);

        // Exhaust all scheduler filter slots so DDCI's CAT `add_filter` fails (`fid < 0`).
        let mut filled = Vec::new();
        loop {
            let fid = sched.add_filter(0, 20, FilterTarget::Other, FILTER_CRC);
            if fid < 0 {
                break;
            }
            filled.push(fid);
        }
        hub.lock().ddci.add_pid_mapping_table(0, 1, 0, 1, true);

        let handles: Vec<Option<AdapterHandle>> = vec![None];
        ca.tick(&mut sched, &handles);
        assert!(ca.sync_dirty, "failed CAT add_filter leaves sync dirty");
        let runs_after_fail = ca.sync_runs;
        ca.tick(&mut sched, &handles);
        assert_eq!(
            ca.sync_runs,
            runs_after_fail + 1,
            "retried on next tick without new changes"
        );

        // Free one filter slot: the next retry installs the CAT filter and settles.
        sched.del_filter(filled.pop().unwrap());
        ca.tick(&mut sched, &handles);
        assert!(!ca.sync_dirty, "CAT filter installed on retry");
        let settled = ca.sync_runs;
        ca.tick(&mut sched, &handles);
        assert_eq!(ca.sync_runs, settled);

        // Now test a failed `SetSectionPids` send on a stopped `AdapterHandle`.
        let dead = AdapterHandle::spawn(
            Box::new(ExitOnRunTuner),
            ms_net::dataplane::DataPlaneConfig::default(),
        )
        .unwrap();
        dead.send(Command::Stop);
        // Wait until the worker thread drops its receiver so `handle.send` returns `false`.
        let deadline = Instant::now() + Duration::from_millis(500);
        while dead.send(Command::KeepReading(false)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        let bad_handles = vec![Some(dead)];
        ca.tick(&mut sched, &bad_handles);
        assert!(
            ca.sync_dirty,
            "failed SetSectionPids send leaves sync dirty"
        );
        let before_retry = ca.sync_runs;
        ca.tick(&mut sched, &bad_handles);
        assert_eq!(
            ca.sync_runs,
            before_retry + 1,
            "failed send retried on next tick"
        );
    }

    #[test]
    fn decrypt_windows_still_run_on_idle_ticks_with_fresh_counts() {
        let mut sched = ci_sched(&[1]);
        let (mut ca, recorder) = recording_runtime(10_000);
        let handles: Vec<Option<AdapterHandle>> = vec![None, None];
        ca.tick(&mut sched, &handles);
        let settled = ca.sync_runs;

        // Advance descrambler stats while scheduler and DDCI stay completely idle.
        set_counters(&mut ca, 1, 0, 0);
        ca.decrypt_windows(&sched, &[], 0);
        set_counters(&mut ca, 1, 1_500, 100);
        ca.next_decrypt_window = 0;
        ca.tick(&mut sched, &handles);

        assert_eq!(ca.sync_runs, settled, "no sync ran on idle tick");
        let windows = recorder.windows();
        assert_eq!(windows.len(), 1, "decrypt_windows still ran on idle tick");
        assert_eq!(windows[0].1, 1_500);
    }

    #[test]
    fn dvbapi_resets_connecting_after_deadline() {
        let mut dvbapi = Dvbapi::new(DvbapiConfig {
            host: "127.0.0.1".to_owned(),
            ..DvbapiConfig::default()
        });
        let (_tx, rx) = mpsc::channel();
        dvbapi.connecting = Some((
            rx,
            Instant::now() - DVBAPI_CONNECT_DEADLINE - Duration::from_secs(1),
        ));
        dvbapi.service_socket(100);
        assert!(
            dvbapi.connecting.is_none(),
            "stale dvbapi connect attempt must clear after deadline"
        );
    }

    #[test]
    fn dvbapi_adapters_active_honors_adapter_timeout_and_zero_sticky() {
        let mut sched = Scheduler::new();
        for aid in [0, 1] {
            sched.add_adapter(
                aid,
                ms_sched::AdapterConfig::new(ms_tuner::DeliverySystem::DvbS2),
                Box::new(NullSchedTuner),
            );
        }
        let opts = Options {
            adapter_timeout: 30_000,
            adapter_timeouts: vec![ms_config::AdapterTimeout {
                adapter: 1,
                timeout_ms: 5_000,
            }],
            ..Options::default()
        };
        let mut ca = CaRuntime::new(&opts);
        assert!(!ca.dvbapi_adapters_active(&sched, 1_000));

        // Adapter 1 has a 5 s per-adapter `-Z` override: stays active across zaps for 5 s.
        assert!(sched.set_adapter_for_stream(1, 1));
        assert!(ca.dvbapi_adapters_active(&sched, 2_000));
        sched.close_adapter_for_stream(1, 1);
        assert!(ca.dvbapi_adapters_active(&sched, 6_999));
        assert!(!ca.dvbapi_adapters_active(&sched, 7_000));

        // Adapter 0 uses the 30 s default `-Z` window.
        assert!(sched.set_adapter_for_stream(2, 0));
        assert!(ca.dvbapi_adapters_active(&sched, 10_000));
        sched.close_adapter_for_stream(2, 0);
        assert!(ca.dvbapi_adapters_active(&sched, 39_999));
        assert!(!ca.dvbapi_adapters_active(&sched, 40_000));

        // `-Z *:0` keeps an opened adapter active indefinitely (`adapter.cpp:190`).
        let mut sticky = CaRuntime::new(&Options {
            adapter_timeout: 0,
            ..Options::default()
        });
        assert!(!sticky.dvbapi_adapters_active(&sched, 0));
        assert!(sched.set_adapter_for_stream(3, 0));
        assert!(sticky.dvbapi_adapters_active(&sched, 1_000));
        sched.close_adapter_for_stream(3, 0);
        assert!(sticky.dvbapi_adapters_active(&sched, 86_400_000));
    }

    #[test]
    fn dvbca_notices_sweeps_pending_offer_when_reused_slot_bumps_generation() {
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            ms_sched::AdapterConfig::new(ms_tuner::DeliverySystem::DvbS2),
            Box::new(NullSchedTuner),
        );
        let pmt_id = sched.pmt_add(0, 0x64, 0x100);
        sched.pmt_slot_mut(pmt_id).unwrap().state = PmtState::Running;
        let gen1 = sched.pmt(pmt_id).unwrap().generation;

        let (dvbca, recorder) = Dvbca::recording();
        let dvbca = Rc::new(dvbca);
        let pending = PendingOffers::default();
        let mut sink = DvbcaSink::new(Rc::clone(&dvbca), Rc::default(), Rc::clone(&pending));
        let svc = CaService {
            pmt_id: pmt_id as usize,
            generation: gen1,
            adapter: 0,
            sid: 0x64,
            pmt_pid: 0x100,
            ..CaService::default()
        };
        assert_eq!(sink.add_pmt(&svc, false), TablesResult::Retry);
        assert_eq!(pending.borrow().len(), 1);

        let mut ca = CaRuntime::new(&Options::default());
        ca.dvbca = Some(DvbcaState {
            dvbca: Rc::clone(&dvbca),
            caids: Rc::default(),
            pending: Rc::clone(&pending),
            ca_id: 0,
            requested: None,
        });
        ca.dvbca_notices(&mut sched);
        assert_eq!(pending.borrow().len(), 1, "same generation stays pending");

        // Free and immediately re-add the exact same (adapter, sid, pid) -> bumps generation.
        sched.pmt_del(pmt_id);
        let reused = sched.pmt_add(0, 0x64, 0x100);
        assert_eq!(reused, pmt_id);
        sched.pmt_slot_mut(reused).unwrap().state = PmtState::Running;
        assert_ne!(sched.pmt(reused).unwrap().generation, gen1);

        ca.dvbca_notices(&mut sched);
        assert!(
            pending.borrow().is_empty(),
            "stale generation offer must be swept"
        );
        drop(recorder);
    }

    #[test]
    fn sync_ddci_retries_failed_mark_pid_add_without_poisoning_mirrored() {
        let mut sched = Scheduler::new();
        let mut ca = CaRuntime::new(&Options::default());
        let hub = DdciHub::new();
        ca.attach_ddci(&mut sched, hub.clone());
        hub.lock().ddci.create_adapter(0);
        hub.lock().ddci.mark_pid_add(DDCI_SID, 0, 100);

        // Missing adapter: not poisoned into `mirrored`, and doesn't spin `ok = false`.
        assert!(ca.sync_ddci(&mut sched));
        assert!(!ca.ddci.as_ref().unwrap().mirrored.contains(&(0, 100)));

        // Enable adapter 0 and fill all `MAX_PIDS` slots so `mark_pid_add` returns -1.
        sched.add_adapter(
            0,
            AdapterConfig::new(DeliverySystem::DvbS2),
            Box::new(NullSchedTuner),
        );
        for p in 1..=ms_sched::MAX_PIDS as i32 {
            assert_eq!(sched.mark_pid_add(0, 7, p + 500), 0);
        }
        assert!(!ca.sync_ddci(&mut sched), "full PID table sets ok = false");
        assert!(
            !ca.ddci.as_ref().unwrap().mirrored.contains(&(0, 100)),
            "failed mark_pid_add must not poison mirrored set"
        );

        // Free one PID slot: next sync installs and mirrors PID 100.
        sched.unmark_pid(0, 7, 501);
        sched.update_adapter_pids(0);
        assert!(ca.sync_ddci(&mut sched));
        assert!(ca.ddci.as_ref().unwrap().mirrored.contains(&(0, 100)));
        assert!(
            sched
                .find_pid(0, 100)
                .is_some_and(|p| p.sids.contains(&DDCI_SID))
        );
    }

    #[test]
    fn handles_mask_tracks_adapters_above_63() {
        let mut sched = Scheduler::new();
        let mut ca = CaRuntime::new(&Options::default());
        let handle = AdapterHandle::spawn(
            Box::new(ExitOnRunTuner),
            ms_net::dataplane::DataPlaneConfig::default(),
        )
        .unwrap();
        let mut handles: Vec<Option<AdapterHandle>> = (0..66).map(|_| None).collect();
        handles[65] = Some(handle);
        ca.after_scheduler(&mut sched, &handles);
        let synced = ca.sync_runs;
        assert_eq!(ca.synced_handles_mask, 1u128 << 65);
        ca.after_scheduler(&mut sched, &handles);
        assert_eq!(ca.sync_runs, synced);

        if let Some(h) = handles[65].take() {
            h.stop();
        }
        ca.after_scheduler(&mut sched, &handles);
        assert_eq!(ca.synced_handles_mask, 0);
        assert_eq!(ca.sync_runs, synced + 1);
    }

    #[test]
    fn forget_stale_filters_discriminates_flags_on_cat_pid() {
        let opts = Options {
            dvbapi_host: "127.0.0.1".to_owned(),
            dvbapi_port: 9000,
            ..Options::default()
        };
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            ms_sched::AdapterConfig::new(ms_tuner::DeliverySystem::DvbS2),
            Box::new(NullSchedTuner),
        );
        let mut ca = CaRuntime::new(&opts);
        ca.attach_ddci(&mut sched, DdciHub::new());
        let fid = sched.add_filter(0, 1, FilterTarget::Other, FILTER_ADD_REMOVE);
        let dvbapi = ca.dvbapi.as_mut().unwrap();
        dvbapi.filters.insert(fid, FilterId(5));
        dvbapi.filter_owner.insert(fid, (0, 1));
        dvbapi.by_id.insert(FilterId(5), fid);

        sched.del_filter(fid);
        let reused = sched.add_filter(0, 1, FilterTarget::Other, FILTER_CRC);
        assert_eq!(reused, fid);
        assert!(ca.forget_stale_filters(&sched));
        assert!(ca.dvbapi.as_ref().unwrap().filters.is_empty());

        ca.ddci.as_mut().unwrap().cat_filters.insert(reused, (7, 0));
        assert!(ca.forget_stale_filters(&sched));

        sched.del_filter(reused);
        let reused2 = sched.add_filter(0, 1, FilterTarget::Other, FILTER_ADD_REMOVE);
        assert_eq!(reused2, reused);
        assert!(!ca.forget_stale_filters(&sched));
        assert!(ca.ddci.as_ref().unwrap().cat_filters.is_empty());
    }

    #[test]
    fn dvbapi_flush_is_nonblocking_and_closes_after_stall_timeout() {
        use std::os::unix::net::UnixStream;

        let (mut tx, _rx) = UnixStream::pair().unwrap();
        tx.set_nonblocking(true).unwrap();
        let filler = [0xAAu8; 4096];
        while tx.write(&filler).is_ok() {}

        let cfg = DvbapiConfig::from_options(&Options {
            dvbapi_host: "127.0.0.1".to_owned(),
            dvbapi_port: 9000,
            ..Options::default()
        });
        let mut dvbapi = Dvbapi::new(cfg);
        dvbapi.conn = Some(Stream::Unix(tx));
        dvbapi.shared.borrow_mut().client.on_connected(0);

        let started = Instant::now();
        dvbapi.flush(0);
        assert!(started.elapsed() < Duration::from_millis(50));
        assert!(dvbapi.conn.is_some());
        assert!(!dvbapi.tx_buf.is_empty());
        assert!(dvbapi.tx_stalled_since.is_some());

        dvbapi.tx_stalled_since = Some(Instant::now() - WRITE_TIMEOUT - Duration::from_millis(5));
        dvbapi.flush(1);
        assert!(dvbapi.conn.is_none());
        assert!(dvbapi.tx_buf.is_empty());
        assert_eq!(dvbapi.tx_offset, 0);
        assert!(dvbapi.tx_stalled_since.is_none());
    }

    #[test]
    fn dvbapi_flush_closes_immediately_when_close_requested_while_stalled() {
        use std::os::unix::net::UnixStream;

        let (mut tx, _rx) = UnixStream::pair().unwrap();
        tx.set_nonblocking(true).unwrap();
        let filler = [0xAAu8; 4096];
        while tx.write(&filler).is_ok() {}

        let cfg = DvbapiConfig::from_options(&Options {
            dvbapi_host: "127.0.0.1".to_owned(),
            dvbapi_port: 9000,
            ..Options::default()
        });
        let mut dvbapi = Dvbapi::new(cfg);
        dvbapi.conn = Some(Stream::Unix(tx));
        dvbapi.shared.borrow_mut().client.on_connected(0);

        dvbapi.flush(0);
        assert!(dvbapi.conn.is_some());
        assert!(!dvbapi.tx_buf.is_empty());
        assert!(dvbapi.tx_stalled_since.is_some());

        dvbapi.shared.borrow_mut().client.mark_close();
        dvbapi.flush(1);
        assert!(dvbapi.conn.is_none());
        assert!(dvbapi.tx_buf.is_empty());
        assert_eq!(dvbapi.tx_offset, 0);
        assert!(dvbapi.tx_stalled_since.is_none());
    }

    #[test]
    fn sync_adapter_forwards_service_name_and_reset_stamps() {
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            ms_sched::AdapterConfig::new(ms_tuner::DeliverySystem::DvbS2),
            Box::new(NullSchedTuner),
        );
        let pmt_id = sched.pmt_add(0, 10, 0x100);
        sched.mark_pid_add(0, 0, 0x101);
        if let Some(entry) = sched.find_pid_mut(0, 0x101) {
            entry.pmt = pmt_id;
        }
        sched.start_pmt(pmt_id);
        let mut ca = CaRuntime::new(&Options::default());
        let (tx, rx) = mpsc::channel();
        ca.adapters.insert(
            0,
            AdapterCa {
                descrambler: tx,
                services: BTreeMap::new(),
                ca_active: false,
                pids_all: false,
                stats: DescramblerStats::default(),
                pending_stats: None,
                stats_generations: BTreeMap::new(),
                pid_table: Vec::new(),
            },
        );
        ca.sync_adapter(&sched, 0);
        let first: Vec<_> = rx.try_iter().collect();
        assert!(first.iter().any(|c| matches!(
            c,
            DescramblerCommand::UpdatePids { pmt_id: id, pids }
                if *id == pmt_id as usize && pids == &[0x101]
        )));

        // SDT naming the PMT triggers SetServiceName without re-sending UpdatePids.
        if let Some(pmt) = sched.pmt_slot_mut(pmt_id) {
            pmt.name = "BBC One".to_owned();
            pmt.state = PmtState::Running;
        }
        ca.sync_adapter(&sched, 0);
        let named: Vec<_> = rx.try_iter().collect();
        assert!(named.iter().any(|c| matches!(
            c,
            DescramblerCommand::SetServiceName { pmt_id: id, name }
                if *id == pmt_id as usize && name == "BBC One"
        )));

        // Re-entering start_pmt on the same slot sends ResetStamps.
        sched.start_pmt(pmt_id);
        ca.sync_adapter(&sched, 0);
        let restarted: Vec<_> = rx.try_iter().collect();
        assert!(restarted.iter().any(|c| matches!(
            c,
            DescramblerCommand::ResetStamps { pmt_id: id } if *id == pmt_id as usize
        )));
    }

    #[test]
    fn ca_runtime_wires_balance_policy_and_lazy_leave_on_ddci() {
        use ms_ca_drivers::ddci::CamBalancePolicy;

        let opts = Options {
            ca_balance: ms_config::CaBalance::Bandwidth,
            ca_lazy_leave: 10,
            ..Options::default()
        };
        let mut ca = CaRuntime::new(&opts);
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            ms_sched::AdapterConfig::new(ms_tuner::DeliverySystem::DvbS2),
            Box::new(NullSchedTuner),
        );
        let mut ci_cfg = ms_sched::AdapterConfig::new(ms_tuner::DeliverySystem::DvbS2);
        ci_cfg.adapter_type = AdapterType::Ci;
        sched.add_adapter(1, ci_cfg, Box::new(NullSchedTuner));

        let hub = DdciHub::new();
        hub.open_device(1, Box::new(crate::ddci::NullWriter), true);
        ca.attach_ddci(&mut sched, hub.clone());
        assert_eq!(hub.lock().ddci.balance_policy, CamBalancePolicy::Bandwidth);
        {
            let mut state = hub.lock();
            state.ddci.cams.insert(
                1,
                CamInfo {
                    initialized: true,
                    enabled: true,
                    ..CamInfo::default()
                },
            );
            state.ddci.add_caid_mask(1, 0x0B00, 0xFFFF);
            state.ddci.devices.get_mut(&1).unwrap().max_channels = 2;
        }

        let pmt_id = sched.pmt_add(0, 100, 0x100);
        sched.pmt_add_caid(pmt_id, 0x0B00, 0x500, &[]);
        sched.pmt_add_stream_pid(pmt_id, 0x101, 2, false, true);
        sched.pmt_add_active_pmt(0, pmt_id);
        sched.start_pmt(pmt_id);
        sched.send_pmt_to_cas(0, pmt_id);
        assert_eq!(hub.lock().ddci.devices[&1].channels, 1);

        // Stop within lazy-leave window keeps DDCI slot alive; quick restart rescues without remap.
        sched.stop_pmt(pmt_id);
        assert_eq!(hub.lock().ddci.devices[&1].channels, 1, "leave deferred");
        sched.start_pmt(pmt_id);
        sched.send_pmt_to_cas(0, pmt_id);
        assert_eq!(hub.lock().ddci.devices[&1].channels, 1, "rescued in place");

        // Adapter retune/clear immediately flushes deferred leave and frees the DDCI slot.
        sched.stop_pmt(pmt_id);
        assert_eq!(hub.lock().ddci.devices[&1].channels, 1);
        sched.clear_pmt_for_adapter(0);
        assert_eq!(hub.lock().ddci.devices[&1].channels, 0);
    }

    #[test]
    fn ca_runtime_lazy_leave_suppresses_capmt_churn_and_evicts_on_full_cam() {
        use ms_ca_drivers::en50221::link::{CA_CI_LINK, CA_CI_MODULE_PRESENT, CA_CI_MODULE_READY};
        use ms_ca_drivers::en50221::{CaLink, CaOpener, SlotInfo, SystemClock};
        use ms_fakecam::{CamConfig, FakeCam};
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        struct Link {
            cam: Arc<Mutex<FakeCam>>,
            rx: VecDeque<Vec<u8>>,
        }
        impl CaLink for Link {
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
        struct Opener(Arc<Mutex<FakeCam>>);
        impl CaOpener for Opener {
            fn open(&mut self, _: &str) -> io::Result<Box<dyn CaLink>> {
                Ok(Box::new(Link {
                    cam: Arc::clone(&self.0),
                    rx: VecDeque::new(),
                }))
            }
        }

        let cam = Arc::new(Mutex::new(FakeCam::new(
            CamConfig::default(),
            Arc::new(ms_fakecam::ManualClock::new(0)),
        )));
        let opts = Options {
            ca_lazy_leave: 30,
            ..Options::default()
        };
        let mut ca = CaRuntime::new(&opts);
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            ms_sched::AdapterConfig::new(ms_tuner::DeliverySystem::DvbS2),
            Box::new(NullSchedTuner),
        );
        let dvbca = Dvbca::spawn(
            ca.dvbca_settings(),
            Box::new(Opener(Arc::clone(&cam))),
            Arc::new(SystemClock::default()),
        )
        .expect("spawn dvbca");
        ca.attach_dvbca(&mut sched, dvbca);
        ca.dvbca_init_dev(AdapterInfo::dvb(0, 0, 0));

        // Wait until FakeCam reaches CA_INFO and exposes CAID 0x0B00.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            ca.dvbca_notices(&mut sched);
            if ca
                .dvbca
                .as_ref()
                .is_some_and(|s| s.caids.borrow().get(&0).is_some_and(|c| !c.is_empty()))
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            ca.dvbca.as_ref().is_some_and(|s| s
                .caids
                .borrow()
                .get(&0)
                .is_some_and(|c| !c.is_empty())),
            "CAM initialized"
        );

        let p1 = sched.pmt_add(0, 100, 0x100);
        sched.pmt_add_caid(p1, 0x0B00, 0x500, &[]);
        sched.pmt_add_stream_pid(p1, 0x101, 2, false, true);
        sched.pmt_add_active_pmt(0, p1);
        sched.start_pmt(p1);
        sched.send_pmt_to_cas(0, p1);
        let count_capmts = || {
            cam.lock()
                .unwrap()
                .recorder()
                .apdus()
                .iter()
                .filter(|r| {
                    matches!(
                        r.event,
                        ms_fakecam::Event::Apdu { tag, .. }
                            if tag == ms_ca_drivers::en50221::consts::TAG_CA_PMT
                    )
                })
                .count()
        };
        assert_eq!(count_capmts(), 1, "initial join sent 1 CA_PMT");

        // Stop and re-join p1 within 30 s: zero additional CA_PMT APDUs sent to the CAM.
        sched.stop_pmt(p1);
        sched.start_pmt(p1);
        sched.send_pmt_to_cas(0, p1);
        assert_eq!(
            count_capmts(),
            1,
            "lazy-leave rescue suppressed leave+join CAPMT churn"
        );

        // Stop p1 and offer p2 on the 1-slot CAM: immediate eviction frees the slot for p2.
        sched.stop_pmt(p1);
        let p2 = sched.pmt_add(0, 200, 0x200);
        sched.pmt_add_caid(p2, 0x0B00, 0x501, &[]);
        sched.pmt_add_stream_pid(p2, 0x201, 2, false, true);
        sched.pmt_add_active_pmt(0, p2);
        sched.start_pmt(p2);
        sched.send_pmt_to_cas(0, p2);
        assert!(
            sched.pmt(p2).unwrap().ca_mask != 0,
            "p2 accepted after evicting deferred leave of p1"
        );
        assert!(
            cam.lock()
                .unwrap()
                .programs()
                .programs()
                .iter()
                .any(|p| p.number() == 200),
            "FakeCam now descrambles SID 200"
        );
    }
}
