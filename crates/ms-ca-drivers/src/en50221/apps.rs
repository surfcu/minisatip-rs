//! Application resources (`APP_*_handler`/`_create`/`_close` in ca.cpp).

use super::asn1::decode_len;
#[cfg(feature = "ci-plus")]
use super::ciplus::cc::CcAction;
use super::consts::*;
#[cfg(feature = "ci-plus")]
use super::device::CcKeyBytes;
use super::device::{CaDevice, CaState, HostEvent, MmiKind, MmiPage, MmiSnapshot, UnsolicitedMmi};
use super::resources::App;

/// `#define DEFAULT_LOG LOG_DVBCA` (ca.cpp:52).
const DEFAULT_LOG: u32 = ms_log::LOG_DVBCA;

/// A C `%s` of `bytes`: everything up to the first NUL.
fn c_str(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end])
}

/// `ca_send_datetime` body: MJD then BCD hours, minutes, seconds (UTC).
pub fn date_time_body(unix: u64) -> [u8; 5] {
    crate::ddci::utc_time_bcd(unix)
}

/// Texts of an MMI menu/list body (title, subtitle, bottom, items), as `APP_MMI_handler` walks it.
pub fn mmi_menu_lines(id: usize, body: &[u8]) -> Vec<String> {
    let mut lines = Vec::new();
    let Some((&first, mut data)) = body.split_first() else {
        return lines;
    };
    let n = if first == 0xFF {
        0
    } else {
        usize::from(first) + 1
    };
    let max_lines = n + 3;
    let mut pending: Vec<u8> = Vec::new();
    ms_log::log!("CA {} ======= MMI menu =======", id);
    while lines.len() < max_lines {
        if data.len() < 4 {
            break;
        }
        let idx = lines.len();
        let text_tag = (u32::from(data[0]) << 16) | (u32::from(data[1]) << 8) | u32::from(data[2]);
        ms_log::debugm!(
            "[{}] text tag: {:02x} {:02x} {:02x}",
            idx,
            data[0],
            data[1],
            data[2]
        );
        if text_tag != TAG_TEXT_LAST && text_tag != TAG_TEXT_MORE {
            ms_log::log!("CA {} unexpected MMI text tag: {:06X}", id, text_tag);
            break;
        }
        data = &data[3..];
        let Some((len, llen)) = decode_len(data) else {
            if data.len() >= 3 {
                ms_log::log!(
                    "CA {} asn_1_decode failed: {:02X} {:02X} {:02X}",
                    id,
                    data[0],
                    data[1],
                    data[2]
                );
            } else {
                ms_log::log!("CA {} asn_1_decode failed (truncated)", id);
            }
            break;
        };
        data = &data[llen..];
        ms_log::debugm!("[{}] {} bytes text", idx, len);
        let Some(text) = data.get(..len) else {
            break;
        };
        ms_log::log!("[UI {}] {}", idx, c_str(text));
        if text_tag == TAG_TEXT_MORE {
            let room = (MAX_MMI_TEXT_LEN * 4).saturating_sub(pending.len());
            pending.extend_from_slice(&text[..text.len().min(room)]);
        } else if pending.is_empty() {
            lines.push(String::from_utf8_lossy(text).into_owned());
        } else {
            let room = (MAX_MMI_TEXT_LEN * 4).saturating_sub(pending.len());
            pending.extend_from_slice(&text[..text.len().min(room)]);
            lines.push(String::from_utf8_lossy(&pending).into_owned());
            pending.clear();
        }
        data = &data[len..];
    }
    ms_log::log!("======================");
    lines
}

