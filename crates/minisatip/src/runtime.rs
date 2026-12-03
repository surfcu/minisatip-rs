//! Server runtime: listeners, the RTSP/HTTP control loop and adapter data planes.
//!
//! The control plane is a single thread driving [`SessionManager`]; every
//! accepted connection has a reader thread that parses requests and forwards
//! them here. Adapters run on their own data-plane threads.

use std::collections::{HashMap, HashSet};
use std::io::{self, IoSlice, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use ms_config::{DVB_CHARSET_LATIN1, DropEncrypted, Options};
use ms_net::bandwidth::Bandwidth;
use ms_net::bind::{BindOptions, resolve_bind_opts};
use ms_net::dataplane::{AdapterHandle, Command, DataPlaneConfig, DataPlaneTuner, EventWake};
use ms_net::handler::{HandlerContext, StreamBackend, StreamType, handle_http, handle_rtsp};
use ms_net::output::{OutputConfig, StreamOutput, UdpTarget};
use ms_net::response::format_http_date;
use ms_net::rtsp::{ParseOutcome, Protocol, Request, parse_request_logged};
use ms_net::session::{DescribeOptions, SessionManager, UdpBinder};
use ms_net::socket::{DEFAULT_FIFO_SIZE, MAX_SOCKS};
use ms_net::ssdp::{
    ANNOUNCE_INTERVAL_MS, SharedIdentity, SsdpConfig, SsdpServer, UdpSsdpIo, read_boot_id, uuid4,
};
use ms_net::web::{ApiFeatures, RuntimeState, WebConfig, WebService, format_asctime};
use ms_sched::{
    AdapterConfig, AdapterTuner, MAX_ADAPTERS, MAX_DELSYS, Scheduler, SwitchType, TuneError,
};
use ms_ts::TsStage;
use ms_tuner::satipc::{
    MAX_DVBAPI_SYSTEMS, SatipServer, SatipcConfig, SatipcTuner, delsys_code, fetch_satip_xml,
    parse_satip_servers, parse_satip_xml,
};
use ms_tuner::{
    DeliverySystem, FileReplayConfig, FileReplayTuner, Pacing, PidSet, TuneParams, Tuner,
};

#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
use ms_tuner::linux_dvb::{
    self, DemuxMode, DiseqcParams, LinuxDeviceTree, LinuxDvbTuner, LinuxFrontendProbe,
    LinuxSecDevice, MasterRegistry, SWITCH_JESS, SWITCH_SLAVE, SWITCH_UNICABLE, TUNER_FORCE_NO,
    TUNER_FORCE_SNR_DECIBEL, TUNER_FORCE_SNR_PERCENT, TUNER_FORCE_STRENGTH_DECIBEL,
    TUNER_FORCE_STRENGTH_PERCENT,
};

use crate::ca::CaRuntime;
use crate::sys;

const READ_TIMEOUT: Duration = Duration::from_millis(100);
/// `set_linux_socket_timeout`: 1 s 100 ms (socketworks.cpp:374-386, :560).
const WRITE_TIMEOUT: Duration = Duration::from_millis(1100);
/// Control-loop idle tick matching C++ `SELECT_TIMEOUT` (socketworks.h:85).
const LOOP_TICK: Duration = Duration::from_millis(100);
/// Fast control-loop tick while DVBAPI sockets or deferred CA syncs are active.
const FAST_TICK: Duration = Duration::from_millis(20);
/// Poll interval while replies are waiting for the socket to drain.
const PENDING_POLL: Duration = Duration::from_millis(2);
#[cfg(target_os = "linux")]
const ACCEPT_POLL: Duration = Duration::from_millis(1000);
#[cfg(not(target_os = "linux"))]
const ACCEPT_POLL: Duration = Duration::from_millis(200);
#[cfg(target_os = "linux")]
const CONN_IDLE_POLL_MS: i32 = 1000;
/// `set_linux_socket_timeout`: 1 s 100 ms (socketworks.cpp:374-386).
const SSDP_READ_TIMEOUT: Duration = Duration::from_millis(1100);
const OUTPUT_FLUSH_TIMEOUT: Duration = Duration::from_millis(1100);
const PENDING_STALL: Duration = Duration::from_secs(30);
const SATIP_XML_DEADLINE: Duration = Duration::from_secs(15);
const IDLE_CONN_TIMEOUT: Duration = Duration::from_secs(60);
const THREAD_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Fixed runtime values shared by every request.
struct ServerConfig {
    bind_ip: IpAddr,
    advertised_host: String,
    http_host: String,
    rtsp_host: String,
    start_rtp: u16,
    rtsp_port: u16,
    timeout_ms: u32,
    udp_threshold: i32,
    tcp_threshold: i32,
    fifo_size: usize,
    rrtp: Option<String>,
    /// `--bind-dev`: applied as `SO_BINDTODEVICE` to every socket.
    bind_dev: Option<String>,
    /// `-H`/`--output-buffer`: RTP/RTCP `SO_SNDBUF` when positive.
    output_buffer: i32,
}

/// Settings shared by start-up and dynamically added satipc adapters.
#[derive(Debug, Clone)]
struct SatipSettings {
    start_rtp: u16,
    adapter_timeout_ms: i64,
    bind_dev_ip: Option<IpAddr>,
    receive_buffer: i32,
    adapter_buffer: i32,
    threshold_ms: i64,
    emulate_pids_all: bool,
    global_strength: f32,
    global_snr: f32,
    multipliers: Vec<(u8, f32, f32)>,
    enabled_adapters: Option<Vec<u8>>,
}

impl SatipSettings {
    fn from_options(opts: &Options, start_rtp: u16) -> Self {
        Self {
            start_rtp,
            adapter_timeout_ms: i64::from(opts.adapter_timeout),
            // bind_dev_ip(): the address of `--bind-dev`, never `--bind`.
            bind_dev_ip: opts
                .bind_dev
                .as_deref()
                .and_then(ms_net::sys::dev_ip)
                .map(IpAddr::V4),
            receive_buffer: opts.satipc_buffer,
            adapter_buffer: opts.adapter_buffer,
            threshold_ms: ms_net::dataplane::clamp_threshold(opts.udp_threshold),
            emulate_pids_all: opts.emulate_pids_all,
            global_strength: opts.strength_multiplier,
            global_snr: opts.snr_multiplier,
            multipliers: opts
                .signal_multipliers
                .iter()
                .map(|entry| (entry.adapter, entry.strength, entry.snr))
                .collect(),
            enabled_adapters: opts.enabled_adapters.clone(),
        }
    }

    /// `ad->strength_multiplier` / `ad->snr_multiplier` for `aid`.
    fn signal_multipliers(&self, aid: usize) -> (f32, f32) {
        let adapter = u8::try_from(aid).ok();
        self.multipliers
            .iter()
            .rev()
            .find(|(entry, _, _)| Some(*entry) == adapter)
            .map_or(
                (self.global_strength, self.global_snr),
                |(_, strength, snr)| (*strength, *snr),
            )
    }

    fn adapter_disabled(&self, aid: usize) -> bool {
        self.enabled_adapters
            .as_ref()
            .is_some_and(|list| u8::try_from(aid).map_or(true, |id| !list.contains(&id)))
    }
}

/// One configured satipc adapter (`satip[i]` with its host and port).
struct SatipAdapter {
    aid: usize,
    host: String,
    port: u16,
    delsys: DeliverySystem,
    transport: ms_tuner::satipc::Transport,
}

/// Result of one background `--satip-xml` fetch: `(url, over_tcp, host, xml)`.
type SatipXmlFetch = (String, bool, String, String);

/// `--satip-xml` polling state (`satip_getxml` timer).
struct SatipXmlPoll {
    urls: Vec<String>,
    over_tcp: bool,
    next: Instant,
    interval: Duration,
    /// Results of the fetch thread, present while a fetch is in flight.
    fetched: Option<Receiver<SatipXmlFetch>>,
    started_at: Option<Instant>,
    cancel: Option<Arc<AtomicBool>>,
}

impl SatipXmlPoll {
    /// Collects completed fetches; a disconnected or timed-out worker clears the slot.
    fn drain(&mut self) -> Vec<SatipXmlFetch> {
        let mut results = Vec::new();
        let mut disconnected = false;
        if let Some(receiver) = self.fetched.as_ref() {
            loop {
                match receiver.try_recv() {
                    Ok(result) => results.push(result),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.fetched = None;
            self.started_at = None;
            self.cancel = None;
        } else if self
            .started_at
            .is_some_and(|started| started.elapsed() >= SATIP_XML_DEADLINE)
        {
            if let Some(cancel) = self.cancel.take() {
                cancel.store(true, Ordering::Relaxed);
            }
            self.fetched = None;
            self.started_at = None;
            ms_log::log!(
                "satip_getxml: timed out after {} ms",
                SATIP_XML_DEADLINE.as_millis()
            );
        }
        results
    }

    /// Spawns the fetch thread when due and none is already in flight.
    fn fetch_due(&mut self, now: Instant) {
        if now < self.next || self.fetched.is_some() {
            return;
        }
        self.next = now + self.interval;
        let urls = self.urls.clone();
        let over_tcp = self.over_tcp;
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);
        match thread::Builder::new()
            .name("satip-xml".to_owned())
            .spawn(move || {
                for url in urls {
                    if cancel_worker.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Ok((host, xml)) = fetch_satip_xml(&url)
                        && (cancel_worker.load(Ordering::Relaxed)
                            || sender.send((url, over_tcp, host, xml)).is_err())
                    {
                        break;
                    }
                }
            }) {
            Ok(_) => {
                self.fetched = Some(receiver);
                self.started_at = Some(now);
                self.cancel = Some(cancel);
            }
            Err(error) => {
                ms_log::log!("satip-xml thread spawn failed: {}", error);
            }
        }
    }
}

/// An RTSP connection request forwarded by a reader thread.
struct ConnectionRequest {
    conn_id: u64,
    protocol: Protocol,
    peer: SocketAddr,
    local_ip: String,
    writer: TcpStream,
    request: Request,
    /// Read events on the connection so far (`sockets::iteration`).
    reads: u64,
    /// File descriptor of the connection socket (`s->sock` in the read logs).
    fd: i32,
    /// Bytes parsed for this request (`rlen` in the read logs).
    len: usize,
    /// The request bytes, captured only when `LOG_HTTP` is enabled
    /// (minisatip.cpp:1227-1232, 1555-1559).
    raw: Vec<u8>,
}

enum Inbound {
    Opened(u64, Arc<AtomicUsize>),
    Request(Box<ConnectionRequest>),
    /// An interleaved RTP/RTCP frame was received (minisatip.cpp:1187-1189).
    Interleaved(u64),
    /// The connection socket closed; the descriptor is logged as `s->sock`.
    Closed(u64, i32),
    /// Coalesced wakeup from a data-plane or CA worker thread.
    Wake,
}

#[cfg(target_os = "linux")]
type ShutdownWake = Option<Arc<ms_net::sys::WakeFd>>;
#[cfg(not(target_os = "linux"))]
type ShutdownWake = Option<()>;

/// Bytes the main loop could not send without blocking.
struct PendingReply {
    writer: TcpStream,
    data: Vec<u8>,
    offset: usize,
    close_when_flushed: bool,
    last_progress: Instant,
}

/// Outputs started by PLAY/GET, tracked so they can be stopped or re-targeted.
struct ActiveOutput {
    conn_id: u64,
    adapter: i32,
    epoch: u64,
    stream_type: StreamType,
    dest: Option<SocketAddr>,
    /// SSRC last pushed to the data plane (`sid->ssrc`).
    ssrc: u32,
    /// SRT socket last started on the data plane (`sid->srt_sock`).
    srt_sock: i32,
}

/// Placeholder for adapters that exist in the device table but were not opened.
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
struct UnavailableTuner;

#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
impl AdapterTuner for UnavailableTuner {
    fn tune(&mut self, _params: &TuneParams) -> Result<(), TuneError> {
        Err(TuneError::Hardware)
    }
}

/// Enabled stream slots, refreshed by the control loop for the heartbeat.
static ACTIVE_STREAMS: AtomicUsize = AtomicUsize::new(0);

/// Active streams as the status page counts them.
pub fn active_streams() -> u64 {
    ACTIVE_STREAMS.load(Ordering::Relaxed) as u64
}

struct Runtime {
    config: ServerConfig,
    session: SessionManager,
    handles: Vec<Option<AdapterHandle>>,
    thresholds: [Option<i64>; MAX_ADAPTERS],
    outputs: HashMap<i32, ActiveOutput>,
    conn_streams: HashMap<u64, i32>,
    conn_states: HashMap<u64, Arc<AtomicUsize>>,
    started: Instant,
    start_unix: i64,
    /// Process-wide counters fed by every data plane, including satipc
    /// adapters added later by the XML poll.
    bandwidth: Arc<Bandwidth>,
    satip: SatipSettings,
    satip_adapters: Vec<SatipAdapter>,
    xml_poll: Option<SatipXmlPoll>,
    ca: CaRuntime,
    /// Close timeout armed on HTTP connections (`s->timeout_ms`).
    close_timeouts: HashMap<u64, i32>,
    pending_replies: HashMap<u64, PendingReply>,
    overflow_logged: HashSet<u64>,
    event_wake: Option<EventWake>,
}

impl Runtime {
    fn new(
        opts: &Options,
        config: ServerConfig,
        uuid: String,
        bootid: i32,
        device_id: i32,
        identity: SharedIdentity,
        event_wake: Option<EventWake>,
    ) -> Result<Self, String> {
        let mut scheduler = Scheduler::new();
        apply_enabled_adapters(&mut scheduler, opts);
        // Any `-A` entry enables virtual DiSEqC (adapter.cpp:1816).
        scheduler.set_absolute_switch(!opts.absolute_sources.is_empty());
        scheduler.set_pmt_scan(opts.pmt_scan != 0);
        scheduler.set_emulate_pids_all(opts.emulate_pids_all);
        scheduler.set_drop_encrypted(opts.drop_encrypted != DropEncrypted::Send);
        let sdt_charset = if opts.sdt_charset == DVB_CHARSET_LATIN1 {
            ms_psi::CharsetOverride::Latin1
        } else {
            ms_psi::CharsetOverride::Auto
        };
        scheduler.set_sdt_charset(sdt_charset);
        let replay = std::env::var_os("MINISATIP_REPLAY").map(PathBuf::from);
        let replay_enabled = replay.is_some();
        let mut handles: Vec<Option<AdapterHandle>> = (0..MAX_ADAPTERS).map(|_| None).collect();
        let bandwidth = Arc::new(Bandwidth::new());
        let mut ca = CaRuntime::new(opts);

        if let Some(path) = replay {
            // DEV-283: replay adapters get a fake CAM only through MINISATIP_REPLAY_CA.
            #[cfg(unix)]
            let replay_ca = std::env::var("MINISATIP_REPLAY_CA")
                .ok()
                .filter(|template| !template.is_empty());
            #[cfg(unix)]
            if let Some(template) = &replay_ca {
                let dvbca = crate::dvbca::Dvbca::spawn_with_wake(
                    ca.dvbca_settings(),
                    Box::new(crate::replay_ca::ReplayCaOpener::new(template.clone())),
                    Arc::new(ms_ca_drivers::en50221::SystemClock::default()),
                    event_wake.clone(),
                )
                .map_err(|error| format!("cannot start the CA thread: {error}"))?;
                ca.attach_dvbca(&mut scheduler, dvbca);
            }
            // DDCI attaches before replay tuners so tuners receive DdciStage.
            #[cfg(unix)]
            let replay_ddci = std::env::var("MINISATIP_REPLAY_DDCI")
                .ok()
                .map(|raw| crate::replay_ca::parse_ddci_paths(&raw))
                .unwrap_or_default();
            #[cfg(unix)]
            let replay_hub = (!replay_ddci.is_empty()).then(crate::ddci::DdciHub::new);
            #[cfg(unix)]
            if let Some(hub) = replay_hub.as_ref() {
                ca.attach_ddci(&mut scheduler, hub.clone());
            }
            let (tuner_ids, first_ddci_slot) =
                replay_tuner_slots(opts, &scheduler, replay_adapter_count());
            for aid in tuner_ids {
                let tuner = FileReplayTuner::open(
                    &path,
                    FileReplayConfig {
                        looping: true,
                        pacing: replay_pacing(),
                    },
                )
                .map_err(|error| format!("cannot replay {}: {error}", path.display()))?;
                let handle = spawn_adapter(
                    opts,
                    aid,
                    Box::new(tuner),
                    Some(Arc::clone(&bandwidth)),
                    ca.stages(aid),
                    event_wake.clone(),
                )?;
                let bridge = DataPlaneTuner::from_handle(&handle);
                scheduler.add_adapter(aid, adapter_config(), Box::new(bridge));
                // 1-based `fe=` -> adapter number, as for DVB adapters below.
                scheduler.set_fe_map_entry(aid, aid as i16);
                handles[aid] = Some(handle);
                // A replay adapter is adapterN/ca0 (pa = N, fn = 0 in the C++ patch).
                #[cfg(unix)]
                if replay_ca.is_some() {
                    ca.dvbca_init_dev(ms_ca_drivers::en50221::AdapterInfo::dvb(
                        aid as i32, aid as u32, 0,
                    ));
                }
            }
            #[cfg(unix)]
            if let Some(hub) = replay_hub {
                spawn_replay_ddci(
                    opts,
                    ReplayDdciSpec {
                        first_slot: first_ddci_slot,
                        paths: &replay_ddci,
                        hub: &hub,
                        has_ca: replay_ca.is_some(),
                    },
                    &mut scheduler,
                    &mut handles,
                    Some(Arc::clone(&bandwidth)),
                    &mut ca,
                    event_wake.clone(),
                )?;
            }
            #[cfg(not(unix))]
            let _ = first_ddci_slot;
        }
        #[cfg(all(feature = "linux-dvb", target_os = "linux"))]
        if !replay_enabled {
            let enigma_ddci = opts.enigma && opts.enigma_ddci && !opts.disable_dvb;
            // find_ddci_adapter: DDCI registers before the tuners get their stages.
            let nodes = if opts.disable_dvb {
                ms_log::log!("DVBCI device detection disabled");
                Vec::new()
            } else {
                crate::ddci::linux::find()
            };
            if opts.enigma && !opts.enigma_ddci && !opts.disable_dvb {
                ms_log::logl!(
                    ms_log::LOG_DDCI,
                    "enigma loopback disabled, pass --enigma-ddci to enable"
                );
            }
            let hub = (!nodes.is_empty() || enigma_ddci).then(crate::ddci::DdciHub::new);
            // tables.cpp:420: with --enigma-ddci, DDCI registers before DVBCA.
            if enigma_ddci && let Some(hub) = hub.as_ref() {
                ca.attach_ddci(&mut scheduler, hub.clone());
            }
            if !opts.disable_dvb {
                let dvbca = crate::dvbca::Dvbca::spawn_with_wake(
                    ca.dvbca_settings(),
                    Box::new(ms_ca_drivers::en50221::sys::DvbCaOpener),
                    Arc::new(ms_ca_drivers::en50221::SystemClock::default()),
                    event_wake.clone(),
                )
                .map_err(|error| format!("cannot start the CA thread: {error}"))?;
                ca.attach_dvbca(&mut scheduler, dvbca);
                if opts.hw_descrambler {
                    let hw = crate::hw::Hw::new(ms_ca_drivers::hw_descrambler::LinuxCaDevice);
                    ca.attach_hw(&mut scheduler, hw);
                } else {
                    // hw_descrambler.cpp:532-533 (`init_hw_descrambler` when disabled).
                    ms_log::log!(
                        "hw_descrambler: --hw-descrambler not enabled, hardware descrambler disabled"
                    );
                }
            }
            if !enigma_ddci && let Some(hub) = hub.as_ref() {
                ca.attach_ddci(&mut scheduler, hub.clone());
            }
            let deferred_dvb_ca = spawn_dvb_adapters(
                opts,
                &mut scheduler,
                &mut handles,
                Some(Arc::clone(&bandwidth)),
                &mut ca,
                enigma_ddci,
                event_wake.clone(),
            )?;
            if let Some(hub) = hub {
                if !nodes.is_empty() {
                    spawn_ddci_adapters(
                        opts,
                        &nodes,
                        &hub,
                        &mut scheduler,
                        &mut handles,
                        Some(Arc::clone(&bandwidth)),
                        &mut ca,
                        event_wake.clone(),
                    )?;
                }
                if enigma_ddci {
                    spawn_enigma_loopback_adapters(
                        opts,
                        &hub,
                        &mut scheduler,
                        &mut handles,
                        Some(Arc::clone(&bandwidth)),
                        &mut ca,
                        event_wake.clone(),
                    )?;
                }
            }
            for info in deferred_dvb_ca {
                ca.dvbca_init_dev(info);
            }
        }

        // find_satip_adapter runs after the local adapters (find_adapters).
        let satip = SatipSettings::from_options(opts, config.start_rtp);
        let mut satip_adapters = Vec::new();
        for server in satip_servers(opts)? {
            let Some(aid) = first_free_satip_slot(&scheduler, &handles, &satip) else {
                // satipc.cpp:2009-2010 (LOG_AND_RETURN in add_satip_server).
                ms_log::log!("MAX_ADAPTERS reached");
                break;
            };
            let handle = spawn_satip(
                &satip,
                &server,
                aid,
                Some(Arc::clone(&bandwidth)),
                ca.stages(aid),
                event_wake.clone(),
            )?;
            let bridge = DataPlaneTuner::from_handle(&handle);
            scheduler.add_adapter(aid, satipc_adapter_config(&server), Box::new(bridge));
            handles[aid] = Some(handle);
            satip_adapters.push(SatipAdapter {
                aid,
                host: server.host,
                port: server.port,
                delsys: server.delsys,
                transport: server.transport,
            });
        }
        let xml_poll = opts.satip_xml.as_deref().and_then(|urls| {
            let urls: Vec<String> = urls
                .split(|c: char| c == ',' || (c as u32) < 33)
                .filter(|url| !url.is_empty())
                .map(str::to_owned)
                .collect();
            if urls.is_empty() {
                return None;
            }
            let interval = xml_poll_interval();
            Some(SatipXmlPoll {
                urls,
                over_tcp: opts.satip_rtsp_over_tcp != 0,
                next: Instant::now() + interval,
                interval,
                fetched: None,
                started_at: None,
                cancel: None,
            })
        });

        // pmt_init_device: CAs registered at start-up may handle every adapter.
        let fast_table_wake = ca.has_dvbapi();
        for (aid, handle) in handles.iter().enumerate().take(MAX_ADAPTERS) {
            if scheduler.adapter(aid).is_some() {
                ca.adapter_added(&mut scheduler, aid);
            }
            if fast_table_wake && let Some(handle) = handle.as_ref() {
                handle.send(Command::SetFastTableWake(true));
            }
        }
        let mut session = SessionManager::with_scheduler(scheduler);
        session.set_bandwidth(Arc::clone(&bandwidth));
        session.set_start_rtp(config.start_rtp);
        session.set_transport_defaults(config.rrtp.clone(), &opts.disc_host);
        session.set_udp_binder(udp_binder(&config));
        session.set_server_timeout_ms(config.timeout_ms);
        session.set_describe_options(DescribeOptions {
            local_host: config.advertised_host.clone(),
            session_id: None,
            session_version: None,
            time: "0 0".to_owned(),
        });

        let web = WebService::new(WebConfig {
            document_root: PathBuf::from(&opts.document_root),
            name_app: opts.name_app.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            uuid: uuid.clone(),
            http_host: config.http_host.clone(),
            rtsp_host: config.rtsp_host.clone(),
            http_port: opts.http_port as i32,
            rtsp_port: opts.rtsp_port,
            xml_path: opts.xml_path.clone(),
            playlist: opts.playlist.clone(),
            bootid,
            device_id,
            force_sadapter: opts.force_sadapter,
            force_tadapter: opts.force_tadapter,
            force_cadapter: opts.force_cadapter,
            features: ApiFeatures::default(),
        })
        .with_identity(identity);
        let mut web = web;
        if cfg!(feature = "diag-log") && opts.log_ring > 0 {
            web = web.with_debug_log(ms_log::diag::ring_dump, ms_log::diag::ring_capacity());
        }
        if cfg!(feature = "diag-log") && opts.cam_menu {
            web = web.with_cam_menu(crate::dvbca::cam_menu_command);
        }
        session.set_web(web);
        // minisatip.cpp:1149-1166; read_http refreshes the current time.
        let start = SystemTime::now();
        session.set_web_runtime(RuntimeState {
            datetime_compile: ms_config::BUILD_DATETIME.to_owned(),
            datetime_start: format_asctime(start),
            datetime_current: " ".to_owned(),
            time_running: "0".to_owned(),
            run_user: sys::run_user(),
            run_pid: i32::try_from(std::process::id()).unwrap_or(0),
            command_line: opts.command_line.clone(),
            start_time: Some(start),
        });

        #[cfg(feature = "srt")]
        if let Some(listener) = start_srt_listener(&config) {
            session.set_srt_listener(listener);
        }
        session.set_web_satipc(build_web_satipc(&satip_adapters));

        Ok(Self {
            config,
            session,
            handles,
            thresholds: [None; MAX_ADAPTERS],
            outputs: HashMap::new(),
            conn_streams: HashMap::new(),
            conn_states: HashMap::new(),
            started: Instant::now(),
            start_unix: sys::now_seconds(),
            bandwidth: Arc::clone(&bandwidth),
            satip,
            satip_adapters,
            xml_poll,
            ca,
            close_timeouts: HashMap::new(),
            pending_replies: HashMap::new(),
            overflow_logged: HashSet::new(),
            event_wake,
        })
    }

    fn run(
        &mut self,
        receiver: &Receiver<Inbound>,
        wake_pending: &AtomicBool,
        shutdown: &AtomicBool,
    ) {
        while !shutdown.load(Ordering::SeqCst) && !sys::shutdown_requested() {
            let tick = if !self.pending_replies.is_empty() {
                PENDING_POLL
            } else if self.ca.needs_fast_tick() {
                FAST_TICK
            } else {
                LOOP_TICK
            };
            match receiver.recv_timeout(tick) {
                Ok(Inbound::Opened(conn_id, state)) => {
                    self.conn_states.insert(conn_id, state);
                }
                Ok(Inbound::Request(message)) => self.handle_request(*message),
                Ok(Inbound::Interleaved(conn_id)) => {
                    if let Some(id) = self.conn_streams.get(&conn_id).copied() {
                        self.session.touch_stream(id);
                    }
                }
                Ok(Inbound::Closed(conn_id, fd)) => {
                    self.close_connection(conn_id, fd);
                    self.conn_states.remove(&conn_id);
                    match self.pending_replies.get_mut(&conn_id) {
                        Some(pending) if pending.offset < pending.data.len() => {
                            pending.close_when_flushed = true;
                        }
                        Some(_) => {
                            self.pending_replies.remove(&conn_id);
                            self.overflow_logged.remove(&conn_id);
                        }
                        None => {
                            self.overflow_logged.remove(&conn_id);
                        }
                    }
                }
                Ok(Inbound::Wake) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // Clear before draining so events/notices queued during drain always re-arm Wake.
            wake_pending.store(false, Ordering::SeqCst);
            self.flush_pending();
            self.expire_streams();
            ACTIVE_STREAMS.store(self.session.active_streams(), Ordering::Relaxed);
            self.drain_events();
            self.poll_satip_xml();
            self.ca.tick(self.session.scheduler_mut(), &self.handles);
        }
        // socketworks.cpp:1009-1010: `run_loop` is 0 once the loop exits.
        ms_log::log!("The main loop ended, run_loop = {}", 0);
    }

    /// `add_satip_server`: installs one satipc adapter in the first free slot.
    fn add_satip_adapter(&mut self, server: SatipServer) -> Result<(), String> {
        let Some(aid) = first_free_satip_slot(self.session.scheduler(), &self.handles, &self.satip)
        else {
            // satipc.cpp:2009-2010.
            ms_log::log_and_return!(Ok(()), "MAX_ADAPTERS reached");
        };
        let stages = self.ca.stages(aid);
        let handle = spawn_satip(
            &self.satip,
            &server,
            aid,
            Some(Arc::clone(&self.bandwidth)),
            stages,
            self.event_wake.clone(),
        )?;
        let bridge = DataPlaneTuner::from_handle(&handle);
        self.session.scheduler_mut().add_adapter(
            aid,
            satipc_adapter_config(&server),
            Box::new(bridge),
        );
        self.ca.adapter_added(self.session.scheduler_mut(), aid);
        if self.ca.has_dvbapi() {
            handle.send(Command::SetFastTableWake(true));
        }
        self.handles[aid] = Some(handle);
        self.thresholds[aid] = None;
        self.satip_adapters.push(SatipAdapter {
            aid,
            host: server.host,
            port: server.port,
            delsys: server.delsys,
            transport: server.transport,
        });
        self.sync_web_satipc();
        Ok(())
    }

    /// `disable_satip_server`: closes the adapters and frees their slots.
    fn remove_satip_server(&mut self, host: &str, port: u16) {
        let aids: Vec<usize> = self
            .satip_adapters
            .iter()
            .filter(|entry| entry.host == host && entry.port == port)
            .map(|entry| entry.aid)
            .collect();
        for aid in aids {
            let adapter = i32::try_from(aid).unwrap_or(i32::MAX);
            let ids: Vec<i32> = (0..ms_net::handler::MAX_STREAMS)
                .filter(|id| {
                    self.session
                        .stream(*id)
                        .is_some_and(|stream| stream.adapter == adapter)
                })
                .collect();
            for id in ids {
                self.stop_output(id);
                self.detach_stream_conns(id);
                self.session.close_stream(id);
            }
            let stale: Vec<i32> = self
                .outputs
                .iter()
                .filter(|(_, active)| active.adapter == adapter)
                .map(|(id, _)| *id)
                .collect();
            for id in stale {
                self.stop_output(id);
                self.detach_stream_conns(id);
                self.session.close_stream(id);
            }
            if let Some(handle) = self.handles[aid].take() {
                handle.stop();
            }
            self.thresholds[aid] = None;
            self.session.scheduler_mut().remove_adapter(aid);
            self.ca.adapter_removed(aid);
        }
        self.satip_adapters
            .retain(|entry| entry.host != host || entry.port != port);
        self.sync_web_satipc();
    }

    fn sync_web_satipc(&mut self) {
        self.session
            .set_web_satipc(build_web_satipc(&self.satip_adapters));
    }

    /// `satip_getxml`: drains background fetches and starts a new pass when due.
    fn poll_satip_xml(&mut self) {
        let Some(poll) = self.xml_poll.as_mut() else {
            return;
        };
        let fetched = poll.drain();
        poll.fetch_due(Instant::now());
        for (url, over_tcp, host, xml) in fetched {
            self.reconcile_satip_xml(&url, over_tcp, host, xml);
        }
    }

    /// `satip_getxml_data`: compares the advertised tuners with the configured
    /// adapters and replaces them when the counts differ.
    fn reconcile_satip_xml(&mut self, url: &str, over_tcp: bool, host: String, xml: String) {
        // Fetch failures and unparsable XML are logged at their source
        // (httpc.cpp:88-144, satipc.cpp:2223).
        let Some(description) = parse_satip_xml(&xml, &host) else {
            return;
        };
        // detect_tuners_satip counts the adapters already configured for host:port.
        let mut detected = [0i32; MAX_DVBAPI_SYSTEMS];
        for entry in &self.satip_adapters {
            if entry.host == description.host
                && entry.port == description.port
                && let Ok(code) = usize::try_from(delsys_code(entry.delsys))
                && let Some(count) = detected.get_mut(code)
            {
                *count += 1;
            }
        }
        if detected == description.tuners {
            // satipc.cpp:2278-2279.
            ms_log::log!("No change for satip xml: {}", url);
            return;
        }
        // satipc.cpp:2265-2266.
        ms_log::log!(
            "updating tuners for {}, host: {}, satip port {}",
            url,
            description.host,
            description.port
        );
        self.remove_satip_server(&description.host, description.port);
        for server in description.servers(over_tcp) {
            if let Err(error) = self.add_satip_adapter(server) {
                eprintln!("minisatip: cannot update satip xml {url}: {error}");
            }
        }
    }

    fn attach_conn_stream(&mut self, conn_id: u64, id: i32) {
        self.conn_streams.insert(conn_id, id);
        if let Some(state) = self.conn_states.get(&conn_id) {
            state.store(1, Ordering::Relaxed);
        }
    }

    fn detach_conn(&mut self, conn_id: u64) -> Option<i32> {
        let removed = self.conn_streams.remove(&conn_id);
        if let Some(state) = self.conn_states.get(&conn_id) {
            state.store(0, Ordering::Relaxed);
        }
        removed
    }

    fn detach_stream_conns(&mut self, id: i32) {
        let conn_states = &self.conn_states;
        self.conn_streams.retain(|conn_id, sid| {
            if *sid == id {
                if let Some(state) = conn_states.get(conn_id) {
                    state.store(0, Ordering::Relaxed);
                }
                false
            } else {
                true
            }
        });
    }

    /// Closes streams whose idle timeout expired (`stream_timeout`).
    fn expire_streams(&mut self) {
        let expired = self.session.expired_streams();
        if expired.is_empty() {
            return;
        }
        for id in expired {
            self.stop_output(id);
            self.session.close_stream(id);
            self.detach_stream_conns(id);
        }
        self.update_thresholds();
    }

    fn handle_request(&mut self, message: ConnectionRequest) {
        let ConnectionRequest {
            conn_id,
            protocol,
            peer,
            local_ip,
            writer,
            request,
            reads,
            fd,
            len,
            raw,
        } = message;
        let before = self.conn_streams.get(&conn_id).copied();
        // read_http forwards `GET /?` to read_rtsp before logging
        // (minisatip.cpp:1520-1523), so those requests produce the RTSP line.
        let rtsp_read =
            protocol.is_rtsp() || (request.is_method("GET") && request.uri.contains("/?"));
        if rtsp_read {
            // minisatip.cpp:1229-1232: `LOG` is the general module; the
            // buffer is appended only when LOG_HTTP is enabled.
            ms_log::log!(
                "Read RTSP (sock {}, handle {}) [{}:{}] sid {}, len: {} {}{}",
                conn_id,
                fd,
                peer.ip(),
                peer.port(),
                before.unwrap_or(-1),
                len,
                if raw.is_empty() { "" } else { "\n" },
                String::from_utf8_lossy(&raw)
            );
        } else {
            // minisatip.cpp:1556-1559: C++ passes `s->sid` for "handle" too.
            ms_log::log!(
                "Read HTTP (handle {}) [{}:{}] sid {}, sock {} {}{}",
                before.unwrap_or(-1),
                peer.ip(),
                peer.port(),
                before.unwrap_or(-1),
                fd,
                if raw.is_empty() { "" } else { "\n" },
                String::from_utf8_lossy(&raw)
            );
            // read_http arms a 1 ms close timeout on every connection that is
            // not a `GET /?` stream (minisatip.cpp:1525).
            self.close_timeouts.insert(conn_id, 1);
        }
        if request.is_method("PLAY")
            && let Some(id) = before
        {
            self.refresh_sequence(id);
        }
        if !protocol.is_rtsp() {
            let running = sys::now_seconds() - self.start_unix;
            self.session
                .set_web_clock(sys::asctime_now(), sys::elapsed_string(running));
            let (ca, keys) = self.ca.web_state(self.session.scheduler());
            self.session.set_web_ca(ca, keys);
            self.session.set_web_decerr(self.ca.web_decerr());
            let outputs: Vec<(i32, i32)> = self
                .outputs
                .iter()
                .map(|(id, active)| (*id, active.adapter))
                .collect();
            for (id, adapter) in outputs {
                if let Some(handle) = self.handles.get(adapter as usize).and_then(Option::as_ref)
                    && let Some(stats) = handle.cached_stats(id)
                {
                    self.session
                        .set_stream_output_stats(id, stats.overflow, stats.buffered);
                }
            }
        }
        // describe_streams prints the socket's local address (stream.cpp:97-105).
        self.session.describe_options_mut().local_host = local_ip.clone();

        let (response, sid) = {
            let mut ctx = HandlerContext::new(&mut self.session, protocol);
            ctx.sid = before;
            ctx.peer_host = peer.ip().to_string();
            ctx.peer_port = peer.port();
            ctx.local_host = local_ip;
            ctx.timeout_ms = self.config.timeout_ms;
            ctx.start_rtp = self.config.start_rtp;
            ctx.rrtp = self.config.rrtp.clone();
            ctx.rtsp_port = self.config.rtsp_port;
            ctx.rtptime_seconds = self.started.elapsed().as_secs() as i64;
            let response = if protocol.is_rtsp() {
                handle_rtsp(&mut ctx, &request)
            } else {
                handle_http(&mut ctx, &request)
            };
            (response, ctx.sid)
        };

        // Interleaved replies take the socket's priority lane
        // (minisatip.cpp:2177) so they never split a `$` frame.
        let priority = before.and_then(|id| {
            self.outputs
                .get(&id)
                .filter(|active| {
                    active.conn_id == conn_id && active.stream_type == StreamType::RtspTcp
                })
                .map(|active| (id, active.adapter))
        });

        // A 200 to a repeated HTTP GET is hidden (minisatip.cpp:2096-2102).
        let hidden = protocol == Protocol::Http
            && reads > 1
            && response
                .as_ref()
                .is_some_and(|response| response.status == 200);
        if hidden {
            // minisatip.cpp:2097-2100 (`LOG`, i.e. the general module)
            ms_log::log!(
                "Reply hidden because another GET while streaming (handle {}) [{}:{}] iteration:{}, sock {}",
                fd,
                peer.ip(),
                peer.port(),
                reads,
                conn_id
            );
        }
        // Queued before prune_outputs stops a torn-down output, whose flush
        // still sends it (TEARDOWN, minisatip.cpp:1424-1429).
        let mut write_failed = false;
        if let Some(response) = response.filter(|_| !hidden) {
            let bytes = response.to_bytes();
            // minisatip.cpp:2165-2168: `resp` is the header block. For
            // process_file the body goes out separately with `lr` 0
            // (utils.cpp:398-403). The "(message truncated) " marker is
            // always empty: strlcatf is given sizeof(resp) - 1 and clamps
            // lresp to sizeof(resp) - 2 on overflow (utils.h:176-185), so
            // `lresp == sizeof(resp) - 1` never holds.
            let (content_len, logged) = if response.streamed {
                (
                    0,
                    &bytes[..bytes.len().saturating_sub(response.body.len() + 4)],
                )
            } else {
                (response.body.len(), &bytes[..])
            };
            // `LOG` is the general module; DEFAULT_LOG (LOG_HTTP) only gates
            // the appended response buffer (minisatip.cpp:2164-2168).
            let log_buf = ms_log::enabled(ms_log::LOG_HTTP);
            ms_log::log!(
                "Reply {}(handle {}) [{}:{}] content_len:{}, sock {} {}{}",
                "",
                fd,
                peer.ip(),
                peer.port(),
                content_len,
                conn_id,
                if log_buf { "\n" } else { "" },
                if log_buf {
                    String::from_utf8_lossy(logged)
                } else {
                    std::borrow::Cow::Borrowed("")
                }
            );
            let queued = priority.is_some_and(|(stream_id, adapter)| {
                self.handles
                    .get(adapter as usize)
                    .and_then(Option::as_ref)
                    .is_some_and(|handle| {
                        handle.send(Command::WritePriority {
                            stream_id,
                            data: bytes.clone(),
                        })
                    })
            });
            write_failed = !queued && !self.send_reply(conn_id, &writer, &bytes);
        }
        match sid {
            Some(id) => {
                self.attach_conn_stream(conn_id, id);
            }
            None => {
                self.detach_conn(conn_id);
            }
        }
        self.prune_outputs();
        if write_failed {
            return;
        }
        // read_http closes every connection that is not a `GET /?` stream
        // (minisatip.cpp:1520-1525).
        if protocol == Protocol::Http
            && !(request.method.eq_ignore_ascii_case("GET") && request.uri.contains("/?"))
        {
            match self.pending_replies.get_mut(&conn_id) {
                Some(pending) => pending.close_when_flushed = true,
                None => {
                    let _ = writer.shutdown(std::net::Shutdown::Both);
                }
            }
        }

        let Some(id) = sid else {
            return;
        };
        if self.session.stream(id).is_none() {
            self.stop_output(id);
            if self.conn_streams.get(&conn_id) == Some(&id) {
                self.detach_conn(conn_id);
            }
            return;
        }
        self.sync_output(id, conn_id, peer, writer);
        self.update_thresholds();
        // PID changes move PMT claims (pmt_pid_updated_pids); push them to the data planes.
        self.ca
            .after_scheduler(self.session.scheduler_mut(), &self.handles);
    }

    /// Writes a reply with `MSG_DONTWAIT`; unsent bytes wait for the main loop.
    fn send_reply(&mut self, conn_id: u64, writer: &TcpStream, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        if self.pending_replies.contains_key(&conn_id) {
            return self.queue_reply(conn_id, writer, bytes, 0);
        }
        let mut offset = 0;
        while offset < bytes.len() {
            match send_now(writer.as_raw_fd(), &bytes[offset..]) {
                Ok(0) => break,
                Ok(written) => offset += written,
                Err(error) if would_block(&error) => break,
                Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
                Err(_) => return false,
            }
        }
        if offset == bytes.len() {
            return true;
        }
        self.queue_reply(conn_id, writer, bytes, offset)
    }

    /// Appends the unsent part of a reply to the connection's FIFO.
    fn queue_reply(
        &mut self,
        conn_id: u64,
        writer: &TcpStream,
        bytes: &[u8],
        offset: usize,
    ) -> bool {
        let remaining = &bytes[offset..];
        let fifo_size = self.config.fifo_size;
        if let Some(pending) = self.pending_replies.get_mut(&conn_id) {
            let used = pending.data.len().saturating_sub(pending.offset);
            if used.saturating_add(remaining.len()) > fifo_size {
                self.log_overflow(conn_id, remaining.len(), bytes.len(), offset);
            } else {
                pending.data.extend_from_slice(remaining);
            }
            return true;
        }
        if remaining.len() > fifo_size {
            self.log_overflow(conn_id, remaining.len(), bytes.len(), offset);
            return true;
        }
        let Ok(writer) = writer.try_clone() else {
            return false;
        };
        self.pending_replies.insert(
            conn_id,
            PendingReply {
                writer,
                data: remaining.to_vec(),
                offset: 0,
                close_when_flushed: false,
                last_progress: Instant::now(),
            },
        );
        true
    }

    /// socketworks.cpp:1489-1496 logs the first overflow of a socket.
    fn log_overflow(&mut self, conn_id: u64, overflow: usize, len: usize, offset: usize) {
        if self.overflow_logged.insert(conn_id) {
            ms_log::log!(
                "Insufficient bandwidth: sock {}: overflow {} bytes, len {}, offset {}",
                conn_id,
                overflow,
                len,
                offset
            );
        }
    }

    /// Sends each pending reply until the socket would block; closes once drained.
    fn flush_pending(&mut self) {
        if self.pending_replies.is_empty() {
            return;
        }
        let now = Instant::now();
        enum Action {
            Remove,
            Close,
        }
        let mut actions = Vec::new();
        for (&conn_id, pending) in &mut self.pending_replies {
            let mut hard_error = false;
            while pending.offset < pending.data.len() {
                match send_now(pending.writer.as_raw_fd(), &pending.data[pending.offset..]) {
                    Ok(0) => break,
                    Ok(written) => {
                        pending.offset += written;
                        pending.last_progress = now;
                    }
                    Err(error) if would_block(&error) => break,
                    Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
                    Err(_) => {
                        hard_error = true;
                        break;
                    }
                }
            }
            if hard_error {
                actions.push((conn_id, Action::Close));
            } else if pending.offset >= pending.data.len() {
                pending.data.clear();
                pending.offset = 0;
                actions.push((
                    conn_id,
                    if pending.close_when_flushed {
                        Action::Close
                    } else {
                        Action::Remove
                    },
                ));
            } else if now.duration_since(pending.last_progress) >= PENDING_STALL {
                actions.push((conn_id, Action::Close));
            }
        }
        for (conn_id, action) in actions {
            let Some(pending) = self.pending_replies.remove(&conn_id) else {
                continue;
            };
            if matches!(action, Action::Close) {
                let _ = pending.writer.shutdown(std::net::Shutdown::Both);
                self.overflow_logged.remove(&conn_id);
            }
        }
    }

    /// Drains a queued reply before a TCP output takes the socket over.
    fn flush_reply_sync(&mut self, conn_id: u64) -> bool {
        let Some(mut pending) = self.pending_replies.remove(&conn_id) else {
            return true;
        };
        let deadline = Instant::now() + OUTPUT_FLUSH_TIMEOUT;
        loop {
            while pending.offset < pending.data.len() {
                match send_now(pending.writer.as_raw_fd(), &pending.data[pending.offset..]) {
                    Ok(0) => break,
                    Ok(written) => {
                        pending.offset += written;
                        pending.last_progress = Instant::now();
                    }
                    Err(error) if would_block(&error) => break,
                    Err(error) if error.raw_os_error() == Some(libc::EINTR) => continue,
                    Err(_) => {
                        let _ = pending.writer.shutdown(std::net::Shutdown::Both);
                        self.overflow_logged.remove(&conn_id);
                        return false;
                    }
                }
            }
            if pending.offset >= pending.data.len() {
                if pending.close_when_flushed {
                    let _ = pending.writer.shutdown(std::net::Shutdown::Both);
                    self.overflow_logged.remove(&conn_id);
                    return false;
                }
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let millis = (deadline - now).as_millis().clamp(1, i32::MAX as u128) as i32;
            match poll_writable(pending.writer.as_raw_fd(), millis) {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) if error.raw_os_error() == Some(libc::EINTR) => {}
                Err(_) => {
                    let _ = pending.writer.shutdown(std::net::Shutdown::Both);
                    self.overflow_logged.remove(&conn_id);
                    return false;
                }
            }
        }
        ms_log::log!("sock {}: reply not flushed in 1100 ms, closing", conn_id);
        let _ = pending.writer.shutdown(std::net::Shutdown::Both);
        self.overflow_logged.remove(&conn_id);
        false
    }

    /// Copies the live RTP sequence into the session for `RTP-Info`
    /// (minisatip.cpp:1416-1418).
    fn refresh_sequence(&mut self, id: i32) {
        let Some(active) = self.outputs.get(&id) else {
            return;
        };
        let Some(handle) = self
            .handles
            .get(active.adapter as usize)
            .and_then(Option::as_ref)
        else {
            return;
        };
        if let Some(stats) = handle.query(id) {
            self.session.set_rtp_seq(id, stats.seq);
        }
    }

    /// Reconciles a live output with a re-SETUP/PLAY (`stream.cpp:513-556`):
    /// a new client port or transport replaces the RTP socket, an unchanged
    /// one keeps streaming.
    fn sync_output(&mut self, id: i32, conn_id: u64, peer: SocketAddr, writer: TcpStream) {
        let Some(stream) = self.session.stream(id) else {
            return;
        };
        let (stream_type, adapter, do_play, ssrc, srt_sock) = (
            stream.stream_type,
            stream.adapter,
            stream.do_play,
            stream.session_id as u32,
            stream.srt_sock,
        );
        let dest = udp_destination(stream);
        let Some(active) = self.outputs.get(&id).map(|active| {
            (
                active.adapter,
                active.stream_type,
                active.dest,
                active.ssrc,
                active.srt_sock,
            )
        }) else {
            if do_play {
                self.start_output(id, conn_id, peer, writer);
            }
            return;
        };
        let (active_adapter, active_type, active_dest, active_ssrc, active_srt_sock) = active;
        if active_adapter != adapter
            || active_type != stream_type
            || (stream_type == StreamType::RtspSrt && active_srt_sock != srt_sock)
        {
            self.refresh_sequence(id);
            self.stop_output(id);
            if adapter >= 0 {
                self.start_output(id, conn_id, peer, writer);
            }
            return;
        }
        let moved = dest.is_some() && active_dest != dest;
        let sockets = if moved {
            self.session.udp_sockets(id)
        } else {
            None
        };
        if moved && sockets.is_none() {
            // decode_transport closed the old socket before its bind failed
            // (stream.cpp:525-560), so nothing streams until a new SETUP.
            self.stop_output(id);
            return;
        }
        if let Some(handle) = self.handles.get(adapter as usize).and_then(Option::as_ref) {
            if let Some((rtp, rtcp)) = sockets
                && handle.send(Command::ReplaceUdpSockets {
                    stream_id: id,
                    rtp,
                    rtcp,
                    send_buffer: self.config.output_buffer,
                })
                && let Some(active) = self.outputs.get_mut(&id)
            {
                active.dest = dest;
            }
            // A re-SETUP Session header changes the SSRC of the live output
            // (stream.cpp:1409-1416).
            if active_ssrc != ssrc
                && handle.send(Command::SetSsrc {
                    stream_id: id,
                    ssrc,
                })
                && let Some(active) = self.outputs.get_mut(&id)
            {
                active.ssrc = ssrc;
            }
        }
        self.sync_pids(id);
    }

    fn start_output(&mut self, id: i32, conn_id: u64, peer: SocketAddr, writer: TcpStream) {
        let Some(stream) = self.session.stream(id) else {
            return;
        };
        let (stream_type, adapter, ssrc, seq, remote_host, remote_port, srt_sock) = (
            stream.stream_type,
            stream.adapter,
            stream.session_id as u32,
            stream.rtp_seq,
            stream.remote_host.clone(),
            stream.remote_port,
            stream.srt_sock,
        );
        if adapter < 0 {
            return;
        }
        if matches!(stream_type, StreamType::RtspTcp | StreamType::Http)
            && !self.flush_reply_sync(conn_id)
        {
            self.stop_output(id);
            return;
        }
        let Some(handle) = self.handles.get(adapter as usize).and_then(Option::as_ref) else {
            return;
        };
        #[cfg(not(feature = "srt"))]
        let _ = srt_sock;
        let config = OutputConfig {
            ssrc,
            seq,
            fifo_size: self.config.fifo_size,
        };
        let now_ms = self.started.elapsed().as_millis() as i64;
        let dest = match stream_type {
            StreamType::RtspUdp => match remote_host.parse::<IpAddr>() {
                Ok(destination) => Some(SocketAddr::new(destination, remote_port)),
                Err(_) => {
                    crate::sys::log_error(format_args!(
                        "minisatip: invalid RTP destination {remote_host}"
                    ));
                    return;
                }
            },
            _ => None,
        };
        let output = match stream_type {
            StreamType::RtspUdp => {
                // decode_transport opened them at SETUP (stream.cpp:556-584); a
                // failed bind leaves `rsock < 0` and the stream never sends.
                let Some((rtp, rtcp)) = self.session.udp_sockets(id) else {
                    return;
                };
                StreamOutput::udp_from_bound(rtp, rtcp, config, now_ms, self.config.output_buffer)
            }
            StreamType::RtspTcp => {
                #[cfg(target_os = "linux")]
                if self.config.output_buffer > 0 {
                    ms_net::sys::set_socket_send_buffer(
                        writer.as_raw_fd(),
                        self.config.output_buffer,
                    );
                }
                Ok(StreamOutput::rtsp_tcp(
                    Box::new(NonblockingTcpWriter(writer)),
                    Some(peer),
                    config,
                    now_ms,
                ))
            }
            StreamType::Http => Ok(StreamOutput::http(
                Box::new(NonblockingTcpWriter(writer)),
                Some(peer),
                config,
                now_ms,
            )),
            #[cfg(feature = "srt")]
            StreamType::RtspSrt => {
                if srt_sock == ms_net::srt::SRT_INVALID_SOCK {
                    return;
                }
                let Some(listener) = self.session.srt_listener() else {
                    return;
                };
                // flush_stream sends through the same library handle as the listener.
                let ops: Arc<dyn ms_net::srt::SrtOps> = listener.ops().clone();
                let remote = remote_host
                    .parse::<IpAddr>()
                    .ok()
                    .map(|ip| SocketAddr::new(ip, remote_port));
                Ok(StreamOutput::srt(srt_sock, ops, remote, config, now_ms))
            }
            #[cfg(not(feature = "srt"))]
            StreamType::RtspSrt => return,
            StreamType::None => return,
        };
        match output {
            Ok(output) => {
                let pids = self.stream_pids(id, adapter);
                let setup_age_ms = self.session.setup_age_ms(id).unwrap_or(0);
                if let Some(epoch) = handle.start_output_with_age(id, output, pids, setup_age_ms) {
                    self.outputs.insert(
                        id,
                        ActiveOutput {
                            conn_id,
                            adapter,
                            epoch,
                            stream_type,
                            dest,
                            ssrc,
                            srt_sock,
                        },
                    );
                }
            }
            Err(error) => {
                crate::sys::log_error(format_args!("minisatip: cannot start stream {id}: {error}"))
            }
        }
        self.update_thresholds();
    }

    fn sync_pids(&self, id: i32) {
        let Some(active) = self.outputs.get(&id) else {
            return;
        };
        if let Some(handle) = self
            .handles
            .get(active.adapter as usize)
            .and_then(Option::as_ref)
        {
            handle.set_pids(id, self.stream_pids(id, active.adapter));
        }
    }

    fn stream_pids(&self, id: i32, adapter: i32) -> PidSet {
        let mut set = PidSet::new();
        for pid in self.session.scheduler().stream_pids(adapter, id) {
            if let Ok(pid) = u16::try_from(pid) {
                set.insert(pid);
            }
        }
        set
    }

    /// Stops outputs whose stream was closed behind the runtime's back
    /// (`close_stream`, stream.cpp:351-379).
    fn prune_outputs(&mut self) {
        let dead: Vec<i32> = self
            .outputs
            .keys()
            .copied()
            .filter(|id| self.session.stream(*id).is_none())
            .collect();
        for id in dead {
            self.stop_output(id);
            self.detach_stream_conns(id);
        }
    }

    fn stop_output(&mut self, id: i32) {
        if let Some(active) = self.outputs.remove(&id)
            && let Some(handle) = self
                .handles
                .get(active.adapter as usize)
                .and_then(Option::as_ref)
        {
            handle.stop_output(id);
        }
        self.session.clear_stream_output_stats(id);
    }

    fn close_connection(&mut self, conn_id: u64, fd: i32) {
        let sid = self.conn_streams.get(&conn_id).copied();
        // C++ `sid->timeout` is in seconds, with 1 as the forced-close marker;
        // Rust stores milliseconds (session.rs:137-138).
        let (timeout, kind) = sid
            .and_then(|id| self.session.stream(id))
            .map(|stream| {
                let timeout = if stream.timeout_ms <= 1 {
                    stream.timeout_ms as i32
                } else {
                    (stream.timeout_ms / 1000) as i32
                };
                (timeout, stream.stream_type as i32)
            })
            .unwrap_or((-1, -1));
        // Removed before the log so its mask never decides bookkeeping.
        let socket_timeout = self.close_timeouts.remove(&conn_id).unwrap_or(0);
        // minisatip.cpp:1680-1684
        ms_log::log!(
            "Requested sid close {} timeout {} type {}, sock {}, handle {}, timeout {}",
            sid.unwrap_or(-1),
            timeout,
            kind,
            conn_id,
            fd,
            socket_timeout
        );
        let streams: Vec<i32> = self
            .outputs
            .iter()
            .filter(|(_, active)| active.conn_id == conn_id)
            .map(|(id, _)| *id)
            .collect();
        for id in streams {
            self.close_control_stream(id);
        }
        if let Some(id) = self.detach_conn(conn_id) {
            self.close_control_stream(id);
        }
        self.update_thresholds();
    }

    /// Applies `close_http` (minisatip.cpp:1678): RTSP/UDP and undecoded
    /// streams with a timeout survive their control connection.
    fn close_control_stream(&mut self, id: i32) {
        if !self.session.closes_on_control_close(id) {
            return;
        }
        self.stop_output(id);
        self.session.close_stream(id);
    }

    fn drain_events(&mut self) {
        let mut tables = Vec::new();
        let mut closed_ids = Vec::new();
        for (aid, handle) in self.handles.iter().enumerate() {
            let Some(handle) = handle else {
                continue;
            };
            while let Ok(event) = handle.try_recv_event() {
                match event {
                    // Only the tracked generation may close the stream; a
                    // stale event belongs to a restarted output.
                    ms_net::dataplane::Event::OutputClosed(id, epoch) => {
                        if self.outputs.get(&id).map(|active| active.epoch) == Some(epoch) {
                            self.outputs.remove(&id);
                            self.session.clear_stream_output_stats(id);
                            self.session.close_stream(id);
                            closed_ids.push(id);
                        }
                    }
                    // StopOutput is always requested here, and the caller
                    // decides whether the stream lives on (stream.cpp:513-556).
                    ms_net::dataplane::Event::OutputStopped(..) => {}
                    ms_net::dataplane::Event::TunerError(error) => {
                        crate::sys::log_error(format_args!("minisatip: adapter {aid}: {error}"));
                    }
                    ms_net::dataplane::Event::RtcpReceived(id) => {
                        // rtcp_confirm refreshes the idle timer (stream.cpp:1448).
                        self.session.touch_stream(id);
                    }
                    ms_net::dataplane::Event::ContinuityErrors(errors) => {
                        self.session.set_adapter_ccerr(aid, errors);
                    }
                    ms_net::dataplane::Event::Signal(signal) => {
                        self.session.set_adapter_signal(aid, signal);
                    }
                    ms_net::dataplane::Event::TablePackets {
                        generation,
                        packets,
                    } => tables.push((aid, generation, packets)),
                }
            }
        }
        for id in closed_ids {
            self.detach_stream_conns(id);
        }
        for (aid, generation, packets) in tables {
            self.ca.on_table_packets(
                self.session.scheduler_mut(),
                &self.handles,
                aid,
                generation,
                &packets,
            );
        }
    }

    fn update_thresholds(&mut self) {
        update_adapter_thresholds(
            &mut self.thresholds,
            &self.handles,
            &self.session,
            &self.outputs,
            self.config.udp_threshold,
            self.config.tcp_threshold,
        );
    }

    fn shutdown(&mut self) {
        let ids: Vec<i32> = self.outputs.keys().copied().collect();
        for id in ids {
            self.stop_output(id);
            self.session.close_stream(id);
        }
        for id in 0..ms_net::handler::MAX_STREAMS {
            self.session.close_stream(id);
        }
        for handle in self.handles.drain(..).flatten() {
            handle.stop();
        }
        for aid in 0..ms_sched::MAX_ADAPTERS {
            self.session.scheduler_mut().close_ca_for_adapter(aid);
        }
        self.ca.shutdown();
        #[cfg(feature = "srt")]
        {
            let had_listener = self.session.srt_listener().is_some();
            if let Some(mut listener) = self.session.take_srt_listener() {
                listener.close();
            }
            if had_listener {
                ms_net::srt::LibSrtOps::cleanup();
            }
        }
    }
}

/// Resolves `--bind`/`--bind-http` like `getaddrinfo` (socketworks.cpp:55-98).
fn resolve_bind_address(host: Option<&str>, port: u16) -> Result<Option<IpAddr>, String> {
    let Some(host) = host.filter(|host| !host.is_empty()) else {
        return Ok(None);
    };
    if let Ok(address) = host.parse() {
        return Ok(Some(address));
    }
    (host, port)
        .to_socket_addrs()
        .map_err(|error| {
            // socketworks.cpp:75-78
            ms_log::log!(
                "getaddrinfo failed: host {}, port {}, {}",
                host,
                port,
                ms_log::strerror(&error)
            );
            format!("cannot resolve {host}: {error}")
        })?
        .next()
        .map(|address| Some(address.ip()))
        .ok_or_else(|| format!("cannot resolve {host}"))
}

/// Runs the server until SIGINT/SIGTERM.
pub fn run(opts: &Options) -> Result<(), String> {
    sys::install_shutdown_handlers();

    // Ports come from atoi and reach htons()/getaddrinfo as 16-bit values, so
    // out-of-range numbers wrap instead of being rejected
    // (minisatip.cpp:965, socketworks.cpp:55-103). Advertising uses the
    // configured values verbatim, including 0 (minisatip.cpp:1130-1136).
    let rtsp_port = port16(opts.rtsp_port);
    let http_port = port16(opts.http_port as i32);
    let start_rtp = port16(opts.start_rtp as i32);
    // resolve_bind_opts: --bind-dev sets both addresses, and hostnames are
    // resolved through getaddrinfo (socketworks.cpp:138-168).
    let mut binds = BindOptions::new(
        opts.bind.as_deref(),
        opts.bind_http.as_deref(),
        opts.bind_dev.as_deref(),
    );
    // minisatip.cpp:1122-1123: a failing resolve_bind_opts is a FAIL; the
    // specific reason is logged by resolve_bind_opts itself.
    resolve_bind_opts(&mut binds, &ms_net::sys::SystemDevices)
        .map_err(|_| "Invalid bind configuration".to_owned())?;
    // fill_sockaddr binds the IPv6 wildcard unless `-4`/--ipv4-only is in
    // effect (socketworks.cpp:96-102).
    let wildcard = if opts.use_ipv4_only != 0 {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
    };
    let bind_ip = resolve_bind_address(binds.bind.as_deref(), rtsp_port)?.unwrap_or(wildcard);
    let http_bind_ip =
        resolve_bind_address(binds.bind_http.as_deref(), http_port)?.unwrap_or(bind_ip);
    // set_options: `lip` is the resolved `--bind` or getlocalip()
    // (minisatip.cpp:1125-1128).
    let advertised_host = if binds.bind.is_some() {
        bind_ip.to_string()
    } else {
        local_ip(&opts.disc_host, opts.use_ipv4_only != 0)
    };
    // minisatip.cpp:1130-1147: `-w` overrides http_host; rtsp_host always has
    // the port, printed from the configured (pre-htons) value.
    let http_host = opts
        .http_host
        .clone()
        .unwrap_or_else(|| format!("{advertised_host}:{}", opts.http_port));
    ms_log::log!(
        "Listening configuration RTSP:{} (bind address: {}, bind device: {}), HTTP:{} (bind address: {}, bind device: {})",
        format!("{advertised_host}:{}", opts.rtsp_port),
        binds.bind.as_deref().unwrap_or("(null)"),
        binds.bind_dev.as_deref().unwrap_or("(null)"),
        http_host,
        binds.bind_http.as_deref().unwrap_or("(null)"),
        binds.bind_dev.as_deref().unwrap_or("(null)")
    );

    // tcp_listen applies SO_BINDTODEVICE before bind and fails hard when the
    // device cannot be selected (socketworks.cpp:469-505).
    let bind_dev = opts.bind_dev.clone();
    let rtsp_listener =
        ms_net::sys::tcp_listen(SocketAddr::new(bind_ip, rtsp_port), bind_dev.as_deref())
            .map_err(|error| format!("cannot bind RTSP port {rtsp_port}: {error}"))?;
    let http_listener = ms_net::sys::tcp_listen(
        SocketAddr::new(http_bind_ip, http_port),
        bind_dev.as_deref(),
    )
    .map_err(|error| format!("cannot bind HTTP port {http_port}: {error}"))?;

    let (mut uuid, mut bootid, mut device_id) =
        (opts.uuid.clone(), opts.bootid.max(0), opts.device_id.max(0));
    let cache_dir = PathBuf::from(&opts.cache_dir);
    // minisatip.cpp:1934-1937 creates the cache dir and exits on failure.
    std::fs::create_dir_all(&cache_dir)
        .map_err(|error| format!("cannot create {}: {error}", cache_dir.display()))?;
    if let Ok((stored_bootid, stored_device_id)) = read_boot_id(&cache_dir, device_id, &mut uuid) {
        bootid = stored_bootid;
        device_id = stored_device_id;
    }
    if uuid.is_empty() {
        uuid = uuid4();
    }
    if bootid < 1 {
        bootid = 1;
    }
    if device_id < 1 {
        device_id = 1;
    }

    let config = ServerConfig {
        bind_ip,
        advertised_host: advertised_host.clone(),
        http_host: http_host.clone(),
        rtsp_host: format!("{advertised_host}:{}", opts.rtsp_port),
        start_rtp,
        rtsp_port,
        timeout_ms: u32::try_from(opts.timeout_sec).unwrap_or(30_000),
        udp_threshold: opts.udp_threshold,
        tcp_threshold: opts.tcp_threshold,
        fifo_size: fifo_size(opts.max_sbuf),
        rrtp: opts.rrtp.clone(),
        bind_dev: opts.bind_dev.clone(),
        output_buffer: opts.output_buffer,
    };
    let (requests, receiver) = mpsc::channel();
    let wake_pending = Arc::new(AtomicBool::new(false));
    let event_wake: EventWake = {
        let tx = requests.clone();
        let pending = Arc::clone(&wake_pending);
        Arc::new(move || {
            if !pending.swap(true, Ordering::SeqCst) {
                let _ = tx.send(Inbound::Wake);
            }
        })
    };
    // C++ keeps these in `opts`: the SSDP thread and HTTP endpoints see the
    // same values, including a DEVICEID changed by conflict handling.
    let identity = SharedIdentity::new(uuid.clone(), device_id, bootid);
    let mut runtime = Runtime::new(
        opts,
        config,
        uuid.clone(),
        bootid,
        device_id,
        identity.clone(),
        Some(event_wake),
    )?;

    let shutdown = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    let shutdown_wake: ShutdownWake = ms_net::sys::WakeFd::new().ok().map(Arc::new);
    #[cfg(not(target_os = "linux"))]
    let shutdown_wake: ShutdownWake = None;
    // A mutex rather than `AtomicU64`, which 32-bit MIPS does not provide.
    let next_id = Arc::new(Mutex::new(1_u64));
    let active_conns = Arc::new(AtomicUsize::new(0));
    let listeners = vec![
        spawn_listener(
            rtsp_listener,
            Protocol::Rtsp,
            "rtsp",
            requests.clone(),
            Arc::clone(&shutdown),
            shutdown_wake.clone(),
            Arc::clone(&next_id),
            Arc::clone(&active_conns),
        )?,
        spawn_listener(
            http_listener,
            Protocol::Http,
            "http",
            requests.clone(),
            Arc::clone(&shutdown),
            shutdown_wake.clone(),
            Arc::clone(&next_id),
            Arc::clone(&active_conns),
        )?,
    ];

    let ssdp = if opts.disable_ssdp {
        None
    } else {
        let ssdp_config = SsdpConfig {
            uuid: uuid.clone(),
            device_id,
            bootid,
            name_app: opts.name_app.clone(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            http_host,
            xml_path: opts.xml_path.clone(),
            disc_host: opts.disc_host.clone(),
            local_ip: advertised_host.clone(),
            cache_dir: Some(cache_dir.clone()),
            disabled: false,
        };
        // Both SSDP sockets must bind or C++ exits (minisatip.cpp:1943-1947).
        let bind_dev_ip = if opts.bind_dev.is_some() {
            // ssdp.cpp binds its own sockets on UDP port 1900.
            match resolve_bind_address(binds.bind.as_deref(), 1900)? {
                Some(IpAddr::V4(address)) => Some(address),
                Some(IpAddr::V6(_)) => {
                    return Err("SSDP: --bind-dev requires an IPv4 address".to_owned());
                }
                None => None,
            }
        } else {
            None
        };
        let io = UdpSsdpIo::open(
            opts.bind.as_deref(),
            &opts.disc_host,
            opts.use_ipv4_only != 0,
            bind_dev.as_deref(),
            bind_dev_ip,
        )
        .map_err(|error| format!("SSDP: {error}"))?;
        Some(spawn_ssdp(
            ssdp_config,
            identity,
            io,
            Arc::clone(&shutdown),
        )?)
    };

    // minisatip.cpp:2018 writes the pid after initialisation; failures are
    // ignored (write_pid_file only checks fopen).
    sys::write_pid_file();
    runtime.run(&receiver, &wake_pending, &shutdown);
    sys::remove_pid_file();

    shutdown.store(true, Ordering::SeqCst);
    #[cfg(target_os = "linux")]
    if let Some(wake) = &shutdown_wake {
        wake.notify();
    }
    drop(requests);
    for listener in listeners {
        listener.join_bounded(THREAD_JOIN_TIMEOUT);
    }
    if let Some(ssdp) = ssdp {
        ssdp.join_bounded(THREAD_JOIN_TIMEOUT);
    }
    runtime.shutdown();
    Ok(())
}

/// getlocalip (socketworks.cpp:223-248): the source address of a UDP socket
/// connected to `disc_host:1900`, or empty when there is no route.
fn local_ip(disc_host: &str, ipv4_only: bool) -> String {
    let Some(target) = (disc_host, 1900)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.find(|addr| !ipv4_only || addr.is_ipv4()))
    else {
        return String::new();
    };
    let any: SocketAddr = if target.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = match UdpSocket::bind(any) {
        Ok(socket) => socket,
        Err(error) => {
            // socketworks.cpp:233-236
            ms_log::log!(
                "getlocalip: Cannot create socket: {}",
                ms_log::strerror(&error)
            );
            return String::new();
        }
    };
    match socket.connect(target) {
        Ok(()) => socket
            .local_addr()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_default(),
        Err(error) => {
            // socketworks.cpp:239-242 (the doubled quote is in C++).
            ms_log::log!(
                "getlocalip: Error '{}'' during connect",
                ms_log::strerror(&error)
            );
            String::new()
        }
    }
}

/// decode_transport binds `bind_dev_ip()` or the wildcard of the destination
/// family, not `--bind` (stream.cpp:556-561, socketworks.cpp:333-341).
fn udp_target(dev_ip: Option<IpAddr>, server_port: u16, dest: SocketAddr) -> UdpTarget {
    let local_ip = if let Some(ip) = dev_ip {
        ip
    } else if dest.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
    };
    UdpTarget {
        local: SocketAddr::new(local_ip, server_port),
        dest,
        ttl: None,
    }
}

/// The SETUP-time `udp_bind_connect` of decode_transport (stream.cpp:556-584).
fn udp_binder(config: &ServerConfig) -> UdpBinder {
    let bind_dev = config.bind_dev.clone();
    let dev_ip = bind_dev.as_ref().map(|_| config.bind_ip);
    Box::new(move |server_port, host, port| {
        let ip = host.parse::<IpAddr>().map_err(|_| {
            crate::sys::log_error(format_args!("minisatip: invalid RTP destination {host}"));
            io::Error::from(io::ErrorKind::InvalidInput)
        })?;
        let target = udp_target(dev_ip, server_port, SocketAddr::new(ip, port));
        ms_net::output::bind_udp_pair(&target, bind_dev.as_deref())
    })
}

fn udp_destination(stream: &ms_net::session::Stream) -> Option<SocketAddr> {
    if stream.stream_type != StreamType::RtspUdp {
        return None;
    }
    let ip = stream.remote_host.parse::<IpAddr>().ok()?;
    Some(SocketAddr::new(ip, stream.remote_port))
}

fn would_block(error: &io::Error) -> bool {
    let code = error.raw_os_error();
    code == Some(libc::EAGAIN) || code == Some(libc::EWOULDBLOCK)
}

#[allow(unsafe_code)]
fn send_now(fd: RawFd, data: &[u8]) -> io::Result<usize> {
    loop {
        // SAFETY: `fd` is an open socket and `data` is valid for its length.
        let result = unsafe {
            libc::send(
                fd,
                data.as_ptr().cast(),
                data.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(error);
        }
        return Ok(result as usize);
    }
}

#[allow(unsafe_code)]
fn send_vectored_now(fd: RawFd, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
    let mut iov: [libc::iovec; 1024] = [libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    }; 1024];
    let mut count = 0usize;
    for slice in bufs {
        if slice.is_empty() {
            continue;
        }
        iov[count] = libc::iovec {
            iov_base: slice.as_ptr().cast_mut().cast(),
            iov_len: slice.len(),
        };
        count += 1;
        if count == iov.len() {
            break;
        }
    }
    if count == 0 {
        return Ok(0);
    }
    // SAFETY: zeroed `msghdr` clears musl padding; `iov[..count]` outlives `sendmsg`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = count as _;
    loop {
        // SAFETY: `fd` is an open socket and `msg` points to valid `iovec` entries.
        let result = unsafe { libc::sendmsg(fd, &msg, libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(error);
        }
        return Ok(result as usize);
    }
}

/// Non-blocking TCP writer so stalled RTSP-TCP/HTTP clients yield `WouldBlock` to `WriteQueue`.
struct NonblockingTcpWriter(TcpStream);

impl Write for NonblockingTcpWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        send_now(self.0.as_raw_fd(), buf)
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        send_vectored_now(self.0.as_raw_fd(), bufs)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ExitSignal(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ExitSignal {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut exited = lock.lock().unwrap_or_else(PoisonError::into_inner);
        *exited = true;
        cvar.notify_all();
    }
}

struct BoundedThread {
    name: String,
    handle: Option<JoinHandle<()>>,
    exited: Arc<(Mutex<bool>, Condvar)>,
}

impl BoundedThread {
    fn spawn<F>(name: impl Into<String>, f: F) -> io::Result<Self>
    where
        F: FnOnce() + Send + 'static,
    {
        let name = name.into();
        let exited = Arc::new((Mutex::new(false), Condvar::new()));
        let signal = Arc::clone(&exited);
        let handle = thread::Builder::new().name(name.clone()).spawn(move || {
            let _guard = ExitSignal(signal);
            f();
        })?;
        Ok(Self {
            name,
            handle: Some(handle),
            exited,
        })
    }

    fn join_bounded(mut self, timeout: Duration) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let (lock, cvar) = &*self.exited;
        let mut exited = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let deadline = Instant::now() + timeout;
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
            let _ = handle.join();
        } else {
            ms_log::log!(
                "{} thread did not exit within {} ms, detaching",
                self.name,
                timeout.as_millis()
            );
        }
    }
}

#[allow(unsafe_code)]
fn poll_writable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    loop {
        // SAFETY: `descriptor` is a valid pollfd and the count is one.
        let result = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(error);
        }
        return Ok(result > 0);
    }
}

