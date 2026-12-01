//! Serving a [`FakeCam`] over a byte link: one host write in, one module reply out.

use crate::cam::FakeCam;
use std::io::{self, Read, Write};
use std::sync::Mutex;

/// Largest message read at once, as `ca_read_tpdu` does.
pub const MAX_MESSAGE: usize = 4096;
/// TS read chunk for DDCI stream sockets (64 packets = 12,032 bytes).
#[cfg(unix)]
const DDCI_CHUNK: usize = 188 * 64;

fn lock(cam: &Mutex<FakeCam>) -> std::sync::MutexGuard<'_, FakeCam> {
    cam.lock().unwrap_or_else(|e| e.into_inner())
}

/// Serves TPDUs until EOF; every `read` is taken as one host TPDU, like the C++
/// host treats every `read` of the CA device as one module reply.
pub fn serve_tpdu<S: Read + Write>(cam: &Mutex<FakeCam>, link: &mut S) -> io::Result<()> {
    let mut buf = [0u8; MAX_MESSAGE];
    loop {
        let n = match link.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let reply = lock(cam).handle_tpdu(&buf[..n]);
        if let Some(reply) = reply {
            link.write_all(&reply)?;
            link.flush()?;
        }
    }
}

/// Serves TPDUs on a datagram socket, which keeps message boundaries; an empty
/// datagram ends the loop.
#[cfg(unix)]
pub fn serve_datagram(
    cam: &Mutex<FakeCam>,
    sock: &std::os::unix::net::UnixDatagram,
) -> io::Result<()> {
    let mut buf = [0u8; MAX_MESSAGE];
    loop {
        let n = match sock.recv(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let reply = lock(cam).handle_tpdu(&buf[..n]);
        if let Some(reply) = reply {
            sock.send(&reply)?;
        }
    }
}

/// Serves TPDUs on a bound datagram socket, answering each sender at its own
/// address (the hosts bind a client path and connect); an empty datagram ends it.
#[cfg(unix)]
pub fn serve_datagram_listener(
    cam: &Mutex<FakeCam>,
    sock: &std::os::unix::net::UnixDatagram,
) -> io::Result<()> {
    let mut buf = [0u8; MAX_MESSAGE];
    loop {
        let (n, from) = match sock.recv_from(&mut buf) {
            Ok((0, _)) => return Ok(()),
            Ok(received) => received,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let reply = lock(cam).handle_tpdu(&buf[..n]);
        if let Some(reply) = reply {
            // A host that went away is not an error for the CAM.
            let _ = sock.send_to_addr(&reply, &from);
        }
    }
}

/// Serves the DDCI TS stream on a bound unix listener until `stop` is set.
#[cfg(unix)]
pub fn serve_ddci_listener(
    cam: &Mutex<FakeCam>,
    listener: &std::os::unix::net::UnixListener,
    stop: &std::sync::atomic::AtomicBool,
) -> io::Result<()> {
    use std::sync::atomic::Ordering;

    while !stop.load(Ordering::Relaxed) {
        let (stream, _) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        serve_ddci_stream(cam, stream, stop);
    }
    Ok(())
}

#[cfg(unix)]
fn serve_ddci_stream(
    cam: &Mutex<FakeCam>,
    mut stream: std::os::unix::net::UnixStream,
    stop: &std::sync::atomic::AtomicBool,
) {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let mut buf = [0u8; DDCI_CHUNK];
    while !stop.load(Ordering::Relaxed) {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let out = {
                    let mut guard = lock(cam);
                    guard.write_ts(&buf[..n]);
                    guard.read_ts()
                };
                if !out.is_empty() && !write_ddci(&mut stream, &out, stop) {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                let out = {
                    let mut guard = lock(cam);
                    if guard.ts_pending() > 0 {
                        guard.read_ts()
                    } else {
                        Vec::new()
                    }
                };
                if !out.is_empty() && !write_ddci(&mut stream, &out, stop) {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[cfg(unix)]
fn write_ddci(
    stream: &mut std::os::unix::net::UnixStream,
    mut data: &[u8],
    stop: &std::sync::atomic::AtomicBool,
) -> bool {
    use std::sync::atomic::Ordering;

    while !data.is_empty() && !stop.load(Ordering::Relaxed) {
        match stream.write(data) {
            Ok(0) => return false,
            Ok(n) => data = &data[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return false,
        }
    }
    !stop.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use crate::config::CamConfig;
    use crate::host::{parse_r_tpdu, tpdu};
    use crate::tags::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    /// In-memory duplex: each queued message is returned by one `read`.
    struct Duplex {
        input: VecDeque<Vec<u8>>,
        output: Vec<Vec<u8>>,
    }

    impl Read for Duplex {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(m) = self.input.pop_front() else {
                return Ok(0);
            };
            buf[..m.len()].copy_from_slice(&m);
            Ok(m.len())
        }
    }

    impl Write for Duplex {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.push(buf.to_vec());
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn cam() -> Mutex<FakeCam> {
        Mutex::new(FakeCam::new(
            CamConfig::default(),
            Arc::new(ManualClock::new(0)),
        ))
    }

    #[test]
    fn duplex_gets_one_reply_per_message() {
        let cam = cam();
        let mut link = Duplex {
            input: VecDeque::from([tpdu(T_CREATE_TC, &[]), tpdu(T_DATA_LAST, &[])]),
            output: Vec::new(),
        };
        serve_tpdu(&cam, &mut link).unwrap();
        assert_eq!(link.output.len(), 2);
        assert_eq!(link.output[0], [0, 1, T_CTC_REPLY, 1, 1, T_SB, 2, 1, 0x80]);
        assert_eq!(parse_r_tpdu(&link.output[1]).unwrap().sb, Some(0x80));
    }

    #[cfg(unix)]
    #[test]
    fn datagram_socket_round_trip() {
        use std::os::unix::net::UnixDatagram;
        let (host, module) = UnixDatagram::pair().unwrap();
        let cam = Arc::new(cam());
        let c = Arc::clone(&cam);
        let t = std::thread::spawn(move || serve_datagram(&c, &module));
        host.send(&tpdu(T_CREATE_TC, &[])).unwrap();
        let mut buf = [0u8; 64];
        let n = host.recv(&mut buf).unwrap();
        assert_eq!(buf[2], T_CTC_REPLY);
        assert!(n > 5);
        host.send(&[]).unwrap();
        t.join().unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ddci_listener_round_trips_ts_and_stops_cleanly() {
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = std::env::temp_dir().join(format!("ms-fakecam-ddci-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ddci");
        let listener = UnixListener::bind(&path).unwrap();
        let cam = Arc::new(cam());
        let stop = Arc::new(AtomicBool::new(false));
        let (c, s) = (Arc::clone(&cam), Arc::clone(&stop));
        let t = std::thread::spawn(move || serve_ddci_listener(&c, &listener, &s));

        let mut host = UnixStream::connect(&path).unwrap();
        let mut clear = [0xAAu8; 188];
        clear[..4].copy_from_slice(&[0x47, 0x01, 0x01, 0x10]);
        let mut scrambled = [0x55u8; 188];
        scrambled[..4].copy_from_slice(&[0x47, 0x01, 0x02, 0x90]);
        host.write_all(&clear).unwrap();
        host.write_all(&scrambled).unwrap();

        let mut got = [0u8; 188 * 2];
        host.read_exact(&mut got).unwrap();
        assert_eq!(&got[..188], &clear);
        assert_eq!(&got[188..], &scrambled);
        let stats = lock(&cam).ts_stats();
        assert_eq!(
            (stats.packets_in, stats.packets_out, stats.still_scrambled),
            (2, 2, 1)
        );

        drop(host);
        stop.store(true, Ordering::Relaxed);
        let _ = UnixStream::connect(&path);
        t.join().unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
