//! Harness CA and DDCI devices for replay adapters (`MINISATIP_REPLAY_CA`, DEV-283;
//! `MINISATIP_REPLAY_DDCI`, DEV-302): unix sockets stand in for `/dev/dvb/adapterN/{ca,sec}M`.

use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::time::Duration;

use ms_ca_drivers::ddci::CiWriter;
use ms_ca_drivers::en50221::link::{CA_CI_LINK, CA_CI_MODULE_PRESENT, CA_CI_MODULE_READY};
use ms_ca_drivers::en50221::{CaLink, CaOpener, SlotInfo};
use ms_tuner::{PidSet, SignalStatus, TsBuf, TuneParams, Tuner, TunerError, WaitReadable};

/// Opens the fake CAM socket of the replay adapter in the device path.
pub struct ReplayCaOpener {
    /// Socket path; `%d` is replaced by the adapter number, else only adapter 0 has one.
    template: String,
}

impl ReplayCaOpener {
    pub fn new(template: String) -> Self {
        Self { template }
    }

    /// The fake CAM socket of `adapter`, if it has one.
    fn socket_path(&self, adapter: u32) -> Option<String> {
        if self.template.contains("%d") {
            Some(self.template.replacen("%d", &adapter.to_string(), 1))
        } else {
            (adapter == 0).then(|| self.template.clone())
        }
    }
}

/// The adapter number of `/dev/dvb/adapterN/caM`.
fn adapter_of(path: &str) -> Option<u32> {
    path.strip_prefix("/dev/dvb/adapter")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

impl CaOpener for ReplayCaOpener {
    fn open(&mut self, path: &str) -> io::Result<Box<dyn CaLink>> {
        let not_found = || io::Error::from(io::ErrorKind::NotFound);
        let adapter = adapter_of(path).ok_or_else(not_found)?;
        let server = self.socket_path(adapter).ok_or_else(not_found)?;
        // One client path per adapter; a reconnect rebinds it.
        let client = format!("{server}.c{adapter}");
        let _ = std::fs::remove_file(&client);
        let sock = UnixDatagram::bind(&client)?;
        if let Err(error) = sock.connect(&server) {
            let _ = std::fs::remove_file(&client);
            return Err(error);
        }
        // The CA worker polls on a timer, so reads must not block.
        sock.set_nonblocking(true)?;
        Ok(Box::new(ReplayCaLink { sock }))
    }
}

/// One TPDU per datagram, as one per read on the device; the slot is always ready.
struct ReplayCaLink {
    sock: UnixDatagram,
}

impl CaLink for ReplayCaLink {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.sock.recv(buf)
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.sock.send(buf)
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

    fn raw_fd(&self) -> Option<i32> {
        Some(self.sock.as_raw_fd())
    }
}

/// Splits comma-separated `MINISATIP_REPLAY_DDCI` socket paths.
pub fn parse_ddci_paths(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Connects a non-blocking unix stream socket standing in for `/dev/dvb/adapterN/sec0`.
pub fn open_ddci(aid: usize, path: &str) -> io::Result<(ReplayDdciReader, ReplayDdciWriter)> {
    ms_log::log!("DDCI opening [{}] replay {}", aid, path);
    let stream = UnixStream::connect(path)?;
    stream.set_nonblocking(true)?;
    let reader = stream.try_clone()?;
    ms_log::log!(
        "opened DDCI adapter {} fe:{} dvr:{}",
        aid,
        stream.as_raw_fd(),
        reader.as_raw_fd()
    );
    Ok((ReplayDdciReader::new(reader), ReplayDdciWriter::new(stream)))
}

/// Read half of the replay DDCI TS stream, presented as the CI adapter's tuner.
pub struct ReplayDdciReader {
    stream: UnixStream,
    scratch: Vec<u8>,
    eof: bool,
}

impl ReplayDdciReader {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            scratch: Vec::new(),
            eof: false,
        }
    }
}

impl Tuner for ReplayDdciReader {
    fn tune(&mut self, _params: &TuneParams) -> Result<(), TunerError> {
        Ok(())
    }

    fn set_pids(&mut self, _pids: &PidSet) -> Result<(), TunerError> {
        Ok(())
    }

    fn status(&self) -> SignalStatus {
        SignalStatus::default()
    }

    fn wait_readable(&mut self, timeout: Duration) -> WaitReadable {
        let cap = timeout.min(Duration::from_millis(20));
        if self.eof {
            std::thread::sleep(cap);
            return WaitReadable::TimedOut;
        }
        #[cfg(target_os = "linux")]
        {
            ms_net::sys::poll_wait_readable(self.stream.as_raw_fd(), cap.as_millis() as i32)
        }
        #[cfg(not(target_os = "linux"))]
        {
            std::thread::sleep(cap.min(Duration::from_millis(5)));
            WaitReadable::Ready
        }
    }

    fn read(&mut self, buf: &mut TsBuf) -> Result<usize, TunerError> {
        let want = buf.remaining_bytes();
        if self.scratch.len() < want {
            self.scratch.resize(want, 0);
        }
        match self.stream.read(&mut self.scratch[..want]) {
            Ok(0) => {
                self.eof = true;
                Ok(0)
            }
            Ok(n) => Ok(buf.push_data(&self.scratch[..n])),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(0),
            Err(e) => Err(TunerError::Io(e)),
        }
    }
}