fn fifo_size(max_sbuf: i32) -> usize {
    usize::try_from(max_sbuf)
        .ok()
        .filter(|megabytes| *megabytes > 0)
        .map(|megabytes| megabytes.saturating_mul(1024 * 1024))
        .unwrap_or(DEFAULT_FIFO_SIZE)
}

/// Truncates an `atoi` port to 16 bits, as `htons` does
/// (socketworks.cpp:55-103). The configured value is still what gets
/// advertised (minisatip.cpp:1130-1136).
fn port16(value: i32) -> u16 {
    value as u16
}

/// `MINISATIP_REPLAY_BITRATE=<bit/s>` paces the replay (DEV-120); unset or 0 is unpaced.
fn replay_pacing() -> Pacing {
    std::env::var("MINISATIP_REPLAY_BITRATE")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|bits| *bits > 0)
        .map_or(Pacing::None, Pacing::FixedBitrate)
}

/// `MINISATIP_REPLAY_ADAPTERS=<n>` sets the replay tuner count (matches C++ replay.cpp).
fn replay_adapter_count() -> Option<usize> {
    std::env::var("MINISATIP_REPLAY_ADAPTERS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
}

/// Replay tuner slots and the first slot left for replay DDCI adapters.
fn replay_tuner_slots(
    opts: &Options,
    scheduler: &Scheduler,
    count_env: Option<usize>,
) -> (Vec<usize>, usize) {
    if let Some(count) = count_env {
        let count = count.clamp(1, MAX_ADAPTERS);
        let ids = (0..count)
            .filter(|&aid| !scheduler.is_disabled(aid))
            .collect();
        return (ids, count);
    }
    let ids = adapter_ids(opts);
    let next = ids.iter().copied().max().map_or(0, |max| max + 1);
    (ids, next)
}

#[cfg(unix)]
struct ReplayDdciSpec<'a> {
    first_slot: usize,
    paths: &'a [String],
    hub: &'a crate::ddci::DdciHub,
    has_ca: bool,
}

