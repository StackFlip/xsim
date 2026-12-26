//! Explicit per-port host loopback forwarder (`host-port-<port>.sock` -> `127.0.0.1:<port>`).
//!
//! Each allowed TCP port is exposed through its own host-created Unix socket inside the per-device
//! socket directory. Because the guest cannot specify target hosts or ports over the socket, only
//! ports explicitly authorized on the host can ever be reached from an isolated simulator container.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Maximum number of host TCP ports a single simulator session may expose.
pub const MAX_ALLOWED_HOST_PORTS: usize = 64;

const MAX_CONNS_PER_PORT: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// Socket path inside `socket_dir` bridging guest loopback connections to host `127.0.0.1:<port>`.
#[must_use]
pub fn host_port_socket_path(socket_dir: &Path, port: u16) -> PathBuf {
    socket_dir.join(format!("host-port-{port}.sock"))
}

/// Parse a comma- or whitespace-separated list of allowed host TCP ports (`1..=65535`).
///
/// # Errors
/// Returns a descriptive error for port `0`, non-numeric tokens, out-of-range values, or more
/// than [`MAX_ALLOWED_HOST_PORTS`] distinct ports.
pub fn parse_allow_host_ports(raw: &str) -> Result<Vec<u16>, String> {
    let mut ports = BTreeSet::new();
    for token in raw.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        if token.is_empty() {
            continue;
        }
        let port = token
            .parse::<u16>()
            .map_err(|_| format!("invalid host port `{token}`: expected integer 1..=65535"))?;
        if port == 0 {
            return Err("invalid host port `0`: expected integer 1..=65535".to_owned());
        }
        ports.insert(port);
        if ports.len() > MAX_ALLOWED_HOST_PORTS {
            return Err(format!(
                "too many allowed host ports (maximum {MAX_ALLOWED_HOST_PORTS})"
            ));
        }
    }
    Ok(ports.into_iter().collect())
}

/// Validate a deduplicated list of allowed host TCP ports.
///
/// # Errors
/// Returns an error if port `0` is present or the list exceeds [`MAX_ALLOWED_HOST_PORTS`].
pub fn validate_allow_host_ports(ports: &[u16]) -> Result<Vec<u16>, String> {
    let mut set = BTreeSet::new();
    for &port in ports {
        if port == 0 {
            return Err("invalid --allow-host-port `0`: expected integer 1..=65535".to_owned());
        }
        set.insert(port);
        if set.len() > MAX_ALLOWED_HOST_PORTS {
            return Err(format!(
                "too many --allow-host-port entries (maximum {MAX_ALLOWED_HOST_PORTS})"
            ));
        }
    }
    Ok(set.into_iter().collect())
}

struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn try_acquire_slot(active: &Arc<AtomicUsize>) -> Option<ConnGuard> {
    let mut current = active.load(Ordering::Relaxed);
    while current < MAX_CONNS_PER_PORT {
        match active.compare_exchange_weak(
            current,
            current.saturating_add(1),
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Some(ConnGuard(Arc::clone(active))),
            Err(observed) => current = observed,
        }
    }
    None
}

fn connect_host_loopback(port: u16) -> io::Result<TcpStream> {
    let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    match TcpStream::connect_timeout(&v4, CONNECT_TIMEOUT) {
        Ok(stream) => Ok(stream),
        Err(v4_err) => {
            let v6 = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port);
            TcpStream::connect_timeout(&v6, CONNECT_TIMEOUT).map_err(|_| v4_err)
        }
    }
}

fn relay_connection(mut unix: UnixStream, port: u16) {
    let Ok(mut tcp) = connect_host_loopback(port) else {
        drop(unix.shutdown(Shutdown::Both));
        return;
    };
    drop(tcp.set_nodelay(true));
    let Ok(mut unix_reader) = unix.try_clone() else {
        return;
    };
    let Ok(mut tcp_writer) = tcp.try_clone() else {
        return;
    };
    let forward = thread::spawn(move || {
        drop(io::copy(&mut unix_reader, &mut tcp_writer));
        drop(tcp_writer.shutdown(Shutdown::Write));
    });
    drop(io::copy(&mut tcp, &mut unix));
    drop(unix.shutdown(Shutdown::Write));
    drop(forward.join());
}

/// Spawn a host loopback accept loop for one authorized TCP `port`.
#[must_use]
pub fn spawn_host_port_bridge(
    listener: UnixListener,
    port: u16,
    shutdown: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let active = Arc::new(AtomicUsize::new(0));
        while !shutdown.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let Some(guard) = try_acquire_slot(&active) else {
                        drop(stream.shutdown(Shutdown::Both));
                        continue;
                    };
                    drop(
                        thread::Builder::new()
                            .name(format!("host-port-{port}"))
                            .spawn(move || {
                                let _guard = guard;
                                relay_connection(stream, port);
                            }),
                    );
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::bind_unix_listener_blocking;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parses_deduplicates_and_rejects_invalid_host_ports() {
        assert_eq!(parse_allow_host_ports(""), Ok(Vec::new()));
        assert_eq!(parse_allow_host_ports(" ,  "), Ok(Vec::new()));
        assert_eq!(
            parse_allow_host_ports("8081, 3000 8081,19000"),
            Ok(vec![3000, 8081, 19000])
        );
        for bad in ["0", "65536", "-1", "http", "8081:8082"] {
            assert!(parse_allow_host_ports(bad).is_err(), "{bad}");
        }
        let too_many = (1..=65)
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_allow_host_ports(&too_many).is_err());
    }

    #[test]
    fn relays_bytes_to_authorized_loopback_port_and_stops_cleanly() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let echo = thread::spawn(move || {
            let (mut conn, _) = server.accept().unwrap();
            let mut buf = [0_u8; 32];
            let n = conn.read(&mut buf).unwrap();
            conn.write_all(&buf[..n]).unwrap();
        });

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(format!("/tmp/xsim-host-ports-{nonce}"));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = host_port_socket_path(&dir, port);
        let listener = bind_unix_listener_blocking(&sock).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let handle = spawn_host_port_bridge(listener, port, Arc::clone(&shutdown));

        let mut client = UnixStream::connect(&sock).unwrap();
        client.write_all(b"metro-bundle").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "metro-bundle");
        echo.join().unwrap();

        shutdown.store(true, Ordering::SeqCst);
        drop(UnixStream::connect(&sock));
        handle.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
