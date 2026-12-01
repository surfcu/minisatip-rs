//! The descrambler as a data-plane stage, driven by messages from the control plane.

use std::fmt;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use ms_ca::{CaEvent, CwAlgo};
use ms_config::DropEncrypted;
use ms_ts::TsStage;

use super::cipher::CipherRegistry;
use super::pipeline::{AdapterPid, Descrambler, ServiceStats};

/// Messages to an adapter's descrambler.
pub enum DescramblerCommand {
    /// Track a service and map its elementary PIDs to it.
    AddService {
        /// PMT slot id.
        pmt_id: usize,
        /// PIDs whose scrambled packets belong to the service.
        pids: Vec<u16>,
    },
    /// Remap a service's PIDs and keep its CWs; adds it when unknown.
    UpdatePids {
        /// PMT slot id.
        pmt_id: usize,
        /// PIDs whose scrambled packets belong to the service.
        pids: Vec<u16>,
    },
    /// Updates the service name used in late-CW and margin logs.
    SetServiceName {
        /// PMT slot id.
        pmt_id: usize,
        /// Service name from SDT.
        name: String,
    },
    /// Resets decrypt stamps and undecrypted counters on `start_pmt`.
    ResetStamps {
        /// PMT slot id.
        pmt_id: usize,
    },
    /// Re-validate the next CW (`disable_cw` after a CAPMT send).
    DisableCw {
        /// PMT slot id.
        pmt_id: usize,
    },
    /// Stop tracking a service and drop its CWs.
    RemoveService {
        /// PMT slot id.
        pmt_id: usize,
    },
    /// A CA driver event; only `ControlWord` is used.
    Ca(CaEvent),
    /// A CI+ key with its IV (`send_cw_to_all_pmts`).
    CwWithIv {
        /// PMT slot id of the service.
        pmt_id: usize,
        /// Descrambling algorithm.
        algo: CwAlgo,
        /// 0 = even, 1 = odd.
        parity: u8,
        /// Key bytes.
        cw: Vec<u8>,
        /// AES-CBC IV.
        iv: [u8; 16],
        /// CW lifetime (`expiry_s`).
        expiry_s: i64,
        /// Keep the key and IV out of diagnostics.
        redact: bool,
    },
    /// Whether a CA serves this adapter (`ad->ca_mask != 0`).
    SetCaActive(bool),
    /// Whether `pids=all` is streamed with `-o ~` (no dropping).
    SetPidsAll(bool),
    /// Replies with the decrypt statistics.
    Query(Sender<DescramblerStats>),
    /// The adapter pid table: pid, active, claiming PMT.
    SetAdapterPids(Vec<AdapterPid>),
}

impl fmt::Debug for DescramblerCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AddService { pmt_id, pids } => f
                .debug_struct("AddService")
                .field("pmt_id", pmt_id)
                .field("pids", pids)
                .finish(),
            Self::UpdatePids { pmt_id, pids } => f
                .debug_struct("UpdatePids")
                .field("pmt_id", pmt_id)
                .field("pids", pids)
                .finish(),
            Self::SetServiceName { pmt_id, name } => f
                .debug_struct("SetServiceName")
                .field("pmt_id", pmt_id)
                .field("name", name)
                .finish(),
            Self::ResetStamps { pmt_id } => f
                .debug_struct("ResetStamps")
                .field("pmt_id", pmt_id)
                .finish(),
            Self::DisableCw { pmt_id } => {
                f.debug_struct("DisableCw").field("pmt_id", pmt_id).finish()
            }
            Self::RemoveService { pmt_id } => f
                .debug_struct("RemoveService")
                .field("pmt_id", pmt_id)
                .finish(),
            Self::Ca(CaEvent::ControlWord {
                pmt_id,
                algo,
                parity,
                icam_ecm,
                ..
            }) => f
                .debug_struct("ControlWord")
                .field("pmt_id", pmt_id)
                .field("algo", algo)
                .field("parity", parity)
                .field("cw", &"<redacted>")
                .field("icam_ecm", icam_ecm)
                .finish(),
            Self::Ca(event) => fmt::Debug::fmt(event, f),
            Self::CwWithIv {
                pmt_id,
                algo,
                parity,
                expiry_s,
                redact,
                ..
            } => f
                .debug_struct("CwWithIv")
                .field("pmt_id", pmt_id)
                .field("algo", algo)
                .field("parity", parity)
                .field("cw", &"<redacted>")
                .field("iv", &"<redacted>")
                .field("expiry_s", expiry_s)
                .field("redact", redact)
                .finish(),
            Self::SetCaActive(active) => f.debug_tuple("SetCaActive").field(active).finish(),
            Self::SetPidsAll(on) => f.debug_tuple("SetPidsAll").field(on).finish(),
            Self::Query(_) => f.write_str("Query(..)"),
            Self::SetAdapterPids(table) => f.debug_tuple("SetAdapterPids").field(table).finish(),
        }
    }
}

/// Decrypt statistics of one adapter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DescramblerStats {
    /// Per-service stamps, by PMT id.
    pub services: Vec<ServiceStats>,
    /// Packets left scrambled (`ad->dec_err`).
    pub dec_err: u64,
    /// Clear data packets (pid above 0x1F) while the CA is active.
    pub clear_pkts: u64,
    /// `ad_decerr`: dec errors of the two busiest active pids.
    pub ad_decerr: u64,
    /// Cumulative (pid, scrambled, clear) totals, never reset.
    pub pid_totals: Vec<(u16, u64, u64)>,
}