/// Opens replay DDCI sockets as CI adapters after the replay tuners (DEV-283).
#[cfg(unix)]
fn spawn_replay_ddci(
    opts: &Options,
    spec: ReplayDdciSpec<'_>,
    scheduler: &mut Scheduler,
    handles: &mut [Option<AdapterHandle>],
    bandwidth: Option<Arc<Bandwidth>>,
    ca: &mut CaRuntime,
    event_wake: Option<EventWake>,
) -> Result<(), String> {
    let buffer = usize::try_from(opts.adapter_buffer)
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(ms_net::dataplane::ADAPTER_BUFFER);
    for (offset, path) in spec.paths.iter().enumerate() {
        let aid = spec.first_slot + offset;
        if aid >= MAX_ADAPTERS {
            break;
        }
        if scheduler.is_disabled(aid) {
            continue;
        }
        let (reader, writer) = crate::replay_ca::open_ddci(aid, path)
            .map_err(|error| format!("cannot open replay DDCI {path}: {error}"))?;
        let (writer, reader) = ca.ci_io(aid, Box::new(writer), Box::new(reader));
        spec.hub.open_device(
            aid,
            writer,
            u8::try_from(aid).is_ok_and(|id| opts.disable_cat.contains(&id)),
        );
        let handle = spawn_adapter_with(
            aid,
            reader,
            buffer,
            ms_net::dataplane::clamp_threshold(opts.udp_threshold),
            opts.emulate_pids_all,
            bandwidth.clone(),
            ca.ci_stages(aid),
            event_wake.clone(),
        )?;
        handle.send(Command::KeepReading(true));
        let bridge = DataPlaneTuner::from_handle(&handle);
        let mut config = AdapterConfig {
            enabled: true,
            adapter_type: ms_sched::AdapterType::Ci,
            ..AdapterConfig::default()
        };
        set_phy_numbers(&mut config, aid as u32, 0);
        scheduler.add_adapter(aid, config, Box::new(bridge));
        handles[aid] = Some(handle);
        scheduler.post_tune_adapter(aid);
        ca.adapter_added(scheduler, aid);
        if spec.has_ca {
            ca.dvbca_init_dev(ms_ca_drivers::en50221::AdapterInfo::ci(
                aid as i32, aid as u32, 0,
            ));
        }
    }
    Ok(())
}

