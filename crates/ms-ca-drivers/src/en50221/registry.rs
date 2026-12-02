//! `ca_devices[]` and the per-adapter entry points: init, close, reconnect poller.

use super::clock::Clock;
use super::consts::*;
use super::device::{ApduSink, CaDevice, CaMode, CaState, HostEvent, LinkMode, UnsolicitedMmi};
use super::link::{AdapterInfo, AdapterKind, CaOpener};
use ms_config::CiPlusMode;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

/// `TABLES_RESULT_*` returned by `dvbca_init_dev`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitResult {
    Ok,
    Retry,
    NoRetry,
}

/// Every CI slot, indexed by adapter id.
pub struct CaRegistry {
    devices: Vec<Option<CaDevice>>,
    clock: Arc<dyn Clock>,
    /// `opts.enigma`: `/dev/ciN` with bare SPDUs.
    pub enigma: bool,
    /// Set once any CA device initialised (`has_ci`).
    pub has_ci: bool,
    /// `opts.cache_dir` for the CI+ authdata files.
    #[cfg_attr(not(feature = "ci-plus"), allow(dead_code))]
    cache_dir: String,
    /// `--ci-plus`: runtime CI+ selection policy (`auto`, `off`, or allowed slot list).
    ci_plus_mode: CiPlusMode,
    /// `--ci-plus-certs`: optional override for the CI+ PEM certificate directory.
    ci_plus_cert_dir: Option<String>,
    /// `--ci-plus-recovery` in ms, applied to every slot (0 disables it).
    ci_plus_recovery_ms: i64,
    /// `--cam-menu-unsolicited`, applied to every slot.
    unsolicited_mmi: UnsolicitedMmi,
    /// `--cam-menu-snapshot` paths, applied to every slot.
    snapshot_paths: Vec<Vec<(u64, u8)>>,
    /// `--ddci-capture` APDU trace, applied to every slot.
    apdu_sink: Option<ApduSink>,
    /// `--cam-recovery` in ms, applied to every slot (0 disables it).
    cam_recovery_ms: i64,
    /// Zap guard of `--cam-recovery`, applied to every slot (on unless `--cam-recovery-no-zap-guard`).
    cam_recovery_zap_guard: bool,
    /// Opt-in Step 3 (`--cam-recovery-reset`), applied to every slot (off by default).
    cam_recovery_reset: bool,
    /// `/dev/ciN` slots currently claimed by Enigma2 DVR loopbacks (`ddci_loopback_owns_slot`).
    loopback_slots: BTreeSet<u32>,
}

fn index(i: i32) -> Option<usize> {
    usize::try_from(i).ok().filter(|&i| i < MAX_ADAPTERS)
}