/// FNV-1a over the page lines, each ended by a newline, to group equal pages.
pub(super) fn text_hash<'a>(lines: impl IntoIterator<Item = &'a str>) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for line in lines {
        for byte in line.bytes().chain(std::iter::once(b'\n')) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

impl CaDevice {
    fn app_of(&self, idx: usize) -> Option<App> {
        self.sessions[idx].map(|s| s.handler.app)
    }

    /// The handler's `create`, run right after the open session response.
    pub(super) fn app_create(&mut self, idx: usize, resource: u32) {
        match self.app_of(idx) {
            Some(App::ResourceManager) => {
                ms_log::log!("RM Created");
                self.write_apdu(idx, TAG_PROFILE_ENQUIRY, &[]);
            }
            Some(App::AppInfo) => {
                if let Some(s) = self.sessions[idx].as_mut() {
                    s.ai_version = (resource & 0x3F) as u8;
                }
                let version = self.sessions[idx].map_or(0, |s| s.ai_version);
                ms_log::log!(
                    "APP_AI_create: CAM requested version {} of the Application Information resource",
                    version
                );
                self.write_apdu(idx, TAG_APP_INFO_ENQUIRY, &[]);
            }
            Some(App::CaSupport) => {
                self.write_apdu(idx, TAG_CA_INFO_ENQUIRY, &[]);
            }
            Some(App::ContentControl) => {
                self.uri_mask = if resource == CIPLUS_APP_CC_RESOURCEID {
                    1
                } else {
                    3
                };
                #[cfg(feature = "ci-plus")]
                {
                    let mask = self.uri_mask;
                    self.cc_state().set_uri_mask(mask);
                }
            }
            Some(App::HostLanguage) => {
                ms_log::log!("APP_LANG_create: Sending language to the CAM");
                self.write_apdu(idx, CIPLUS_TAG_COUNTRY_REPLY, b"USA");
                self.write_apdu(idx, CIPLUS_TAG_LANG_REPLY, b"eng");
            }
            _ => {}
        }
    }

    /// The handler's `close`; only CA support has one (MMI ends a `--cam-menu` request).
    pub(super) fn app_close(&mut self, idx: usize) {
        if self.app_of(idx) == Some(App::Mmi) {
            self.snapshot_closed();
            self.end_menu();
        }
        if self.app_of(idx) == Some(App::CaSupport) {
            ms_log::log!("Closed the CA session for CA {}", self.id);
            self.state = CaState::Active;
            self.ready_since = -1;
            self.push_event(HostEvent::CaSessionClosed);
        }
    }

    /// The handler's callback for one APDU.
    pub(super) fn app_apdu(&mut self, idx: usize, tag: u32, data: &[u8]) {
        match self.app_of(idx) {
            Some(App::ResourceManager) => self.rm_apdu(idx, tag),
            Some(App::AppInfo) => self.ai_apdu(idx, tag, data),
            Some(App::CaSupport) => self.ca_apdu(tag, data),
            Some(App::DateTime) => {
                match tag {
                    TAG_DATE_TIME_ENQUIRY => {
                        if let Some(&secs) = data.first() {
                            self.datetime_response_interval = u64::from(secs) * 1000;
                        }
                    }
                    _ => ms_log::log!("unexpected tag in APP_DateTime_handler (0x{:x})", tag),
                }
                self.send_datetime();
            }
            Some(App::Mmi) => self.mmi_apdu(idx, tag, data),
            Some(App::HostLanguage) => match tag {
                CIPLUS_TAG_COUNTRY_ENQ => {
                    ms_log::log!("country answered with '{}'", "USA");
                    self.write_apdu(idx, CIPLUS_TAG_COUNTRY_REPLY, b"USA");
                }
                CIPLUS_TAG_LANG_ENQ => {
                    ms_log::log!("language answered with '{}'", "eng");
                    self.write_apdu(idx, CIPLUS_TAG_LANG_REPLY, b"eng");
                }
                _ => ms_log::log!("unknown host lac apdu tag {:02x}", tag),
            },
            Some(App::CamUpgrade) => {
                ms_log::log!("CAM_fw_upgrade_receive");
                match tag {
                    CIPLUS_TAG_FIRMWARE_UPGR => {
                        ms_log::log!("CI+ CA{} Firmware Upgrade Command detected... ", self.id);
                        self.write_apdu(idx, CIPLUS_TAG_FIRMWARE_UPGR_REPLY, &[0]);
                    }
                    CIPLUS_TAG_FIRMWARE_UPGR_PRGRS => {
                        if let Some(&percent) = data.get(4) {
                            ms_log::log!(
                                "CI+ CA{} Firmware Upgrade Progress {} percents",
                                self.id,
                                percent
                            );
                        }
                    }
                    CIPLUS_TAG_FIRMWARE_UPGR_COMPLT => {
                        if let Some(&status) = data.get(4) {
                            ms_log::log!(
                                "CI+ CA{} Firmware Upgrade Complete (reset status {})",
                                self.id,
                                status
                            );
                            if status < 2 {
                                self.request_close();
                            }
                        }
                    }
                    _ => ms_log::log!("unknown fw upgrade apdu tag {:06X}", tag),
                }
            }
            Some(App::OperatorProfile) => self.oprf_apdu(idx, tag, data),
            Some(App::Empty) => ms_log::log!("Got unhandled resource {:06X}", tag),
            Some(App::ContentControl) => self.cc_apdu(idx, tag, data),
            None => {}
        }
    }

    /// `CIPLUS_APP_CC_handler`: the state machine answers, the device applies.
    #[cfg(feature = "ci-plus")]
    fn cc_apdu(&mut self, idx: usize, tag: u32, data: &[u8]) {
        let actions = self.cc_state().handle(tag, data);
        for action in actions {
            match action {
                CcAction::Apdu { tag, body } => {
                    self.write_apdu(idx, tag, &body);
                }
                CcAction::NewKey { parity, key, iv } => {
                    let slot = usize::from(parity);
                    if slot < 2 {
                        self.key[slot] = key;
                        self.iv[slot] = iv;
                        self.parity = parity;
                        // A key arrived: the slot is alive and any MMI recovery is off.
                        self.last_key_ms = self.now();
                        self.mmi_error_since = -1;
                        self.push_event(HostEvent::CcKey {
                            parity,
                            key: CcKeyBytes(key),
                            iv: CcKeyBytes(iv),
                        });
                    }
                }
                CcAction::DisableCws => self.push_event(HostEvent::CcDisableCws),
                CcAction::ForceCi => self.force_ci = true,
            }
        }
    }

    /// Plain CI: content control is not handled.
    #[cfg(not(feature = "ci-plus"))]
    fn cc_apdu(&mut self, _idx: usize, _tag: u32, _data: &[u8]) {}

    fn rm_apdu(&mut self, idx: usize, tag: u32) {
        match tag {
            TAG_PROFILE => {
                self.write_apdu(idx, TAG_PROFILE_CHANGE, &[]);
            }
            TAG_PROFILE_ENQUIRY => {
                ms_log::log!(
                    "Populating {} resources",
                    if self.force_ci { "CI" } else { "CI+" }
                );
                let ids = super::resources::populate_resources(self.force_ci);
                self.write_apdu(idx, TAG_PROFILE, &ids);
            }
            _ => ms_log::log!("unexpected tag in ResourceManagerHandle (0x{:x})", tag),
        }
    }

    fn ai_apdu(&mut self, idx: usize, tag: u32, data: &[u8]) {
        let number = self.sessions[idx].map_or(0, |s| s.number);
        ms_log::log!(
            "RECV ciplus AI msg CA {}, session_num {}, resource_id {:x}",
            self.id,
            number,
            tag
        );
        match tag {
            CIPLUS_TAG_APP_INFO => {
                ms_log::hexdump!("CIPLUS_TAG_APP_INFO", data);
                if data.len() < 6 {
                    ms_log::log!(
                        "CA {}: application info too short ({})",
                        self.id,
                        data.len()
                    );
                } else {
                    ms_log::log!("  Application type: {:02x}", data[0]);
                    ms_log::log!(
                        "  Application manufacturer: {:04X}",
                        (u16::from(data[2]) << 8) | u16::from(data[1])
                    );
                    ms_log::log!(
                        "  Manufacturer code: {:04X}",
                        (u16::from(data[4]) << 8) | u16::from(data[3])
                    );
                    let n = usize::from(data[5]).min(data.len() - 6).min(CI_NAME_MAX);
                    if n > 0 {
                        self.set_ci_name(&data[6..6 + n]);
                    }
                    ms_log::log!("  CAM Name: {} ({})", self.ci_name(), n);
                    if self.sessions[idx].is_some_and(|s| s.ai_version >= 3) {
                        ms_log::log!("setting CI+ CAM data rate to {} Mbps", "96");
                        self.write_apdu(idx, CI_DATA_RATE_INFO, &[CIPLUS_DATA_RATE_96_MBPS]);
                    }
                }
            }
            CIPLUS_TAG_CICAM_RESET => {
                ms_log::hexdump!("CIPLUS_TAG_CICAM_RESET", data);
                ms_log::log!("CA {} Reset requested", self.id);
                self.request_close();
            }
            _ => ms_log::log!("unexpected tag in CIPLUS_APP_AI_handler (0x{:x})", tag),
        }
    }

    fn ca_apdu(&mut self, tag: u32, data: &[u8]) {
        if tag != TAG_CA_INFO {
            ms_log::log!("APP_CA_handler: unexpected tag (0x{:x})", tag);
            return;
        }
        if self.state != CaState::Initialized {
            self.ready_since = self.now();
        }
        self.state = CaState::Initialized;
        self.report_state("ready");
        if !self.has_forced_caids {
            let chunks = data.as_chunks::<2>().0;
            if chunks.len() > MAX_CAID {
                ms_log::log!(
                    "CA{}: CAM reported more CAIDs than MAX_CAID limit ({}), truncating",
                    self.id,
                    MAX_CAID
                );
            }
            self.caids = chunks
                .iter()
                .take(MAX_CAID)
                .map(|c| u16::from_be_bytes(*c))
                .collect();
        }
        for &caid in &self.caids {
            ms_log::log!("   Supported CA ID: {:04X} for CA{}", caid, self.id);
        }
        let caids = self.caids.clone();
        self.push_event(HostEvent::CaInfo { caids });
    }

    /// `ca_send_datetime`: sent when a DATE_TIME session exists, re-armed either way.
    pub(super) fn send_datetime(&mut self) {
        let body = date_time_body(self.clock.unix_time());
        if let Some(idx) = self.find_session_for_resource(EN50221_APP_DATETIME_RESOURCEID) {
            let number = self.sessions[idx].map_or(0, |s| s.number);
            ms_log::log!(
                "Sending time to CA {} to session {}, response interval: {}",
                self.id,
                number,
                self.datetime_response_interval
            );
            self.write_apdu(idx, TAG_DATE_TIME, &body);
        }
        self.datetime_next_send = self.now() + self.datetime_response_interval as i64;
    }

    fn mmi_apdu(&mut self, idx: usize, tag: u32, data: &[u8]) {
        ms_log::hexdump!("Got MMI: ", data);
        match tag {
            TAG_DISPLAY_CONTROL if data.len() >= 2 => {
                if data[0] == MMI_DISPLAY_CONTROL_CMD_ID_SET_MMI_MODE {
                    let number = self.sessions[idx].map_or(0, |s| s.number);
                    ms_log::log!(
                        "mmi display ctl cb received for CA {} session_num {} cmd_id 0x{:02x} mmi_mode {}",
                        self.id,
                        number,
                        data[0],
                        data[1]
                    );
                    let reply = [MMI_DISPLAY_REPLY_ID_MMI_MODE_ACK, data[1]];
                    self.write_apdu(idx, TAG_DISPLAY_REPLY, &reply);
                }
            }
            TAG_ENQUIRY if data.len() >= 2 => {
                let solicited = self.menu_open();
                #[cfg(feature = "ci-plus")]
                if !solicited {
                    self.note_mmi_error();
                }
                let blind = data[0] & 0x01 != 0;
                let answer_len = data[1];
                let text_bytes = &data[2..data.len().min(2 + 255)];
                let text = String::from_utf8_lossy(text_bytes).into_owned();
                ms_log::log!(
                    "MMI enquiry from CAM in CA {}:  {} ({}{} digits)",
                    self.id,
                    c_str(text_bytes),
                    if blind { "blind " } else { "" },
                    answer_len
                );
                let hash = text_hash([text.as_str()]);
                let prompt = text.clone();
                self.push_event(HostEvent::MmiEnquiry {
                    text,
                    blind,
                    answer_len,
                    solicited,
                });
                if solicited && self.snapshot_walking() {
                    // A status snapshot never sends the PIN: cancel and end the path.
                    self.write_apdu(idx, TAG_ANSWER, &[MMI_ANSW_ID_CANCEL]);
                    self.snapshot_end_path(true);
                    self.record_mmi(MmiSnapshot {
                        kind: MmiKind::Enquiry,
                        open: false,
                        solicited,
                        title: prompt,
                        subtitle: String::new(),
                        bottom: String::new(),
                        choices: Vec::new(),
                        blind,
                        answer_len,
                        text_hash: hash,
                        action: "snapshot".to_owned(),
                        seq: 0,
                        updated_ms: 0,
                    });
                    self.report_menu("enquiry", 0, 1, hash, "snapshot", solicited);
                    return;
                }
                let pin_matches = !self.pin.is_empty() && self.pin.len() == usize::from(answer_len);
                let answer = if pin_matches {
                    ms_log::log!("answering to PIN enquiry");
                    let mut answer = vec![MMI_ANSW_ID_ANSWER];
                    answer.extend_from_slice(&self.pin);
                    self.write_apdu(idx, TAG_ANSWER, &answer);
                    "pin"
                } else if solicited {
                    self.write_apdu(idx, TAG_ANSWER, &[MMI_ANSW_ID_CANCEL]);
                    "cancel"
                } else {
                    "close"
                };
                if solicited {
                    // A request waits for the CAM's next page instead of closing.
                    self.menu_request_ms = self.now();
                    self.mmi_page = None;
                } else {
                    self.write_apdu(idx, TAG_CLOSE_MMI, &[MMI_CLOSE_MMI_CMD_ID_IMMEDIATE]);
                    self.end_menu();
                }
                self.record_mmi(MmiSnapshot {
                    kind: MmiKind::Enquiry,
                    open: false,
                    solicited,
                    title: prompt,
                    subtitle: String::new(),
                    bottom: String::new(),
                    choices: Vec::new(),
                    blind,
                    answer_len,
                    text_hash: hash,
                    action: answer.to_owned(),
                    seq: 0,
                    updated_ms: 0,
                });
                // A prompt the configured PIN answers is not a stuck CAM.
                if !solicited && !pin_matches {
                    self.note_cam_recovery_mmi();
                    self.snapshot_trigger();
                }
                self.report_menu("enquiry", 0, 1, hash, answer, solicited);
            }
            TAG_LIST_LAST | TAG_MENU_LAST => {
                let solicited = self.menu_open();
                #[cfg(feature = "ci-plus")]
                if !solicited {
                    self.note_mmi_error();
                }
                if !solicited {
                    self.note_cam_recovery_mmi();
                }
                let lines = mmi_menu_lines(self.id, data);
                let items = lines.len().saturating_sub(3);
                let (kind, mmi_kind, page) = if tag == TAG_LIST_LAST {
                    ("list", MmiKind::List, MmiPage::List)
                } else {
                    ("menu", MmiKind::Menu, MmiPage::Menu { items })
                };
                let hash = text_hash(lines.iter().map(String::as_str));
                let count = lines.len();
                let title = lines.first().cloned().unwrap_or_default();
                let subtitle = lines.get(1).cloned().unwrap_or_default();
                let bottom = lines.get(2).cloned().unwrap_or_default();
                let choices = if lines.len() > 3 {
                    lines[3..].to_vec()
                } else {
                    Vec::new()
                };
                self.push_event(HostEvent::MmiMenu { lines, solicited });
                let answer = if solicited && self.snapshot_walking() {
                    let menu_items = (tag == TAG_MENU_LAST).then_some(items);
                    self.snapshot_page(idx, menu_items, hash);
                    "snapshot"
                } else if solicited {
                    self.menu_request_ms = self.now();
                    self.mmi_page = Some(page);
                    "request"
                } else if self.snapshot_started() {
                    // A leftover of the snapshot's walk: closed with no choice (still arms recovery).
                    self.write_apdu(idx, TAG_CLOSE_MMI, &[MMI_CLOSE_MMI_CMD_ID_IMMEDIATE]);
                    "snapshot"
                } else {
                    self.snapshot_trigger();
                    match self.unsolicited_mmi {
                        UnsolicitedMmi::Answer1 | UnsolicitedMmi::Answer0 => {
                            let (choice, name) = if self.unsolicited_mmi == UnsolicitedMmi::Answer1
                            {
                                (0x01, "1")
                            } else {
                                (0x00, "0")
                            };
                            self.write_apdu(idx, TAG_MENU_ANSWER, &[choice]);
                            self.write_apdu(idx, TAG_CLOSE_MMI, &[MMI_CLOSE_MMI_CMD_ID_IMMEDIATE]);
                            name
                        }
                        UnsolicitedMmi::Open => {
                            if self.mmi_hold_ms < 0 {
                                self.mmi_hold_ms = self.now();
                            }
                            self.mmi_page = Some(page);
                            "open"
                        }
                    }
                };
                self.record_mmi(MmiSnapshot {
                    kind: mmi_kind,
                    open: self.mmi_page.is_some(),
                    solicited,
                    title,
                    subtitle,
                    bottom,
                    choices,
                    blind: false,
                    answer_len: 0,
                    text_hash: hash,
                    action: answer.to_owned(),
                    seq: 0,
                    updated_ms: 0,
                });
                self.report_menu(kind, items, count, hash, answer, solicited);
            }
            TAG_CLOSE_MMI => {
                ms_log::log!(
                    "APP_MMI_handler: CA {} unknown tag resource {:06X}",
                    self.id,
                    tag
                );
                // The CAM left its menu: later pages are unsolicited again.
                self.snapshot_closed();
                self.end_menu();
            }
            TAG_LIST_MORE | TAG_MENU_MORE => {
                ms_log::log!(
                    "APP_MMI_handler: CA {} unknown tag resource {:06X}",
                    self.id,
                    tag
                );
                let kind = if tag == TAG_LIST_MORE {
                    "list_more"
                } else {
                    "menu_more"
                };
                let solicited = self.menu_open();
                self.report_menu(kind, 0, 0, 0, "none", solicited);
            }
            // C++ reads these unchecked; the port leaves short APDUs alone.
            TAG_DISPLAY_CONTROL | TAG_ENQUIRY => {}
            _ => ms_log::log!(
                "APP_MMI_handler: CA {} unknown tag resource {:06X}",
                self.id,
                tag
            ),
        }
    }

    /// Sends one `cam_menu` diag event for the page just handled.
    fn report_menu(
        &self,
        kind: &str,
        items: usize,
        lines: usize,
        hash: u64,
        answer: &str,
        solicited: bool,
    ) {
        ms_log::diag::events::cam_menu(&ms_log::diag::events::CamMenu {
            ca: i64::try_from(self.id).unwrap_or(0),
            kind,
            items: items as u64,
            lines: lines as u64,
            text_hash: hash,
            answer,
            solicited,
        });
    }

    /// Arms CI+ key recovery when a CI+ CAM reports an MMI error, not on plain CI
    /// and not before the first key. No C++ equivalent.
    #[cfg(feature = "ci-plus")]
    fn note_mmi_error(&mut self) {
        if self.force_ci
            || self.recovery_timeout_ms <= 0
            || self.mmi_error_since >= 0
            || self.last_key_ms < 0
        {
            return;
        }
        self.mmi_error_since = self.now();
    }

    fn oprf_apdu(&mut self, idx: usize, tag: u32, data: &[u8]) {
        const SEARCH: [u8; 8] = [0x03, 0x01, 0x16, 0x19, 0x02, 0x43, 0x79, 0x00];
        const TUNE_STATUS: [u8; 5] = [0xFF, 0x00, 0x00, 0x30, 0x00];
        ms_log::hexdump!("CIPLUS_APP_OPRF_handler", data);
        match tag {
            CIPLUS_TAG_OPERATOR_STATUS | CIPLUS_TAG_OPERATOR_SEARCH_STATUS if data.len() >= 3 => {
                let initialized = data[1] & (1 << 5) != 0;
                ms_log::log!(
                    "Received {} APDU: \n  info version:    {}\n  profile type:    {}\n  initialized:     {}\n  refresh request: {}\n  error:           {}\n",
                    if tag == CIPLUS_TAG_OPERATOR_STATUS {
                        "operator_status"
                    } else {
                        "operator_search_status"
                    },
                    data[0] >> 5,
                    data[1] >> 6,
                    u8::from(initialized),
                    data[1] & 0x3,
                    data[2] >> 4
                );
                if tag == CIPLUS_TAG_OPERATOR_STATUS && !initialized {
                    ms_log::log!(
                        "Initializing operator_info_req since profile is not initialized yet"
                    );
                    self.write_apdu(idx, CIPLUS_TAG_OPERATOR_INFO_REQ, &[]);
                }
            }
            CIPLUS_TAG_OPERATOR_INFO => {
                if data.len() >= 3 {
                    let lang = data.get(10..13).unwrap_or_default();
                    let name_len = usize::from(data.get(13).copied().unwrap_or(0));
                    let name = data.get(14..14 + name_len).unwrap_or_default();
                    ms_log::log!(
                        "Received operator_info APDU: \n  info valid:                  {}\n  info version:                {}\n  cicam original network id:   {}\n  language code:               {}\n  profile_name:                {}\n",
                        u8::from(data[0] & (1 << 3) != 0),
                        data[0] & 0x07,
                        (u16::from(data[1]) << 8) + u16::from(data[2]),
                        c_str(lang),
                        c_str(name)
                    );
                }
                self.write_apdu(idx, CIPLUS_TAG_OPERATOR_SEARCH_START, &SEARCH);
            }
            CIPLUS_TAG_OPERATOR_TUNE => {
                if let Some(&descr_len) = data.get(1) {
                    ms_log::log!(
                        "Received operator_tune APDU with {} descriptor bytes",
                        descr_len
                    );
                }
                self.write_apdu(idx, CIPLUS_TAG_OPERATOR_TUNE_STATUS, &TUNE_STATUS);
            }
            _ => ms_log::log!("unknown OPRF apdu tag {:03x}", tag),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_time_is_mjd_and_bcd() {
        // 2023-11-14 22:13:20 UTC, MJD 60262
        assert_eq!(
            date_time_body(1_700_000_000),
            [0xEB, 0x66, 0x22, 0x13, 0x20]
        );
        assert_eq!(date_time_body(0), [0x9E, 0x8B, 0, 0, 0]);
        assert_eq!(
            date_time_body(1_700_000_000),
            ms_fakecam::host::date_time_body(1_700_000_000)
        );
    }

    #[test]
    fn menu_lines_follow_choice_count() {
        // two choices: title, subtitle, bottom, then the items
        let mut b = vec![0x01];
        for t in ["Title", "Sub", "Bottom", "One", "Two"] {
            b.extend_from_slice(&[0x9F, 0x88, 0x03, t.len() as u8]);
            b.extend_from_slice(t.as_bytes());
        }
        assert_eq!(
            mmi_menu_lines(0, &b),
            ["Title", "Sub", "Bottom", "One", "Two"]
        );
        b[0] = 0xFF;
        assert_eq!(mmi_menu_lines(0, &b), ["Title", "Sub", "Bottom"]);
        assert!(mmi_menu_lines(0, &b[..6]).is_empty());
        assert!(mmi_menu_lines(0, &[]).is_empty());
    }

    #[test]
    fn menu_lines_join_text_more_and_reject_unexpected_text_tag() {
        let append = |buf: &mut Vec<u8>, tag: u32, bytes: &[u8]| {
            buf.extend_from_slice(&tag.to_be_bytes()[1..]);
            if bytes.len() < 0x80 {
                buf.push(bytes.len() as u8);
            } else {
                buf.extend_from_slice(&[0x82, (bytes.len() >> 8) as u8, bytes.len() as u8]);
            }
            buf.extend_from_slice(bytes);
        };
        let mut menu = vec![0x01];
        append(&mut menu, TAG_TEXT_MORE, b"Split ");
        append(&mut menu, TAG_TEXT_LAST, b"Title");
        append(&mut menu, TAG_TEXT_LAST, b"Sub");
        append(&mut menu, TAG_TEXT_LAST, b"Bottom");
        append(&mut menu, TAG_TEXT_MORE, &[b'X'; 600]);
        append(&mut menu, TAG_TEXT_LAST, &[b'Y'; 600]);
        append(&mut menu, TAG_TEXT_LAST, b"Item2");
        menu.extend_from_slice(&[0x00, 0x00]);
        let lines = mmi_menu_lines(0, &menu);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], "Split Title");
        assert_eq!(lines[1], "Sub");
        assert_eq!(lines[2], "Bottom");
        assert_eq!(lines[3].len(), MAX_MMI_TEXT_LEN * 4);
        assert!(lines[3].starts_with(&"X".repeat(600)));
        assert!(lines[3].ends_with(&"Y".repeat(420)));
        assert_eq!(lines[4], "Item2");

        let mut bad = vec![0x00];
        append(&mut bad, TAG_TEXT_LAST, b"Title");
        append(&mut bad, 0x9F8899, b"Bad");
        append(&mut bad, TAG_TEXT_LAST, b"Bottom");
        assert_eq!(mmi_menu_lines(0, &bad), ["Title"]);
    }
}