fn adapter_ids(opts: &Options) -> Vec<usize> {
    // `enable_adapters` disables every slot before applying the selection, so
    // `-e ""` leaves no adapters at all (adapter.cpp:1626-1646).
    let Some(selected) = opts.enabled_adapters.as_deref() else {
        return vec![0];
    };
    selected
        .iter()
        .map(|id| usize::from(*id))
        .filter(|id| *id < MAX_ADAPTERS)
        .collect()
}

/// `enable_adapters` (adapter.cpp:1626-1646): with `-e`, every slot not listed
/// is disabled, including slots without hardware, so `ad_disabled` and the
/// allocator both see it. Without `-e` no slot is disabled.
fn apply_enabled_adapters(scheduler: &mut Scheduler, opts: &Options) {
    let Some(selected) = opts.enabled_adapters.as_deref() else {
        return;
    };
    for aid in 0..MAX_ADAPTERS {
        scheduler.set_disabled(aid, !selected.contains(&(aid as u8)));
    }
}

/// `ad->pa` and `ad->fn` from the `/dev/dvb/adapterN/frontendM` path (dvb.cpp:2418).
fn set_phy_numbers(config: &mut AdapterConfig, path_adapter: u32, path_frontend: u32) {
    config.phy_adapter = i32::try_from(path_adapter).unwrap_or(-1);
    config.phy_frontend = i32::try_from(path_frontend).unwrap_or(-1);
}

