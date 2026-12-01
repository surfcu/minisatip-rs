//! Fake CAM for EN50221 scenarios (`cam: true` / `ddci: true`): `ms-fakecam` on
//! unix sockets reached via `MINISATIP_REPLAY_CA` and `MINISATIP_REPLAY_DDCI` (DEV-283).

use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use ms_fakecam::record::Event;
use ms_fakecam::tags::TAG_DATE_TIME;
use ms_fakecam::{CamConfig, FakeCam, MonotonicClock, Recorder};

/// CA system id of the `ca` capture profile.
const CAID: u16 = 0x0100;
/// TPDU data limit, so no datagram exceeds the 4096-byte reads of both hosts.
const MAX_TPDU_DATA: usize = 4000;

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// One fake CAM serving a server run (direct CA or DDCI); stopped on drop.
pub struct HarnessCam {
    /// Value for `MINISATIP_REPLAY_CA` (direct socket path or `cam%d` template).
    pub path: PathBuf,
    /// Value for `MINISATIP_REPLAY_DDCI` when serving a DDCI TS stream.
    pub ddci_path: Option<PathBuf>,
    ca_sock_path: PathBuf,
    dir: PathBuf,
    recorder: Recorder,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    ddci_thread: Option<thread::JoinHandle<()>>,
}

impl HarnessCam {
    /// Binds a short socket path (`sun_path` holds 108 bytes) for adapter 0 and serves it.
    pub fn start() -> std::io::Result<Self> {
        Self::start_inner(None)
    }

    /// Binds a DDCI TS stream and EN50221 socket (`cam<adapter>`) sharing one fake CAM.
    pub fn start_ddci(adapter: usize) -> std::io::Result<Self> {
        Self::start_inner(Some(adapter))
    }

    fn start_inner(ddci_adapter: Option<usize>) -> std::io::Result<Self> {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/msh-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let (path, ca_sock_path) = match ddci_adapter {
            Some(aid) => (dir.join("cam%d"), dir.join(format!("cam{aid}"))),
            None => (dir.join("cam"), dir.join("cam")),
        };
        let sock = UnixDatagram::bind(&ca_sock_path)?;
        let ddci_listener = match ddci_adapter {
            Some(_) => {
                let ddci_path = dir.join("ddci");
                let listener = UnixListener::bind(&ddci_path)?;
                Some((ddci_path, listener))
            }
            None => None,
        };
        let recorder = Recorder::new();
        let config = CamConfig {
            caids: vec![CAID],
            max_tpdu_data: Some(MAX_TPDU_DATA),
            ..CamConfig::default()
        };
        let cam = Arc::new(Mutex::new(FakeCam::with_recorder(
            config,
            Arc::new(MonotonicClock::default()),
            recorder.clone(),
        )));
        let stop = Arc::new(AtomicBool::new(false));
        let (ddci_path, ddci_thread) = match ddci_listener {
            Some((ddci_path, listener)) => {
                let cam_ts = Arc::clone(&cam);
                let stop_ts = Arc::clone(&stop);
                let handle = thread::spawn(move || {
                    let _ = ms_fakecam::io::serve_ddci_listener(&cam_ts, &listener, &stop_ts);
                });
                (Some(ddci_path), Some(handle))
            }
            None => (None, None),
        };
        let handle = thread::spawn(move || {
            let _ = ms_fakecam::io::serve_datagram_listener(&cam, &sock);
        });
        Ok(Self {
            path,
            ddci_path,
            ca_sock_path,
            dir,
            recorder,
            stop,
            thread: Some(handle),
            ddci_thread,
        })
    }

    /// The APDU log without times; DATE_TIME bodies carry the wall clock.
    pub fn lines(&self) -> Vec<String> {
        self.recorder
            .records()
            .iter()
            .map(|record| match &record.event {
                Event::Apdu { tag, .. } if *tag == TAG_DATE_TIME => {
                    let line = record.untimed();
                    match line.rfind(' ') {
                        Some(cut) => format!("{} <TIME>", &line[..cut]),
                        None => line,
                    }
                }
                _ => record.untimed(),
            })
            .collect()
    }
}

impl Drop for HarnessCam {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // An empty datagram ends the TPDU thread; a wake-up connect ends DDCI accept.
        if let Ok(sock) = UnixDatagram::unbound() {
            let _ = sock.send_to(&[], &self.ca_sock_path);
        }
        if let Some(ddci_path) = &self.ddci_path {
            let _ = UnixStream::connect(ddci_path);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.ddci_thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_joins_thread_and_cleans_socket_dir() {
        let cam = HarnessCam::start().expect("start fake cam");
        let dir = cam.dir.clone();
        assert!(cam.path.exists());
        drop(cam);
        assert!(!dir.exists());
    }

    #[test]
    fn ddci_drop_joins_both_threads_and_cleans_socket_dir() {
        let cam = HarnessCam::start_ddci(1).expect("start fake ddci cam");
        let dir = cam.dir.clone();
        assert!(cam.ca_sock_path.exists());
        assert!(cam.ddci_path.as_ref().is_some_and(|p| p.exists()));
        drop(cam);
        assert!(!dir.exists());
    }
}