/// Settings of one adapter's descrambler.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StageConfig {
    /// `-E` undecrypted packet handling.
    pub drop_encrypted: DropEncrypted,
    /// `-o ~` (`opts.pids_all_no_dec`).
    pub pids_all_no_dec: bool,
    /// Fill `DescramblerStats::pid_totals` (`--cam-recovery` only).
    pub report_pid_totals: bool,
}

impl Default for StageConfig {
    fn default() -> Self {
        Self {
            drop_encrypted: DropEncrypted::Drop,
            pids_all_no_dec: false,
            report_pid_totals: false,
        }
    }
}

/// [`Descrambler`] behind a command channel; runs on the adapter thread.
pub struct DescramblerStage {
    commands: Receiver<DescramblerCommand>,
    descrambler: Descrambler,
    config: StageConfig,
    ca_active: bool,
    pids_all: bool,
    clock: Box<dyn FnMut() -> i64 + Send>,
}

impl DescramblerStage {
    /// A stage whose clock counts ms from `origin`, the control plane's tick base.
    pub fn new(
        registry: CipherRegistry,
        config: StageConfig,
        origin: Instant,
    ) -> (Sender<DescramblerCommand>, Self) {
        let clock = move || origin.elapsed().as_millis() as i64;
        Self::with_clock(registry, config, Box::new(clock))
    }

    /// A stage with an injected clock (ms).
    pub fn with_clock(
        registry: CipherRegistry,
        config: StageConfig,
        clock: Box<dyn FnMut() -> i64 + Send>,
    ) -> (Sender<DescramblerCommand>, Self) {
        let (tx, commands) = mpsc::channel();
        let stage = Self {
            commands,
            descrambler: Descrambler::new(registry),
            config,
            ca_active: false,
            pids_all: false,
            clock,
        };
        (tx, stage)
    }

    /// The wrapped descrambler.
    pub fn descrambler(&self) -> &Descrambler {
        &self.descrambler
    }

    fn handle(&mut self, command: DescramblerCommand, now: i64) {
        match command {
            DescramblerCommand::AddService { pmt_id, pids } => {
                self.descrambler.add_service(pmt_id, &pids)
            }
            DescramblerCommand::UpdatePids { pmt_id, pids } => {
                self.descrambler.set_service_pids(pmt_id, &pids)
            }
            DescramblerCommand::SetServiceName { pmt_id, name } => {
                self.descrambler.set_service_name(pmt_id, name)
            }
            DescramblerCommand::ResetStamps { pmt_id } => self.descrambler.reset_stamps(pmt_id),
            DescramblerCommand::DisableCw { pmt_id } => self.descrambler.disable_cw(pmt_id),
            DescramblerCommand::RemoveService { pmt_id } => self.descrambler.remove_service(pmt_id),
            DescramblerCommand::Ca(CaEvent::ControlWord {
                pmt_id,
                algo,
                parity,
                cw,
                icam_ecm,
            }) => {
                // DVBAPI sends no IV and no expiry (`send_cw(..., NULL, 0, ...)`).
                let _ = self
                    .descrambler
                    .send_cw(pmt_id, algo, parity, &cw, None, 0, icam_ecm, now);
            }
            DescramblerCommand::Ca(_) => {}
            DescramblerCommand::CwWithIv {
                pmt_id,
                algo,
                parity,
                cw,
                iv,
                expiry_s,
                redact,
            } => {
                let _ = if redact {
                    self.descrambler.send_cw_redacted(
                        pmt_id,
                        algo,
                        parity,
                        &cw,
                        Some(&iv),
                        expiry_s,
                        0,
                        now,
                    )
                } else {
                    self.descrambler
                        .send_cw(pmt_id, algo, parity, &cw, Some(&iv), expiry_s, 0, now)
                };
            }
            DescramblerCommand::SetCaActive(active) => self.ca_active = active,
            DescramblerCommand::SetPidsAll(on) => self.pids_all = on,
            DescramblerCommand::Query(reply) => {
                let _ = reply.send(DescramblerStats {
                    services: self.descrambler.all_stats(),
                    dec_err: self.descrambler.dec_err(),
                    clear_pkts: self.descrambler.clear_pkts(),
                    ad_decerr: self.descrambler.adapter_decerr(),
                    pid_totals: if self.config.report_pid_totals {
                        self.descrambler.pid_totals()
                    } else {
                        Vec::new()
                    },
                });
            }
            DescramblerCommand::SetAdapterPids(table) => {
                self.descrambler.set_adapter_pids(&table);
            }
        }
    }

    /// Applies pending commands without processing a buffer.
    pub fn drain_commands(&mut self) {
        let now = (self.clock)();
        while let Ok(command) = self.commands.try_recv() {
            self.handle(command, now);
        }
    }
}

impl TsStage for DescramblerStage {
    fn process(&mut self, buf: &mut [u8]) {
        let now = (self.clock)();
        while let Ok(command) = self.commands.try_recv() {
            self.handle(command, now);
        }
        // Clear-text adapters pass through untouched, like `ad->ca_mask == 0`.
        if !self.ca_active {
            self.descrambler.count_packets(buf, self.pids_all);
            return;
        }
        let pids_all = self.config.drop_encrypted != DropEncrypted::Send
            && self.config.pids_all_no_dec
            && self.pids_all;
        if !self.descrambler.has_services() {
            self.descrambler.count_and_mark_pids_null(
                buf,
                self.pids_all,
                self.config.drop_encrypted,
                pids_all,
            );
            return;
        }
        self.descrambler.count_packets(buf, self.pids_all);
        self.descrambler.decrypt_stream(buf, now);
        self.descrambler
            .mark_pids_null(buf, self.config.drop_encrypted, pids_all);
    }

    fn tick(&mut self) {
        self.drain_commands();
    }
}