impl CaRegistry {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            devices: (0..MAX_ADAPTERS).map(|_| None).collect(),
            clock,
            enigma: false,
            has_ci: false,
            cache_dir: "/var/cache/minisatip".to_owned(),
            ci_plus_mode: CiPlusMode::Auto,
            ci_plus_cert_dir: None,
            ci_plus_recovery_ms: 0,
            unsolicited_mmi: UnsolicitedMmi::default(),
            snapshot_paths: Vec::new(),
            apdu_sink: None,
            cam_recovery_ms: 0,
            cam_recovery_zap_guard: true,
            cam_recovery_reset: false,
            loopback_slots: BTreeSet::new(),
        }
    }

    /// Marks `/dev/ci{slot}` as claimed by an Enigma2 loopback DDCI adapter.
    pub fn claim_loopback_slot(&mut self, slot: u32) {
        self.loopback_slots.insert(slot);
    }

    /// Releases a loopback claim on `/dev/ci{slot}` so live tuners may use it.
    pub fn release_loopback_slot(&mut self, slot: u32) {
        self.loopback_slots.remove(&slot);
    }

    /// True when any Enigma2 loopback currently owns `/dev/ci{slot}`.
    pub fn loopback_owns_slot(&self, slot: u32) -> bool {
        self.enigma && self.loopback_slots.contains(&slot)
    }

    /// True when a live Enigma2 tuner currently holds `/dev/ci{slot}` open.
    pub fn slot_live_held(&self, slot: u32) -> bool {
        self.devices
            .iter()
            .flatten()
            .any(|c| c.has_link() && c.ca_mode == CaMode::Enigma && c.ci_slot == slot)
    }

    /// Sets the directory CI+ authdata is cached in (`opts.cache_dir`).
    pub fn set_cache_dir(&mut self, dir: &str) {
        self.cache_dir = dir.to_owned();
    }

    /// Sets the runtime CI+ selection policy (`--ci-plus`).
    pub fn set_ci_plus_mode(&mut self, mode: CiPlusMode) {
        self.ci_plus_mode = mode;
    }

    /// Overrides the CI+ PEM certificate directory (`--ci-plus-certs`).
    pub fn set_ci_plus_cert_dir(&mut self, dir: Option<String>) {
        self.ci_plus_cert_dir = dir;
    }

    /// Sets `--ci-plus-recovery` for every slot, existing or allocated later.
    pub fn set_ci_plus_recovery_ms(&mut self, ms: i64) {
        self.ci_plus_recovery_ms = ms;
        for dev in self.iter_mut() {
            dev.recovery_timeout_ms = ms;
        }
    }

    /// Sets `--cam-menu-snapshot` for every slot, existing or allocated later.
    pub fn set_menu_snapshot(&mut self, paths: Vec<Vec<(u64, u8)>>) {
        for dev in self.iter_mut() {
            dev.snapshot_paths = paths.clone();
        }
        self.snapshot_paths = paths;
    }

    /// Sets `--cam-menu-unsolicited` for every slot, existing or allocated later.
    pub fn set_unsolicited_mmi(&mut self, mode: UnsolicitedMmi) {
        self.unsolicited_mmi = mode;
        for dev in self.iter_mut() {
            dev.unsolicited_mmi = mode;
        }
    }

    /// Sets the APDU trace hook for every slot, existing or allocated later.
    pub fn set_apdu_sink(&mut self, sink: Option<ApduSink>) {
        for dev in self.iter_mut() {
            dev.apdu_sink = sink.clone();
        }
        self.apdu_sink = sink;
    }

    /// Sets `--cam-recovery` for every slot, existing or allocated later.
    pub fn set_cam_recovery_ms(&mut self, ms: i64) {
        self.cam_recovery_ms = ms;
        for dev in self.iter_mut() {
            dev.cam_recovery_timeout_ms = ms;
        }
    }

    /// Sets the `--cam-recovery` zap guard for every slot, existing or allocated later.
    pub fn set_cam_recovery_zap_guard(&mut self, on: bool) {
        self.cam_recovery_zap_guard = on;
        for dev in self.iter_mut() {
            dev.cam_recovery_zap_guard = on;
        }
    }

    /// Enables or disables opt-in Step 3 `--cam-recovery-reset` for every slot.
    pub fn set_cam_recovery_reset(&mut self, on: bool) {
        self.cam_recovery_reset = on;
        for dev in self.iter_mut() {
            dev.cam_recovery_reset = on;
        }
    }

    pub fn get(&self, i: i32) -> Option<&CaDevice> {
        self.devices.get(index(i)?)?.as_ref()
    }

    pub fn get_mut(&mut self, i: i32) -> Option<&mut CaDevice> {
        self.devices.get_mut(index(i)?)?.as_mut()
    }

    /// The device of slot `i`, allocated on first use (`alloc_ca_device`).
    pub fn device(&mut self, i: usize) -> &mut CaDevice {
        let clock = Arc::clone(&self.clock);
        let recovery = self.ci_plus_recovery_ms;
        let unsolicited = self.unsolicited_mmi;
        let cam_recovery = self.cam_recovery_ms;
        let zap_guard = self.cam_recovery_zap_guard;
        let reset = self.cam_recovery_reset;
        let dev = self.devices[i].get_or_insert_with(|| CaDevice::new(i, clock));
        dev.recovery_timeout_ms = recovery;
        dev.unsolicited_mmi = unsolicited;
        dev.snapshot_paths = self.snapshot_paths.clone();
        dev.cam_recovery_timeout_ms = cam_recovery;
        dev.cam_recovery_zap_guard = zap_guard;
        dev.cam_recovery_reset = reset;
        if dev.apdu_sink.is_none() {
            dev.apdu_sink = self.apdu_sink.clone();
        }
        dev
    }

    /// `set_ca_channels`: the `-c` CAIDs, appended to each slot and kept over the CAM's.
    pub fn set_ca_channels(&mut self, channels: &[ms_config::CaChannels]) {
        for c in channels {
            let Some(i) = index(i32::from(c.adapter)) else {
                continue;
            };
            let dev = self.device(i);
            for &caid in &c.caids {
                if dev.caids.len() < MAX_CAID {
                    // `ca_device_t::caid[]` is uint16_t.
                    dev.caids.push(caid as u16);
                    dev.has_forced_caids = true;
                }
            }
        }
    }

    pub fn insert(&mut self, mut dev: CaDevice) {
        let i = dev.id;
        dev.recovery_timeout_ms = self.ci_plus_recovery_ms;
        dev.cam_recovery_timeout_ms = self.cam_recovery_ms;
        dev.cam_recovery_zap_guard = self.cam_recovery_zap_guard;
        dev.cam_recovery_reset = self.cam_recovery_reset;
        self.devices[i] = Some(dev);
    }

    pub fn remove(&mut self, i: usize) -> Option<CaDevice> {
        self.devices[i].take()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut CaDevice> {
        self.devices.iter_mut().flatten()
    }

    /// `is_ca_initializing`: enabled but not INITIALIZED, so PMTs keep retrying.
    pub fn is_ca_initializing(&self, i: i32) -> bool {
        self.get(i)
            .is_some_and(|d| d.enabled && d.state != CaState::Initialized)
    }

    /// `get_ca_caids_string` ("0B00, 0B01"), bounded like `strlcatf` into `max_len` bytes.
    pub fn caids_string(&mut self, i: usize, max_len: usize) -> String {
        let mut s = String::new();
        for c in self.device(i).caids() {
            s.push_str(&format!("{c:04X}, "));
        }
        s.truncate(max_len.saturating_sub(1));
        if s.len() > 1 {
            s.truncate(s.len() - 2);
        }
        s
    }

    /// `dvbca_init_dev`: opens the CA device of an adapter and starts the link.
    pub fn init_dev(&mut self, ad: &AdapterInfo, opener: &mut dyn CaOpener) -> InitResult {
        let Some(i) = index(ad.id) else {
            return InitResult::NoRetry;
        };
        if self.devices[i]
            .as_ref()
            .is_some_and(|c| c.state == CaState::Initialized)
        {
            return InitResult::Ok;
        }
        if !matches!(ad.kind, AdapterKind::Dvb | AdapterKind::Ci) {
            return InitResult::NoRetry;
        }
        let mode = ad.ca_mode(self.enigma);
        let ci_slot = match mode {
            CaMode::EnigmaDdci => {
                let Some(slot) = ad.ci_slot else {
                    ms_log::log!("no usable CI slot for loopback adapter {}", ad.id);
                    return InitResult::NoRetry;
                };
                ms_log::log!("loopback adapter {} auto-picked CI slot {}", ad.id, slot);
                slot
            }
            CaMode::Enigma => {
                let slot = u32::try_from(ad.id).unwrap_or(0);
                // Loopback owns its CI slot; the enigma tuner stands down.
                if self.loopback_owns_slot(slot) {
                    ms_log::log!(
                        "CI slot {} owned by the loopback, skip adapter {}",
                        slot,
                        ad.id
                    );
                    return InitResult::NoRetry;
                }
                slot
            }
            CaMode::Dvb | CaMode::Ddci => ad.fe,
        };
        let ca_path = ad.ca_path(self.enigma);
        let mut link = match opener.open(&ca_path) {
            Ok(l) => l,
            Err(_) if mode == CaMode::EnigmaDdci => {
                // Loopback with no stack fails loudly instead of inheriting has_ci.
                ms_log::log!(
                    "No CA device for loopback adapter {}: file {}",
                    ad.id,
                    ca_path
                );
                return InitResult::NoRetry;
            }
            Err(_) if mode.is_enigma() && self.has_ci => {
                ms_log::log!(
                    "No CA device detected on adapter {}: enabling already registered CAs",
                    ad.id
                );
                return InitResult::Ok;
            }
            Err(_) => {
                ms_log::log!(
                    "No CA device detected on adapter {}: file {}",
                    ad.id,
                    ca_path
                );
                return InitResult::NoRetry;
            }
        };
        link.flush_input();
        let is_enigma = mode.is_enigma();
        let ci_plus_allowed = self.ci_plus_mode.allows_adapter(i);
        let ci_plus_explicit_slots = matches!(self.ci_plus_mode, CiPlusMode::Slots(_));
        #[cfg(feature = "ci-plus")]
        let has_custom_cert_dir = self.ci_plus_cert_dir.is_some();
        let has_root_cert = match self.ci_plus_cert_dir.as_deref() {
            Some(dir) => Path::new(dir).join("root.pem").exists(),
            None => opener.has_ciplus_root_cert(),
        };
        #[cfg(feature = "ci-plus")]
        let cache_dir = self.cache_dir.clone();
        #[cfg(feature = "ci-plus")]
        let cert_dir = self
            .ci_plus_cert_dir
            .clone()
            .unwrap_or_else(|| opener.ciplus_cert_dir());
        let c = self.device(i);
        c.set_link(Some(link));
        c.id = i;
        c.ci_slot = ci_slot;
        c.ca_mode = mode;
        c.mode = if is_enigma {
            LinkMode::Enigma
        } else {
            LinkMode::Tpdu
        };
        c.state = CaState::Inactive;
        c.ready_since = -1;
        c.sock = None;
        c.pending_tag = 0;
        c.pending_session = 0;
        c.pending_since = -1;
        c.mmi_error_since = -1;
        c.last_key_ms = -1;
        c.key = [[0; 16]; 2];
        c.iv = [[0; 16]; 2];
        c.push_event(HostEvent::Opened);
        if !ci_plus_allowed {
            c.force_ci = true;
        }
        #[cfg(not(feature = "ci-plus"))]
        {
            // DEV-151: CI+ is not built in, so every slot stays on plain CI.
            if !c.force_ci {
                if has_root_cert {
                    ms_log::log!(
                        "CA {}: CI+ certificates found but CI+ is not supported, using plain CI",
                        c.id
                    );
                } else if ci_plus_explicit_slots {
                    ms_log::log!(
                        "CA {}: CI+ requested by --ci-plus but CI+ is not supported, using plain CI",
                        c.id
                    );
                }
                c.force_ci = true;
            }
        }
        #[cfg(feature = "ci-plus")]
        {
            // ca.cpp:3982-3985: no root certificate means plain CI.
            if !c.force_ci && !has_root_cert {
                if ci_plus_explicit_slots || has_custom_cert_dir {
                    ms_log::log!(
                        "CA {}: {}/root.pem not found, using plain CI",
                        c.id,
                        cert_dir
                    );
                }
                c.force_ci = true;
            }
            c.set_ciplus_paths(&cert_dir, &cache_dir);
        }
        if !is_enigma && !c.slot_present() {
            ms_log::log!("CA {}: no module in slot, deferring init", c.id);
            c.init_failed();
            return InitResult::Retry;
        }
        let ok = if is_enigma {
            c.init_enigma()
        } else {
            c.init_en50221()
        };
        if !ok {
            c.init_failed();
            return InitResult::Retry;
        }
        c.enabled = true;
        #[cfg(feature = "ci-plus")]
        if !c.force_ci {
            ms_log::log!("CA {}: CI+ content control enabled (experimental)", c.id);
        }
        c.report_state("init");
        self.has_ci = true;
        InitResult::Ok
    }

    /// `dvbca_close_dev`: closes only a device stuck in INACTIVE.
    pub fn close_dev(&mut self, ad: &AdapterInfo) {
        if let Some(c) = self.get_mut(ad.id)
            && c.enabled
            && c.state == CaState::Inactive
        {
            c.request_close();
        }
    }

    /// `ca_reconnect`, every second: retries enabled devices that lost their handle.
    pub fn reconnect(
        &mut self,
        adapter: impl Fn(usize) -> Option<AdapterInfo>,
        opener: &mut dyn CaOpener,
    ) {
        let now = self.clock.tick_ms();
        for i in 0..MAX_ADAPTERS {
            if !self.devices[i]
                .as_ref()
                .is_some_and(|c| c.reconnect_due(now))
            {
                continue;
            }
            let Some(ad) = adapter(i).filter(|a| a.enabled) else {
                continue;
            };
            ms_log::log!("Trying to reconnect to CA {}", i);
            let r = self.init_dev(&ad, opener);
            let next = match r {
                InitResult::Ok => 0,
                _ => self.clock.tick_ms() + CA_RECONNECT_INTERVAL_MS,
            };
            if let Some(c) = self.devices[i].as_mut() {
                c.reconnect_next_try = next;
            }
        }
    }

    /// `ca_close` for socket `sock` of slot `sid`; guards bad slots like C++.
    pub fn close(&mut self, sid: i32, sock: u64) -> bool {
        self.get_mut(sid).is_some_and(|c| c.close(sock))
    }

    /// `ca_timeout` for slot `sid`.
    pub fn timeout(&mut self, sid: i32) {
        if let Some(c) = self.get_mut(sid) {
            c.timeout();
        }
    }

    /// `ca_read` for slot `sid`.
    pub fn read(&mut self, sid: i32, spdu: &[u8]) {
        if let Some(c) = self.get_mut(sid) {
            c.handle_spdu(spdu);
        }
    }
}

/// `get_authdata_filename`: CI+ auth cache file; the name ends at NUL, and `/`
/// and bytes outside printable ASCII become `_` so it stays in `cache_dir`.
pub fn authdata_filename(cache_dir: &str, slot: u32, ci_name: &[u8]) -> String {
    let name: String = ci_name
        .iter()
        .take(CI_NAME_MAX)
        .take_while(|&&b| b != 0)
        .map(|&b| {
            if b == b' ' {
                '_'
            } else if (0x21..=0x7e).contains(&b) && b != b'/' {
                b as char
            } else {
                '_'
            }
        })
        .collect();
    format!("{cache_dir}/ci_auth_{name}_{slot}.bin")
}