fn adapter_config() -> AdapterConfig {
    let mut config = AdapterConfig {
        enabled: true,
        ..AdapterConfig::default()
    };
    // A file replay source stands in for a DVB-S2 frontend, whose Linux
    // capabilities are SYS_DVBS and SYS_DVBS2 (adapter.cpp:283-371 only
    // advertises the systems the frontend reports).
    config.sys[0] = DeliverySystem::DvbS2;
    config.sys[1] = DeliverySystem::DvbS;
    config
}

fn first_free_adapter_slot(
    scheduler: &Scheduler,
    handles: &[Option<AdapterHandle>],
) -> Option<usize> {
    (0..MAX_ADAPTERS).find(|&aid| scheduler.adapter(aid).is_none() && handles[aid].is_none())
}

fn first_free_satip_slot(
    scheduler: &Scheduler,
    handles: &[Option<AdapterHandle>],
    satip: &SatipSettings,
) -> Option<usize> {
    (0..MAX_ADAPTERS).find(|&aid| {
        scheduler.adapter(aid).is_none() && handles[aid].is_none() && !satip.adapter_disabled(aid)
    })
}

fn update_adapter_thresholds(
    thresholds: &mut [Option<i64>; MAX_ADAPTERS],
    handles: &[Option<AdapterHandle>],
    session: &SessionManager,
    outputs: &HashMap<i32, ActiveOutput>,
    udp_threshold: i32,
    tcp_threshold: i32,
) {
    let any_live_udp = outputs
        .values()
        .any(|active| active.stream_type == StreamType::RtspUdp);
    for (aid, handle) in handles.iter().enumerate() {
        let Some(handle) = handle else {
            continue;
        };
        let Some(adapter) = session.scheduler().adapter(aid) else {
            continue;
        };
        let master_type = session
            .stream(adapter.master_sid)
            .map(|stream| stream.stream_type);
        let threshold = ms_net::dataplane::adapter_threshold(
            udp_threshold,
            tcp_threshold,
            adapter.sid_cnt.max(0) as usize,
            master_type,
            any_live_udp,
        );
        if thresholds[aid] != Some(threshold) && handle.send(Command::SetThreshold(threshold)) {
            thresholds[aid] = Some(threshold);
        }
    }
}

fn satipc_transport_code(transport: ms_tuner::satipc::Transport) -> i32 {
    match transport {
        ms_tuner::satipc::Transport::Udp => 0,
        ms_tuner::satipc::Transport::Tcp => 1,
        #[cfg(feature = "srt")]
        ms_tuner::satipc::Transport::Srt => 2,
    }
}

fn build_web_satipc(adapters: &[SatipAdapter]) -> Vec<Option<ms_net::web::SatipcState>> {
    let mut slots = vec![None; MAX_ADAPTERS];
    for entry in adapters {
        if entry.aid < slots.len() {
            slots[entry.aid] = Some(ms_net::web::SatipcState {
                sip: entry.host.clone(),
                transport_type: satipc_transport_code(entry.transport),
            });
        }
    }
    slots
}

fn satipc_adapter_config(server: &SatipServer) -> AdapterConfig {
    let [sys0, sys1] = server.systems();
    let mut config = AdapterConfig::new(sys0);
    config.sys[1] = sys1;
    // satipc.cpp:2027: `ad->type = ADAPTER_SATIP`, read by the status page as ad_type 2.
    config.adapter_type = ms_sched::AdapterType::Satip;
    config.name = format!("{} @ {}", server.host, server.transport.name());
    config
}

fn spawn_adapter(
    opts: &Options,
    aid: usize,
    tuner: Box<dyn Tuner + Send>,
    bandwidth: Option<Arc<Bandwidth>>,
    stages: Vec<Box<dyn TsStage>>,
    event_wake: Option<EventWake>,
) -> Result<AdapterHandle, String> {
    let buffer = usize::try_from(opts.adapter_buffer)
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(ms_net::dataplane::ADAPTER_BUFFER);
    spawn_adapter_with(
        aid,
        tuner,
        buffer,
        ms_net::dataplane::clamp_threshold(opts.udp_threshold),
        opts.emulate_pids_all,
        bandwidth,
        stages,
        event_wake,
    )
}

#[allow(clippy::too_many_arguments)]
fn spawn_adapter_with(
    aid: usize,
    tuner: Box<dyn Tuner + Send>,
    buffer: usize,
    threshold_ms: i64,
    emulate_pids_all: bool,
    bandwidth: Option<Arc<Bandwidth>>,
    stages: Vec<Box<dyn TsStage>>,
    event_wake: Option<EventWake>,
) -> Result<AdapterHandle, String> {
    let adapter_id = i32::try_from(aid).map_err(|_| format!("adapter index {aid} out of range"))?;
    AdapterHandle::spawn_with_stages_and_wake(
        tuner,
        DataPlaneConfig {
            adapter_id,
            adapter_buffer: buffer,
            threshold_ms,
            emulate_pids_all,
        },
        bandwidth,
        stages,
        event_wake,
    )
    .map_err(|error| format!("cannot start adapter {aid}: {error}"))
}

/// `add_satip_server` for an allocated slot.
fn spawn_satip(
    settings: &SatipSettings,
    server: &SatipServer,
    aid: usize,
    bandwidth: Option<Arc<Bandwidth>>,
    stages: Vec<Box<dyn TsStage>>,
    event_wake: Option<EventWake>,
) -> Result<AdapterHandle, String> {
    let (strength, snr) = settings.signal_multipliers(aid);
    let config = SatipcConfig {
        adapter_id: aid,
        server: server.clone(),
        start_rtp: settings.start_rtp,
        user_agent: format!("minisatip {}", env!("CARGO_PKG_VERSION")),
        adapter_timeout_ms: settings.adapter_timeout_ms,
        // src_satipc.cpp:605: both multipliers zero hides the server signal.
        ignore_signal: strength == 0.0 && snr == 0.0,
        bind_dev_ip: settings.bind_dev_ip,
        receive_buffer: settings.receive_buffer,
    };
    // The per-server source override is logged when the RTSP socket opens
    // (satipc.cpp:396, crates/ms-tuner/src/satipc/driver.rs).
    let tuner = SatipcTuner::new(&config)
        .map_err(|error| format!("cannot start satip adapter {aid}: {error}"))?;
    let buffer = usize::try_from(settings.adapter_buffer)
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(ms_net::dataplane::ADAPTER_BUFFER);
    spawn_adapter_with(
        aid,
        Box::new(tuner),
        buffer,
        settings.threshold_ms,
        settings.emulate_pids_all,
        bandwidth,
        stages,
        event_wake,
    )
}