/// Write half of the replay DDCI TS stream (`writev` on `ad->fe`).
pub struct ReplayDdciWriter {
    stream: UnixStream,
    errno: i32,
    error: String,
}

impl ReplayDdciWriter {
    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            errno: 0,
            error: String::new(),
        }
    }
}

impl CiWriter for ReplayDdciWriter {
    fn writev(&mut self, iov: &[&[u8]]) -> isize {
        let res = if iov.len() == 1 {
            self.stream.write(iov[0])
        } else {
            let slices: Vec<io::IoSlice<'_>> = iov.iter().map(|s| io::IoSlice::new(s)).collect();
            self.stream.write_vectored(&slices)
        };
        match res {
            Ok(n) => n as isize,
            Err(error) => {
                self.errno = ms_log::errno(&error);
                self.error = ms_log::strerror(&error);
                -1
            }
        }
    }

    fn last_errno(&self) -> i32 {
        self.errno
    }

    fn last_error(&self) -> &str {
        &self.error
    }

    fn fd(&self) -> i32 {
        self.stream.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn socket_paths_follow_the_template() {
        let one = ReplayCaOpener::new("/tmp/cam".to_owned());
        assert_eq!(one.socket_path(0).as_deref(), Some("/tmp/cam"));
        assert_eq!(one.socket_path(1), None);
        let each = ReplayCaOpener::new("/tmp/cam%d".to_owned());
        assert_eq!(each.socket_path(2).as_deref(), Some("/tmp/cam2"));
        assert_eq!(adapter_of("/dev/dvb/adapter3/ca0"), Some(3));
        assert_eq!(adapter_of("/dev/ci3"), None);
    }

    #[test]
    fn link_exchanges_datagrams_with_the_cam() {
        let dir = std::env::temp_dir().join(format!("msrs-rca-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let server = dir.join("cam");
        let cam = UnixDatagram::bind(&server).expect("bind");
        let mut opener = ReplayCaOpener::new(server.display().to_string());
        let mut link = opener.open("/dev/dvb/adapter0/ca0").expect("open");
        let mut buf = [0u8; 16];
        assert_eq!(
            link.read(&mut buf).map_err(|e| e.kind()),
            Err(io::ErrorKind::WouldBlock)
        );
        link.write(&[1, 2, 3]).expect("write");
        let (n, from) = cam.recv_from(&mut buf).expect("recv");
        assert_eq!(&buf[..n], [1, 2, 3]);
        cam.send_to_addr(&[4, 5], &from).expect("reply");
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(link.read(&mut buf).expect("read"), 2);
        assert!(link.slot_info().expect("info").flags & CA_CI_MODULE_READY != 0);
        assert!(
            opener.open("/dev/dvb/adapter1/ca0").is_err(),
            "only adapter 0 without %d"
        );
        let missing = dir.join("missing%d");
        let mut missing_opener = ReplayCaOpener::new(missing.display().to_string());
        assert!(missing_opener.open("/dev/dvb/adapter0/ca0").is_err());
        assert!(
            !dir.join("missing0.c0").exists(),
            "failed connect cleans up bound client socket"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ddci_paths_split_and_skip_empty() {
        assert!(parse_ddci_paths("").is_empty());
        assert_eq!(parse_ddci_paths("/tmp/ddci"), vec!["/tmp/ddci"]);
        assert_eq!(
            parse_ddci_paths(" /tmp/a , , /tmp/b "),
            vec!["/tmp/a", "/tmp/b"]
        );
    }

    #[test]
    fn ddci_stream_round_trips_ts_and_stops_spinning_on_eof() {
        let dir = std::env::temp_dir().join(format!("msrs-rddci-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("ddci");
        let listener = UnixListener::bind(&path).expect("bind");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut pkt = [0u8; 188];
            stream.read_exact(&mut pkt).expect("read");
            pkt[3] &= 0x3F;
            stream.write_all(&pkt).expect("write");
            let _ = done_rx.recv();
        });

        let (mut reader, mut writer) =
            open_ddci(1, &path.display().to_string()).expect("open_ddci");
        let mut pkt = [0x22u8; 188];
        pkt[..4].copy_from_slice(&[0x47, 0x01, 0x01, 0x90]);
        assert_eq!(writer.writev(&[&pkt]), 188);

        let mut buf = TsBuf::with_packets(4);
        assert_eq!(
            reader.wait_readable(Duration::from_millis(500)),
            WaitReadable::Ready
        );
        let n = reader.read(&mut buf).expect("read");
        assert_eq!(n, 188);
        assert_eq!(buf.as_bytes()[3], 0x10);
        let _ = done_tx.send(());
        peer.join().expect("peer");

        // Once peer closes, read observes EOF and wait_readable yields instead of spinning.
        assert_eq!(reader.read(&mut buf).expect("eof"), 0);
        assert_eq!(
            reader.wait_readable(Duration::from_millis(1)),
            WaitReadable::TimedOut
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