/// `satip_getxml` timer period (src_minisatip.cpp:2006).
const SATIP_XML_POLL_MS: u64 = 120_000;

fn xml_poll_interval() -> Duration {
    let millis = std::env::var("MINISATIP_SATIP_XML_POLL_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(SATIP_XML_POLL_MS);
    Duration::from_millis(millis)
}

/// `find_satip_adapter` plus the start-up `satip_getxml` pass.
fn satip_servers(opts: &Options) -> Result<Vec<SatipServer>, String> {
    let over_tcp = opts.satip_rtsp_over_tcp != 0;
    let mut servers = match opts.satip_servers.as_deref() {
        Some(spec) => parse_satip_servers(spec, over_tcp)?,
        None => Vec::new(),
    };
    let Some(urls) = opts.satip_xml.as_deref() else {
        return Ok(servers);
    };
    for url in urls
        .split(|c: char| c == ',' || (c as u32) < 33)
        .filter(|url| !url.is_empty())
    {
        // Fetch failures and unparsable XML are logged at their source
        // (httpc.cpp:88-144, satipc.cpp:2223).
        let Ok((host, xml)) = fetch_satip_xml(url) else {
            continue;
        };
        let Some(description) = parse_satip_xml(&xml, &host) else {
            continue;
        };
        // detect_tuners_satip counts the adapters already configured for host:port.
        let mut detected = [0i32; MAX_DVBAPI_SYSTEMS];
        for server in &servers {
            if server.host == description.host
                && server.port == description.port
                && let Ok(code) = usize::try_from(delsys_code(server.delsys))
                && let Some(count) = detected.get_mut(code)
            {
                *count += 1;
            }
        }
        if detected == description.tuners {
            continue;
        }
        servers.retain(|server| server.host != description.host || server.port != description.port);
        servers.extend(description.servers(over_tcp));
    }
    Ok(servers)
}

/// Opens every `/dev/dvb` frontend and installs it in the scheduler.
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn spawn_dvb_adapters(
    opts: &Options,
    scheduler: &mut Scheduler,
    handles: &mut [Option<AdapterHandle>],
    bandwidth: Option<Arc<Bandwidth>>,
    ca: &mut CaRuntime,
    defer_dvbca: bool,
    event_wake: Option<EventWake>,
) -> Result<Vec<ms_ca_drivers::en50221::AdapterInfo>, String> {
    if opts.disable_dvb {
        ms_log::log!("DVB device detection disabled");
        return Ok(Vec::new());
    }
    let mut deferred_dvbca = Vec::new();
    let frontends = linux_dvb::enumerate(&LinuxDeviceTree, &LinuxFrontendProbe);
    let buffer = usize::try_from(opts.adapter_buffer)
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(ms_net::dataplane::ADAPTER_BUFFER);
    let masters = slave_masters(opts);
    let master_ids: HashSet<usize> = masters.iter().flatten().copied().collect();
    let master_registry = MasterRegistry::new();
    let mut physical: [Option<(u32, u32)>; MAX_ADAPTERS] = [None; MAX_ADAPTERS];
    for frontend in frontends {
        let aid = frontend.adapter as usize;
        if aid >= MAX_ADAPTERS {
            continue;
        }
        physical[aid] = Some((frontend.path_adapter, frontend.path_frontend));
        let selected = opts
            .enabled_adapters
            .as_ref()
            .is_none_or(|list| list.contains(&(aid as u8)));
        let diseqc = diseqc_params(opts, aid);
        let mut config = dvb_adapter_config(opts, aid, &frontend.systems, &diseqc);
        config.enabled = selected;
        set_phy_numbers(&mut config, frontend.path_adapter, frontend.path_frontend);
        let mut open_failed = false;
        let bridge: Box<dyn AdapterTuner> = if selected {
            match LinuxDvbTuner::open_for_adapter(
                aid as i32,
                frontend.path_adapter,
                frontend.path_frontend,
                opts.dvr_buffer,
                DemuxMode::from_option(opts.use_demux_device),
            ) {
                Ok(mut tuner) => {
                    config.name = frontend.name.clone();
                    // adapter.cpp:300: enigma2 sources each demux from its frontend.
                    let dmx_source = if opts.enigma {
                        frontend.path_frontend as i32
                    } else {
                        -1
                    };
                    let master = masters[aid].map_or(-1, |master| master as i32);
                    tuner.post_open(frontend.fbc, master, dmx_source);
                    apply_tuner_options(opts, aid, &diseqc, &mut tuner);
                    if master_ids.contains(&aid)
                        && let Ok(sec) = tuner.device().dup_sec()
                    {
                        master_registry.register_master(aid, Box::new(sec));
                    }
                    if !master_ids.is_empty() {
                        tuner = tuner.with_master_registry(master_registry.clone());
                    }
                    ca.set_hw_node(
                        aid,
                        frontend.path_adapter as i32,
                        frontend.path_frontend as i32,
                    );
                    let handle = spawn_adapter_with(
                        aid,
                        Box::new(tuner),
                        buffer,
                        ms_net::dataplane::clamp_threshold(opts.udp_threshold),
                        opts.emulate_pids_all,
                        bandwidth.clone(),
                        ca.stages(aid),
                        event_wake.clone(),
                    )?;
                    let bridge = DataPlaneTuner::from_handle(&handle);
                    handles[aid] = Some(handle);
                    // init_hw -> pmt_init_device -> dvbca_init_dev (ca.cpp:3891).
                    let ca_info = ms_ca_drivers::en50221::AdapterInfo::dvb(
                        aid as i32,
                        frontend.path_adapter,
                        frontend.path_frontend,
                    );
                    if defer_dvbca {
                        deferred_dvbca.push(ca_info);
                    } else {
                        ca.dvbca_init_dev(ca_info);
                    }
                    // adapter.cpp:360: end of the C++ init_hw for this device.
                    ms_log::log!(
                        "done opening adapter {} delivery systems: {} {} {} {}",
                        aid,
                        config.sys[0].name(),
                        config.sys[1].name(),
                        config.sys[2].name(),
                        config.sys[3].name()
                    );
                    Box::new(bridge)
                }
                Err(_) => {
                    // `dvb_open_device` logs the open failure itself (dvb.cpp:911).
                    config.enabled = false;
                    open_failed = true;
                    Box::new(UnavailableTuner)
                }
            }
        } else {
            Box::new(UnavailableTuner)
        };
        scheduler.add_adapter(aid, config, bridge);
        if open_failed {
            scheduler.set_disabled(aid, true);
        }
        // Default frontend map: the URL frontend number is 1-based and
        // `get_adapter_nw` reads `fe_map[fe - 1]`, so `?fe=N` selects
        // adapter N-1 unless `-s` installs another map.
        scheduler.set_fe_map_entry(aid, aid as i16);
    }
    for &mid in &master_ids {
        if !master_registry.has_master(mid)
            && let Some((pa, fe)) = physical[mid]
            && let Ok(sec) = LinuxSecDevice::open_frontend(pa, fe)
        {
            master_registry.register_master(mid, Box::new(sec));
        }
    }
    Ok(deferred_dvbca)
}

/// Opens each DDCI device as a CI adapter after the tuners (`find_ddci_adapter`,
/// `ddci_open_device`, `ddci_post_init`).
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
fn spawn_ddci_adapters(
    opts: &Options,
    nodes: &[crate::ddci::linux::DdciNode],
    hub: &crate::ddci::DdciHub,
    scheduler: &mut Scheduler,
    handles: &mut [Option<AdapterHandle>],
    bandwidth: Option<Arc<Bandwidth>>,
    ca: &mut CaRuntime,
    event_wake: Option<EventWake>,
) -> Result<(), String> {
    // `find_ddci_adapter` logs the index it starts allocating from.
    let next = first_free_adapter_slot(scheduler, handles).unwrap_or(MAX_ADAPTERS);
    ms_log::logl!(
        ms_log::LOG_DDCI,
        "Starting find_ddci_adapter with index {}",
        next
    );
    for node in nodes {
        let Some(aid) = first_free_adapter_slot(scheduler, handles) else {
            break;
        };
        ms_log::logl!(
            ms_log::LOG_DDCI,
            "find_ddci_adapter: adding {} {} to the list of devices",
            node.pa,
            node.fe
        );
        let (reader, writer) = match crate::ddci::linux::open(aid, node) {
            Ok(pair) => pair,
            Err(_) => {
                // ddci_open_device logged the failure.
                continue;
            }
        };
        // `--ddci-capture` wraps both ends; without it they pass through unchanged.
        let (writer, reader) = ca.ci_io(aid, Box::new(writer), Box::new(reader));
        hub.open_device(
            aid,
            writer,
            u8::try_from(aid).is_ok_and(|id| opts.disable_cat.contains(&id)),
        );
        let buffer = usize::try_from(opts.adapter_buffer)
            .ok()
            .filter(|size| *size > 0)
            .unwrap_or(ms_net::dataplane::ADAPTER_BUFFER);
        let handle = spawn_adapter_with(
            aid,
            reader,
            buffer,
            ms_net::dataplane::clamp_threshold(opts.udp_threshold),
            opts.emulate_pids_all,
            bandwidth.clone(),
            ca.ci_stages(aid),
            event_wake.clone(),
        )?;
        // The CAM output is read without client streams (ddci_read_sec_data).
        handle.send(Command::KeepReading(true));
        let bridge = DataPlaneTuner::from_handle(&handle);
        let mut config = AdapterConfig {
            enabled: true,
            adapter_type: ms_sched::AdapterType::Ci,
            ..AdapterConfig::default()
        };
        // ddci.cpp:1664-1665 sets ad->pa and ad->fn for each CI device.
        set_phy_numbers(&mut config, node.pa, node.fe);
        scheduler.add_adapter(aid, config, Box::new(bridge));
        handles[aid] = Some(handle);
        scheduler.post_tune_adapter(aid);
        ca.adapter_added(scheduler, aid);
        ca.dvbca_init_dev(ms_ca_drivers::en50221::AdapterInfo::ci(
            aid as i32, node.pa, node.fe,
        ));
    }
    Ok(())
}

/// Discovers and opens Enigma2 4K DVR loopback DDCI adapters (`--enigma-ddci`, #1527).
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn spawn_enigma_loopback_adapters(
    opts: &Options,
    hub: &crate::ddci::DdciHub,
    scheduler: &mut Scheduler,
    handles: &mut [Option<AdapterHandle>],
    bandwidth: Option<Arc<Bandwidth>>,
    ca: &mut CaRuntime,
    event_wake: Option<EventWake>,
) -> Result<(), String> {
    let mut used_adapters = std::collections::BTreeSet::new();
    let mut disabled_adapters = std::collections::BTreeSet::new();
    let mut used_pa0_fns = std::collections::BTreeSet::new();
    for aid in 0..MAX_ADAPTERS {
        if scheduler.is_disabled(aid) {
            disabled_adapters.insert(aid);
        }
        if let Some(ad) = scheduler.adapter(aid) {
            used_adapters.insert(aid);
            if ad.config.enabled
                && !scheduler.is_disabled(aid)
                && ad.config.phy_adapter == 0
                && ad.config.phy_frontend >= 0
            {
                used_pa0_fns.insert(ad.config.phy_frontend as u32);
            }
        } else if handles.get(aid).is_some_and(Option::is_some) {
            used_adapters.insert(aid);
        }
    }
    let owned_slots: std::collections::BTreeSet<u32> = hub
        .lock()
        .ddci
        .devices
        .values()
        .filter_map(|d| (d.loopback && d.slot_claimed).then_some(d.ci_slot)?)
        .collect();
    let candidates = crate::enigma_ddci::discover_loopbacks(
        &crate::enigma_ddci::SysLoopbackFs,
        &used_adapters,
        &disabled_adapters,
        &used_pa0_fns,
        &owned_slots,
    );
    let buffer = usize::try_from(opts.adapter_buffer)
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(ms_net::dataplane::ADAPTER_BUFFER);
    for cand in candidates {
        let Ok(opened) = crate::enigma_ddci::linux::open(
            cand.aid,
            cand.pa,
            cand.fn_num,
            cand.ci_slot,
            opts.dvr_buffer,
            hub.clone(),
        ) else {
            continue;
        };
        let (writer, reader) = ca.ci_io(cand.aid, Box::new(opened.writer), Box::new(opened.reader));
        hub.open_loopback_device(
            cand.aid,
            Some(cand.ci_slot),
            writer,
            u8::try_from(cand.aid).is_ok_and(|id| opts.disable_cat.contains(&id)),
            opened.push_cfg,
            opened.on_first_channel,
        );
        let handle = spawn_adapter_with(
            cand.aid,
            reader,
            buffer,
            ms_net::dataplane::clamp_threshold(opts.udp_threshold),
            opts.emulate_pids_all,
            bandwidth.clone(),
            ca.ci_stages(cand.aid),
            event_wake.clone(),
        )?;
        handle.send(Command::KeepReading(true));
        let bridge = DataPlaneTuner::from_handle(&handle);
        let mut config = AdapterConfig {
            enabled: true,
            adapter_type: ms_sched::AdapterType::Ci,
            ..AdapterConfig::default()
        };
        set_phy_numbers(&mut config, cand.pa, cand.fn_num);
        scheduler.add_adapter(cand.aid, config, Box::new(bridge));
        handles[cand.aid] = Some(handle);
        scheduler.post_tune_adapter(cand.aid);
        ca.adapter_added(scheduler, cand.aid);
        ca.dvbca_claim_loopback_slot(cand.ci_slot);
        ca.dvbca_init_dev(ms_ca_drivers::en50221::AdapterInfo::enigma_loopback(
            cand.aid as i32,
            cand.pa,
            cand.fn_num,
            Some(cand.ci_slot),
        ));
    }
    Ok(())
}

/// Builds the scheduler view of one enumerated frontend.
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn dvb_adapter_config(
    opts: &Options,
    aid: usize,
    probed: &[DeliverySystem],
    diseqc: &DiseqcParams,
) -> AdapterConfig {
    let mut config = AdapterConfig {
        max_pids: opts.max_pids,
        ..AdapterConfig::default()
    };
    for (slot, system) in adapter_systems(opts, aid, probed)
        .into_iter()
        .filter(|system| *system != DeliverySystem::Undefined)
        .take(MAX_DELSYS)
        .enumerate()
    {
        config.sys[slot] = system;
    }
    config.absolute_table = absolute_table(opts, aid);
    config.master_source = slave_masters(opts)[aid];
    config.switch_type = match diseqc.switch_type {
        SWITCH_UNICABLE => SwitchType::Unicable,
        SWITCH_JESS => SwitchType::Jess,
        SWITCH_SLAVE => SwitchType::Slave,
        _ => SwitchType::None,
    };
    config.lnb_switch = diseqc.lnb_switch.max(0) as u32;
    config.lnb_circular = diseqc.lnb_circular.max(0) as u32;
    config
}

/// Delivery systems for one adapter: `-Y` wins over the probed capabilities.
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn adapter_systems(opts: &Options, aid: usize, probed: &[DeliverySystem]) -> Vec<DeliverySystem> {
    let Some(delsys) = opts
        .delsys
        .iter()
        .rev()
        .find(|entry| usize::from(entry.adapter) == aid)
    else {
        return probed.to_vec();
    };
    vec![
        to_tuner_delsys(delsys.system),
        to_tuner_delsys(delsys.secondary),
    ]
}

#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn to_tuner_delsys(system: ms_config::DeliverySystem) -> DeliverySystem {
    use ms_config::DeliverySystem as Config;
    match system {
        Config::Undefined => DeliverySystem::Undefined,
        Config::Dvbs => DeliverySystem::DvbS,
        Config::Dvbs2 => DeliverySystem::DvbS2,
        Config::Dvbt => DeliverySystem::DvbT,
        Config::Dvbt2 => DeliverySystem::DvbT2,
        Config::Dvbc => DeliverySystem::DvbC,
        Config::Dvbc2 => DeliverySystem::DvbC2,
        Config::Dvbcb => DeliverySystem::Other(2),
        Config::Dss => DeliverySystem::Other(4),
        Config::Dvbh => DeliverySystem::Other(7),
        Config::Isdbt => DeliverySystem::Other(8),
        Config::Isdbs => DeliverySystem::Other(9),
        Config::Isdbc => DeliverySystem::Other(10),
        Config::Atsc => DeliverySystem::Other(11),
        Config::Atscmh => DeliverySystem::Other(12),
        Config::Dmbth => DeliverySystem::Other(13),
        Config::Cmmb => DeliverySystem::Other(14),
        Config::Dab => DeliverySystem::Other(15),
        Config::Turbo => DeliverySystem::Other(17),
        Config::Dvbcc => DeliverySystem::Other(18),
    }
}

/// `-A` table: `table[src] = position + (src - first)` (adapter.cpp:1804-1815).
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn absolute_table(opts: &Options, aid: usize) -> [u8; ms_sched::MAX_SOURCES] {
    let mut table = [0u8; ms_sched::MAX_SOURCES];
    for entry in &opts.absolute_sources {
        if usize::from(entry.adapter) != aid || entry.src > entry.src_end {
            continue;
        }
        for (count, src) in (entry.src..=entry.src_end).enumerate() {
            if let Some(slot) = table.get_mut(usize::from(src)) {
                *slot = entry.position.saturating_add(count as u8);
            }
        }
    }
    table
}

/// `-S` bindings with the C++ first-wins/force-master rules (adapter.cpp:2013).
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn slave_masters(opts: &Options) -> [Option<usize>; MAX_ADAPTERS] {
    let mut state = [-1i32; MAX_ADAPTERS];
    for entry in &opts.slaves {
        let slave = usize::from(entry.adapter);
        if slave >= MAX_ADAPTERS || state[slave] != -1 {
            continue;
        }
        if !(0..MAX_ADAPTERS as i32).contains(&entry.master) {
            continue;
        }
        let master = entry.master as usize;
        if state[master] < 0 {
            if state[master] == -1 {
                state[master] = -2;
            }
            state[slave] = entry.master;
        }
    }
    std::array::from_fn(|index| (state[index] >= 0).then_some(state[index] as usize))
}

/// Per-adapter DiSEqC/LNB/unicable parameters, starting from the global options.
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn diseqc_params(opts: &Options, aid: usize) -> DiseqcParams {
    let mut params = DiseqcParams {
        fast: opts.diseqc_fast,
        addr: opts.diseqc_addr,
        committed_no: opts.diseqc_committed_no,
        uncommitted_no: opts.diseqc_uncommitted_no,
        before_cmd: opts.diseqc_before_cmd,
        after_cmd: opts.diseqc_after_cmd,
        after_repeated_cmd: opts.diseqc_after_repeated_cmd,
        after_switch: opts.diseqc_after_switch,
        after_burst: opts.diseqc_after_burst,
        after_tone: opts.diseqc_after_tone,
        // kHz, like TuneParams::freq; C++ copies opts as-is (adapter.cpp:102-106).
        lnb_low: opts.lnb_low,
        lnb_high: opts.lnb_high,
        lnb_switch: opts.lnb_switch,
        lnb_circular: opts.lnb_circular,
        ..DiseqcParams::default()
    };
    if let Some(entry) = opts
        .diseqc
        .iter()
        .rev()
        .find(|entry| usize::from(entry.adapter) == aid)
    {
        params.fast = i32::from(entry.fast);
        params.addr = i32::from(entry.addr);
        params.committed_no = entry.committed_no;
        params.uncommitted_no = entry.uncommitted_no;
    }
    if let Some(entry) = opts
        .diseqc_timings
        .iter()
        .rev()
        .find(|entry| usize::from(entry.adapter) == aid)
    {
        params.before_cmd = entry.before_cmd;
        params.after_cmd = entry.after_cmd;
        params.after_repeated_cmd = entry.after_repeated_cmd;
        params.after_switch = entry.after_switch;
        params.after_burst = entry.after_burst;
        params.after_tone = entry.after_tone;
    }
    if let Some(entry) = opts
        .unicable
        .iter()
        .rev()
        .find(|entry| usize::from(entry.adapter) == aid)
    {
        params.switch_type = match entry.kind {
            ms_config::UnicableKind::Unicable => SWITCH_UNICABLE,
            ms_config::UnicableKind::Jess => SWITCH_JESS,
        };
        params.uslot = entry.slot;
        params.ufreq = entry.freq;
        params.pin = entry.pin;
        params.only13v = i32::from(entry.only_13v);
    }
    if let Some(entry) = opts
        .lnb
        .iter()
        .rev()
        .find(|entry| usize::from(entry.adapter) == aid)
    {
        params.lnb_low = entry.low;
        params.lnb_high = entry.high;
        params.lnb_switch = entry.switch;
        params.lnb_circular = entry.circular;
    }
    params
}

/// Applies per-adapter state the backend reads but the scheduler does not.
#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn signal_force_bits(force: ms_config::SignalForce) -> u8 {
    let mut bits = TUNER_FORCE_NO;
    if force.strength_percent {
        bits |= TUNER_FORCE_STRENGTH_PERCENT;
    }
    if force.strength_decibel {
        bits |= TUNER_FORCE_STRENGTH_DECIBEL;
    }
    if force.snr_percent {
        bits |= TUNER_FORCE_SNR_PERCENT;
    }
    if force.snr_decibel {
        bits |= TUNER_FORCE_SNR_DECIBEL;
    }
    bits
}

#[cfg(all(feature = "linux-dvb", target_os = "linux"))]
fn apply_tuner_options(
    opts: &Options,
    aid: usize,
    diseqc: &DiseqcParams,
    tuner: &mut LinuxDvbTuner,
) {
    tuner.set_diseqc_params(*diseqc);
    let signal = opts
        .signal_multipliers
        .iter()
        .rev()
        .find(|entry| usize::from(entry.adapter) == aid);
    let diseqc_multi = opts
        .diseqc_multis
        .iter()
        .rev()
        .find(|entry| usize::from(entry.adapter) == aid)
        .map_or(opts.diseqc_multi, |entry| entry.position);
    let state = tuner.state_mut();
    state.id = aid as i32;
    state.master_source = slave_masters(opts)[aid].map_or(-1, |master| master as i32);
    state.diseqc_multi = diseqc_multi;
    let (strength, snr, force) = match signal {
        Some(entry) => (entry.strength, entry.snr, signal_force_bits(entry.force)),
        None => (
            opts.strength_multiplier,
            opts.snr_multiplier,
            signal_force_bits(opts.signal_force),
        ),
    };
    state.strength_multiplier = strength;
    state.snr_multiplier = snr;
    state.force_tuner_signal = force;
}

fn try_acquire_conn_slot(counter: &AtomicUsize, cap: usize) -> bool {
    let mut cur = counter.load(Ordering::Relaxed);
    loop {
        if cur >= cap {
            return false;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

struct ActiveConnGuard(Arc<AtomicUsize>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_listener(
    listener: TcpListener,
    protocol: Protocol,
    name: &str,
    requests: Sender<Inbound>,
    shutdown: Arc<AtomicBool>,
    shutdown_wake: ShutdownWake,
    next_id: Arc<Mutex<u64>>,
    active_conns: Arc<AtomicUsize>,
) -> Result<BoundedThread, String> {
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("cannot configure {name} listener: {error}"))?;
    BoundedThread::spawn(format!("{name}-accept"), move || {
        accept_loop(
            listener,
            protocol,
            requests,
            shutdown,
            shutdown_wake,
            next_id,
            active_conns,
        );
    })
    .map_err(|error| format!("cannot start {name} listener: {error}"))
}

/// Gives the logger the standard thread name (`thread_info[].thread_name`).
fn adopt_thread_name() {
    if let Some(name) = thread::current().name() {
        ms_log::set_thread_name(name);
    }
}

fn accept_loop(
    listener: TcpListener,
    protocol: Protocol,
    requests: Sender<Inbound>,
    shutdown: Arc<AtomicBool>,
    shutdown_wake: ShutdownWake,
    next_id: Arc<Mutex<u64>>,
    active_conns: Arc<AtomicUsize>,
) {
    adopt_thread_name();
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let fd = stream.as_raw_fd();
                if !try_acquire_conn_slot(&active_conns, MAX_SOCKS) {
                    ms_log::log!(
                        "ERROR on accept: connection limit ({}) reached, dropping socket {}",
                        MAX_SOCKS,
                        fd
                    );
                    continue;
                }
                let guard = ActiveConnGuard(Arc::clone(&active_conns));
                let conn_id = {
                    let mut next = next_id.lock().unwrap_or_else(PoisonError::into_inner);
                    let conn_id = *next;
                    *next = next.wrapping_add(1);
                    conn_id
                };
                let requests = requests.clone();
                let shutdown = Arc::clone(&shutdown);
                let wake = shutdown_wake.clone();
                let spawn =
                    thread::Builder::new()
                        .name(format!("conn{conn_id}"))
                        .spawn(move || {
                            serve_connection(
                                stream, protocol, conn_id, requests, shutdown, wake, guard,
                            )
                        });
                if spawn.is_err() {
                    // socketworks.cpp:556-558.
                    ms_log::log!(
                        "ERROR on accept: could not add new socket {} to the list",
                        fd
                    );
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                #[cfg(target_os = "linux")]
                {
                    if let Some(wake) = shutdown_wake.as_deref() {
                        let _ = ms_net::sys::poll_wait_readable_or_wake(
                            listener.as_raw_fd(),
                            wake.raw_fd(),
                            ACCEPT_POLL.as_millis() as i32,
                        );
                    } else {
                        let _ = ms_net::sys::poll_wait_readable(
                            listener.as_raw_fd(),
                            ACCEPT_POLL.as_millis() as i32,
                        );
                    }
                }
                #[cfg(not(target_os = "linux"))]
                thread::sleep(ACCEPT_POLL);
            }
            Err(error) => {
                // socketworks.cpp:551-553; keep running on transient accept errors.
                ms_log::log!(
                    "sockets_accept: failed {}: {}",
                    ms_log::errno(&error),
                    ms_log::strerror(&error)
                );
                if shutdown.load(Ordering::SeqCst) || is_fatal_accept_error(&error) {
                    break;
                }
                thread::sleep(ACCEPT_POLL);
            }
        }
    }
}

fn is_fatal_accept_error(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EBADF | libc::EINVAL | libc::ENOTSOCK | libc::EOPNOTSUPP)
    )
}

fn serve_connection(
    mut stream: TcpStream,
    protocol: Protocol,
    conn_id: u64,
    requests: Sender<Inbound>,
    shutdown: Arc<AtomicBool>,
    shutdown_wake: ShutdownWake,
    _conn_guard: ActiveConnGuard,
) {
    #[cfg(not(target_os = "linux"))]
    let _ = &shutdown_wake;
    adopt_thread_name();
    // The logged `s->sock`; the number stays meaningful after the close.
    let fd = stream.as_raw_fd();
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
    let local_ip = stream
        .local_addr()
        .map(|address| address.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_owned());
    let peer = match stream.peer_addr() {
        Ok(peer) => peer,
        Err(_) => return,
    };
    let conn_state = Arc::new(AtomicUsize::new(0));
    if requests
        .send(Inbound::Opened(conn_id, Arc::clone(&conn_state)))
        .is_err()
    {
        return;
    }
    let mut buffer = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut reads = 0u64;
    let mut last_io = Instant::now();
    'read: while !shutdown.load(Ordering::SeqCst) {
        #[cfg(target_os = "linux")]
        {
            let wait = if let Some(wake) = shutdown_wake.as_deref() {
                ms_net::sys::poll_wait_readable_or_wake(fd, wake.raw_fd(), CONN_IDLE_POLL_MS)
            } else {
                ms_net::sys::poll_wait_readable(fd, READ_TIMEOUT.as_millis() as i32)
            };
            if wait == ms_tuner::WaitReadable::TimedOut {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                if conn_state.load(Ordering::Relaxed) == 0 && last_io.elapsed() >= IDLE_CONN_TIMEOUT
                {
                    break;
                }
                continue;
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                reads += 1;
                last_io = Instant::now();
                buffer.extend_from_slice(&chunk[..read]);
                loop {
                    match parse_request_logged(
                        &buffer,
                        protocol == Protocol::Http,
                        i32::try_from(conn_id).unwrap_or(-1),
                        // `s->sid` lives in the runtime thread's connection
                        // map, not in this reader thread.
                        -1,
                    ) {
                        ParseOutcome::Complete { request, consumed } => {
                            // Only the enabled mask pays for the copy
                            // (minisatip.cpp:1227-1232, 1555-1559).
                            let raw = if ms_log::enabled(ms_log::LOG_HTTP) {
                                buffer[..consumed].to_vec()
                            } else {
                                Vec::new()
                            };
                            buffer.drain(..consumed);
                            let Ok(writer) = stream.try_clone() else {
                                break 'read;
                            };
                            let message = ConnectionRequest {
                                conn_id,
                                protocol,
                                peer,
                                local_ip: local_ip.clone(),
                                writer,
                                request,
                                reads,
                                fd,
                                len: consumed,
                                raw,
                            };
                            if requests.send(Inbound::Request(Box::new(message))).is_err() {
                                return;
                            }
                        }
                        ParseOutcome::Incomplete { consumed }
                        | ParseOutcome::Ignored { consumed } => {
                            if consumed > 0 {
                                buffer.drain(..consumed);
                                let _ = requests.send(Inbound::Interleaved(conn_id));
                            }
                            break;
                        }
                        ParseOutcome::Discarded | ParseOutcome::Malformed => {
                            buffer.clear();
                            break;
                        }
                    }
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                if conn_state.load(Ordering::Relaxed) == 0 && last_io.elapsed() >= IDLE_CONN_TIMEOUT
                {
                    break;
                }
                continue;
            }
            Err(_) => break,
        }
    }
    let _ = requests.send(Inbound::Closed(conn_id, fd));
}

fn spawn_ssdp(
    config: SsdpConfig,
    identity: SharedIdentity,
    io: UdpSsdpIo,
    shutdown: Arc<AtomicBool>,
) -> Result<BoundedThread, String> {
    BoundedThread::spawn("ssdp", move || ssdp_loop(config, identity, io, shutdown))
        .map_err(|error| format!("SSDP: {error}"))
}

fn ssdp_loop(
    config: SsdpConfig,
    identity: SharedIdentity,
    io: UdpSsdpIo,
    shutdown: Arc<AtomicBool>,
) {
    adopt_thread_name();
    let _ = io.set_read_timeout(Some(SSDP_READ_TIMEOUT));
    let mut server = SsdpServer::new(io, config).with_identity(identity);
    let origin = Instant::now();
    let mut next_announce = 0i64;
    let mut buffer = [0u8; 4096];
    while !shutdown.load(Ordering::SeqCst) {
        let now = origin.elapsed().as_millis() as i64;
        if now >= next_announce {
            let _ = server.announce(now);
            next_announce = now + ANNOUNCE_INTERVAL_MS;
        }
        match server.io().recv_from(&mut buffer) {
            Ok((length, peer)) => {
                let date = format_http_date(SystemTime::now());
                let _ = server.handle(
                    &buffer[..length],
                    &peer.ip().to_string(),
                    peer.port(),
                    &date,
                    now,
                );
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
    let _ = server.byebye();
}

#[cfg(feature = "srt")]
#[allow(unsafe_code)]
fn close_unacquired_fd(fd: RawFd) {
    // SAFETY: caller ensures `fd` is still owned and not yet acquired by libsrt.
    unsafe {
        libc::close(fd);
    }
}

#[cfg(feature = "srt")]
fn start_srt_listener(
    config: &ServerConfig,
) -> Option<ms_net::srt::SrtListener<ms_net::srt::LibSrtOps>> {
    use std::os::fd::IntoRawFd;

    if !ms_net::srt::LibSrtOps::startup() {
        crate::sys::log_error(format_args!(
            "minisatip: SRT disabled: {}",
            ms_net::srt::LibSrtOps::last_error()
        ));
        return None;
    }
    // srt_listener_init uses udp_bind, so the same SO_BINDTODEVICE and reuse
    // flags apply (srt.cpp:139-145, socketworks.cpp:250-322).
    let socket = match ms_net::sys::udp_bind_reuse(
        SocketAddr::new(config.bind_ip, config.rtsp_port),
        config.bind_dev.as_deref(),
    ) {
        Ok(socket) => socket,
        Err(_error) => {
            // srt.cpp:145-147: LOG_AND_RETURN(-1, ...); the caller reports
            // the failed listener like a failed sockets_add (minisatip.cpp:1971).
            ms_net::srt::LibSrtOps::cleanup();
            ms_log::log_and_return!(
                None,
                "SRT listener: UDP bind failed on port {}",
                config.rtsp_port
            );
        }
    };
    let udp_fd = socket.into_raw_fd();
    let mut listener = ms_net::srt::SrtListener::new(Arc::new(ms_net::srt::LibSrtOps));
    if let Err(error) = listener.init(udp_fd) {
        if matches!(
            error,
            ms_net::srt::SrtError::CreateSocket | ms_net::srt::SrtError::Bind
        ) {
            close_unacquired_fd(udp_fd);
        }
        crate::sys::log_error(format_args!("minisatip: SRT disabled: {error}"));
        ms_net::srt::LibSrtOps::cleanup();
        return None;
    }
    // srt.cpp:195-196
    ms_log::log!(
        "SRT listener started on port {}, srt_sock={}, udp_fd={}",
        config.rtsp_port,
        listener.listener_socket(),
        listener.udp_fd()
    );
    Some(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_config::{SignalForce, SignalMultiplier};

    // LNB values stay in kHz like TuneParams::freq (minisatip.cpp:678-681, adapter.cpp:102-106).
    #[cfg(all(feature = "linux-dvb", target_os = "linux"))]
    #[test]
    fn default_lnb_maps_ku_band_into_the_tuner_range() {
        use ms_tuner::linux_dvb::{DvbTransponder, lnb_hiband, lnb_int_freq};
        let opts = Options::default();
        let params = diseqc_params(&opts, 0);
        assert_eq!(params.lnb_low, 9_750_000);
        assert_eq!(params.lnb_high, 10_600_000);
        assert_eq!(params.lnb_switch, 11_700_000);
        let high = ms_tuner::TuneParams {
            freq: 11_794_000,
            pol: ms_tuner::Polarization::Vertical,
            ..ms_tuner::TuneParams::default()
        };
        let tp = DvbTransponder::from_params(&high, params);
        assert_eq!(lnb_hiband(&tp, &params), 1);
        assert_eq!(lnb_int_freq(&tp, &params), 1_194_000);
        let low = ms_tuner::TuneParams {
            freq: 10_847_000,
            pol: ms_tuner::Polarization::Vertical,
            ..ms_tuner::TuneParams::default()
        };
        let tp = DvbTransponder::from_params(&low, params);
        assert_eq!(lnb_hiband(&tp, &params), 0);
        assert_eq!(lnb_int_freq(&tp, &params), 1_097_000);
    }

    #[test]
    fn atoi_ports_are_truncated_like_htons() {
        // socketworks.cpp:55-103 stores the port in a 16-bit sockaddr field;
        // minisatip.cpp:965 accepts any atoi result.
        assert_eq!(port16(554), 554);
        assert_eq!(port16(0), 0);
        assert_eq!(port16(70_000), 4_464);
        assert_eq!(port16(-1), 65_535);
    }

    /// Splits `__DATE__` ("Mmm dd yyyy", the day space-padded for 1-9).
    fn date_fields(date: &str) -> Option<(&str, u32, &str)> {
        let mut fields = date.split_whitespace();
        let month = fields.next()?;
        let day = fields.next()?.parse().ok()?;
        let year = fields.next()?;
        if fields.next().is_some() {
            return None;
        }
        Some((month, day, year))
    }

    #[test]
    fn datetime_compile_has_the_cpp_date_and_time_format() {
        // minisatip.cpp:1149-1150: `sprintf("%s | %s", __DATE__, __TIME__)`;
        // __DATE__ is "Mmm dd yyyy" and __TIME__ is "hh:mm:ss".
        let stamp = ms_config::BUILD_DATETIME;
        let (date, time) = stamp.split_once(" | ").expect("date | time");
        let (month, day, year) = date_fields(date).expect("Mmm dd yyyy");
        assert!(
            [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"
            ]
            .contains(&month),
            "{stamp}"
        );
        assert!((1..=31).contains(&day), "{stamp}");
        assert_eq!(year.len(), 4, "{stamp}");
        // A single-digit day is space-padded: "Nov  3 2026".
        assert_eq!(date_fields("Nov  3 2026"), Some(("Nov", 3, "2026")));
        let clock: Vec<&str> = time.split(':').collect();
        assert_eq!(clock.len(), 3);
        assert!(clock.iter().all(|field| field.len() == 2));
    }

    #[test]
    fn local_ip_is_the_route_source_address() {
        // getlocalip connects a UDP socket and reads getsockname (socketworks.cpp:239-244).
        assert_eq!(local_ip("127.0.0.1", true), "127.0.0.1");
        assert_eq!(local_ip("not a host", true), "");
    }

    fn multiplier(adapter: u8, strength: f32, snr: f32) -> SignalMultiplier {
        SignalMultiplier {
            adapter,
            strength,
            snr,
            force: SignalForce {
                strength_percent: false,
                strength_decibel: false,
                snr_percent: false,
                snr_decibel: false,
            },
        }
    }

    // src_adapter.cpp:2204-2217: a per-adapter -M entry overrides the globals;
    // adapters without an entry keep the global values.
    #[test]
    fn per_adapter_multipliers_override_globals() {
        let opts = Options {
            strength_multiplier: 1.0,
            snr_multiplier: 1.0,
            signal_multipliers: vec![multiplier(2, 0.0, 1.0), multiplier(3, 0.0, 0.0)],
            ..Options::default()
        };
        let settings = SatipSettings::from_options(&opts, 5500);
        assert_eq!(settings.signal_multipliers(0), (1.0, 1.0));
        assert_eq!(settings.signal_multipliers(2), (0.0, 1.0));
        assert_eq!(settings.signal_multipliers(3), (0.0, 0.0));
    }

    #[cfg(all(feature = "linux-dvb", target_os = "linux"))]
    #[test]
    fn wildcard_signal_force_maps_to_tuner_bits() {
        let bits = signal_force_bits(SignalForce {
            strength_percent: true,
            strength_decibel: false,
            snr_percent: false,
            snr_decibel: true,
        });
        assert_eq!(bits, TUNER_FORCE_STRENGTH_PERCENT | TUNER_FORCE_SNR_DECIBEL);
    }

    // src_satipc.cpp:605: only both-zero multipliers hide the server signal.
    #[test]
    fn satipc_ignores_signal_only_when_both_multipliers_are_zero() {
        let opts = Options {
            signal_multipliers: vec![multiplier(0, 0.0, 1.0), multiplier(1, 0.0, 0.0)],
            ..Options::default()
        };
        let settings = SatipSettings::from_options(&opts, 5500);
        let ignore = |aid| {
            let (strength, snr) = settings.signal_multipliers(aid);
            strength == 0.0 && snr == 0.0
        };
        assert!(!ignore(0), "one non-zero multiplier keeps the signal");
        assert!(ignore(1), "both zero multipliers hide the signal");
        assert!(!ignore(2), "globals default to one");
    }

    // src_satipc.cpp:816-822: bind_dev_ip() is the RTSP source and UDP bind
    // address; it is NULL unless --bind-dev was given.
    #[test]
    fn bind_dev_ip_comes_only_from_bind_dev() {
        let mut opts = Options {
            bind: Some("127.0.0.2".to_owned()),
            ..Options::default()
        };
        let settings = SatipSettings::from_options(&opts, 5500);
        assert_eq!(settings.bind_dev_ip, None, "--bind is not bind_dev_ip()");

        opts.bind_dev = Some("lo".to_owned());
        // `lo` resolves to 127.0.0.1 on every Linux host running the suite.
        let settings = SatipSettings::from_options(&opts, 5500);
        assert_eq!(
            settings.bind_dev_ip,
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "--bind-dev must resolve to its IPv4 address"
        );
    }

    struct NoopTuner;

    impl AdapterTuner for NoopTuner {
        fn tune(&mut self, _params: &TuneParams) -> Result<(), TuneError> {
            Ok(())
        }
    }

    // adapter.cpp:1626-1646 and ad_disabled: without -e nothing is disabled; with
    // -e every slot not listed is disabled, including slots with no adapter.
    #[test]
    fn enabled_list_disables_every_unlisted_slot() {
        let mut scheduler = Scheduler::new();
        scheduler.add_adapter(0, AdapterConfig::default(), Box::new(NoopTuner));
        apply_enabled_adapters(&mut scheduler, &Options::default());
        assert!(!scheduler.is_disabled(0));
        assert!(!scheduler.is_disabled(5), "no -e disables nothing");

        let opts = Options {
            enabled_adapters: Some(vec![0, 1]),
            ..Options::default()
        };
        apply_enabled_adapters(&mut scheduler, &opts);
        assert!(!scheduler.is_disabled(0));
        assert!(!scheduler.is_disabled(1), "listed slot without hardware");
        assert!(scheduler.is_disabled(2), "unlisted slot");
        assert!(scheduler.is_disabled(99), "every slot up to MAX_ADAPTERS");
    }

    // dvb.cpp:2418: ad->pa and ad->fn are the /dev/dvb/adapterN/frontendM numbers.
    #[test]
    fn dvb_frontend_numbers_become_phy_adapter_and_frontend() {
        let mut config = AdapterConfig::default();
        assert_eq!((config.phy_adapter, config.phy_frontend), (0, 0));
        set_phy_numbers(&mut config, 3, 1);
        assert_eq!((config.phy_adapter, config.phy_frontend), (3, 1));
    }

    /// Serves one HTTP/1.0 response after `delay`, then closes the connection.
    fn serve_satip_xml(delay: Duration, body: &str) -> (String, JoinHandle<()>) {
        use std::io::Write as _;
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let port = listener.local_addr().expect("addr").port();
        let body = body.to_owned();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            thread::sleep(delay);
            let response = format!("HTTP/1.0 200 OK\r\n\r\n{body}");
            let _ = stream.write_all(response.as_bytes());
        });
        (format!("http://127.0.0.1:{port}/"), handle)
    }

    // httpc.cpp:129-144 fetches off the control loop; the poll must return
    // before the server answers and deliver the result through the channel.
    #[test]
    fn satip_xml_poll_fetches_without_blocking_the_caller() {
        let body = "<satip:X_SATIPCAP xmlns:satip=\"urn:ses-com:satip\">DVBS2-1</satip:X_SATIPCAP>";
        let (url, server) = serve_satip_xml(Duration::from_secs(1), body);
        let mut poll = SatipXmlPoll {
            urls: vec![url.clone()],
            over_tcp: false,
            next: Instant::now(),
            interval: Duration::from_secs(120),
            fetched: None,
            started_at: None,
            cancel: None,
        };

        let started = Instant::now();
        poll.fetch_due(Instant::now());
        assert!(poll.fetched.is_some(), "fetch thread started");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "poll returned before the server answered"
        );
        poll.fetch_due(Instant::now());
        assert!(poll.fetched.is_some(), "no second fetch while in flight");

        let mut results = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while poll.fetched.is_some() && Instant::now() < deadline {
            results.extend(poll.drain());
            thread::sleep(Duration::from_millis(10));
        }
        server.join().expect("server");
        let (got_url, over_tcp, host, xml) = results.into_iter().next().expect("fetch result");
        assert_eq!(got_url, url);
        assert!(!over_tcp);
        assert_eq!(host, "127.0.0.1");
        let parsed = parse_satip_xml(&xml, &host).expect("caps");
        assert_eq!(parsed.tuners_for(ms_tuner::DeliverySystem::DvbS2), 1);
    }

    #[test]
    fn satip_xml_poll_resets_stuck_fetch_after_deadline() {
        let (_tx, rx) = mpsc::channel::<SatipXmlFetch>();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut poll = SatipXmlPoll {
            urls: Vec::new(),
            over_tcp: false,
            next: Instant::now(),
            interval: Duration::from_secs(120),
            fetched: Some(rx),
            started_at: Some(Instant::now() - SATIP_XML_DEADLINE - Duration::from_secs(1)),
            cancel: Some(Arc::clone(&cancel)),
        };

        assert!(poll.drain().is_empty());
        assert!(poll.fetched.is_none());
        assert!(poll.started_at.is_none());
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn free_slot_helpers_skip_occupied_scheduler_and_handle_slots() {
        struct StubTuner;
        impl AdapterTuner for StubTuner {
            fn tune(&mut self, _params: &TuneParams) -> Result<(), TuneError> {
                Ok(())
            }
        }
        struct NoopTuner;
        impl Tuner for NoopTuner {
            fn tune(&mut self, _p: &TuneParams) -> ms_tuner::Result<()> {
                Ok(())
            }
            fn set_pids(&mut self, _p: &PidSet) -> ms_tuner::Result<()> {
                Ok(())
            }
            fn status(&self) -> ms_tuner::SignalStatus {
                ms_tuner::SignalStatus::default()
            }
            fn read(&mut self, _b: &mut ms_tuner::TsBuf) -> ms_tuner::Result<usize> {
                Ok(0)
            }
        }
        let mut sched = Scheduler::new();
        sched.add_adapter(0, AdapterConfig::default(), Box::new(StubTuner));
        let mut handles: Vec<Option<AdapterHandle>> = (0..MAX_ADAPTERS).map(|_| None).collect();
        let h1 = AdapterHandle::spawn(
            Box::new(NoopTuner),
            DataPlaneConfig {
                adapter_id: 1,
                ..DataPlaneConfig::default()
            },
        )
        .unwrap();
        handles[1] = Some(h1);

        assert_eq!(first_free_adapter_slot(&sched, &handles), Some(2));
        let satip = SatipSettings::from_options(&Options::default(), 6500);
        assert_eq!(first_free_satip_slot(&sched, &handles, &satip), Some(2));
    }

    #[test]
    fn threshold_cache_deduplicates_and_retries_after_send_failure() {
        struct StubTuner;
        impl AdapterTuner for StubTuner {
            fn tune(&mut self, _params: &TuneParams) -> Result<(), TuneError> {
                Ok(())
            }
        }
        struct BlockingTuner {
            release: Option<Receiver<()>>,
        }
        impl Tuner for BlockingTuner {
            fn tune(&mut self, _p: &TuneParams) -> ms_tuner::Result<()> {
                if let Some(rx) = &self.release {
                    let _ = rx.recv();
                }
                Ok(())
            }
            fn set_pids(&mut self, _p: &PidSet) -> ms_tuner::Result<()> {
                Ok(())
            }
            fn status(&self) -> ms_tuner::SignalStatus {
                ms_tuner::SignalStatus::default()
            }
            fn read(&mut self, _b: &mut ms_tuner::TsBuf) -> ms_tuner::Result<usize> {
                Ok(0)
            }
        }
        let mut sched = Scheduler::new();
        sched.add_adapter(
            0,
            AdapterConfig::new(DeliverySystem::DvbS2),
            Box::new(StubTuner),
        );
        let session = SessionManager::with_scheduler(sched);
        let mut handles: Vec<Option<AdapterHandle>> = (0..MAX_ADAPTERS).map(|_| None).collect();
        let (tx, rx) = mpsc::channel();
        let h0 = AdapterHandle::spawn(
            Box::new(BlockingTuner { release: Some(rx) }),
            DataPlaneConfig::default(),
        )
        .unwrap();
        // Hold AD0 inside `tune()` so the 4096 queued commands cannot drain yet.
        assert!(h0.tune(TuneParams::default()));
        thread::sleep(Duration::from_millis(10));
        for _ in 0..4096 {
            let _ = h0.send(Command::SetThreshold(10));
        }
        handles[0] = Some(h0);
        let mut cache = [None; MAX_ADAPTERS];
        let outputs = HashMap::new();
        update_adapter_thresholds(&mut cache, &handles, &session, &outputs, 200, 100);
        assert_eq!(
            cache[0], None,
            "failed SetThreshold must not populate cache"
        );
        drop(tx);

        // With a fresh handle, cache updates once and stays populated.
        let h_ok = AdapterHandle::spawn(
            Box::new(BlockingTuner { release: None }),
            DataPlaneConfig::default(),
        )
        .unwrap();
        handles[0] = Some(h_ok);
        update_adapter_thresholds(&mut cache, &handles, &session, &outputs, 200, 100);
        assert!(cache[0].is_some());
    }

    #[test]
    fn satipc_metadata_populates_adapter_name_and_web_satipc() {
        let server = SatipServer {
            host: "10.1.2.3".to_owned(),
            port: 554,
            fe: 0,
            delsys: DeliverySystem::DvbS2,
            source_ip: String::new(),
            transport: ms_tuner::satipc::Transport::Tcp,
            no_pids_all: false,
        };
        let cfg = satipc_adapter_config(&server);
        assert_eq!(cfg.name, "10.1.2.3 @ TCP");
        let slots = build_web_satipc(&[SatipAdapter {
            aid: 2,
            host: server.host.clone(),
            port: server.port,
            delsys: server.delsys,
            transport: server.transport,
        }]);
        assert_eq!(
            slots[2],
            Some(ms_net::web::SatipcState {
                sip: "10.1.2.3".to_owned(),
                transport_type: 1,
            })
        );
    }

    #[test]
    fn replay_tuner_slots_respect_count_env_and_enabled_mask() {
        let mut sched = Scheduler::new();
        let opts = Options {
            enabled_adapters: Some(vec![0, 1]),
            ..Options::default()
        };
        apply_enabled_adapters(&mut sched, &opts);
        // With MINISATIP_REPLAY_ADAPTERS=1 and -e 0-1, slot 0 is the tuner and 1 is free for DDCI.
        assert_eq!(replay_tuner_slots(&opts, &sched, Some(1)), (vec![0], 1));
        assert_eq!(replay_tuner_slots(&opts, &sched, Some(2)), (vec![0, 1], 2));
        // Without the env var, `-e 0-1` falls back to legacy adapter_ids.
        assert_eq!(replay_tuner_slots(&opts, &sched, None), (vec![0, 1], 2));

        let mut empty_sched = Scheduler::new();
        let empty = Options {
            enabled_adapters: Some(Vec::new()),
            ..Options::default()
        };
        apply_enabled_adapters(&mut empty_sched, &empty);
        assert_eq!(
            replay_tuner_slots(&empty, &empty_sched, Some(1)),
            (vec![], 1)
        );
    }

    #[test]
    fn accept_error_classification_treats_transient_errors_as_recoverable() {
        for errno in [
            libc::ECONNABORTED,
            libc::ECONNRESET,
            libc::EINTR,
            libc::EPROTO,
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOMEM,
            libc::ENOBUFS,
        ] {
            let err = io::Error::from_raw_os_error(errno);
            assert!(!is_fatal_accept_error(&err), "errno {errno} must continue");
        }
        for errno in [libc::EBADF, libc::EINVAL, libc::ENOTSOCK, libc::EOPNOTSUPP] {
            assert!(is_fatal_accept_error(&io::Error::from_raw_os_error(errno)));
        }
    }
}
