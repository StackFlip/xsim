//! Non-blocking HTTP `POST /input` client forwarding touch and HID keys to `xsim-serve`.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use winit::keyboard::{KeyCode, PhysicalKey};
use xsim_serve::InputEvent;

const IO_TIMEOUT: Duration = Duration::from_secs(2);
const CHANNEL_CAPACITY: usize = 256;

/// Endpoint selection matching `xsim serve` listeners (`AF_UNIX` or `TCP`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeEndpoint {
    Unix(PathBuf),
    Tcp(SocketAddr),
}

/// Asynchronous input forwarder that never stalls the `winit` / `Vulkan` UI thread.
#[derive(Debug)]
pub struct ServeInputClient {
    tx: Option<SyncSender<InputEvent>>,
    sent_count: Arc<AtomicU64>,
    failed_count: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl ServeInputClient {
    /// Spawn a background worker posting 6-byte binary [`InputEvent`] packets to `POST /input`.
    #[must_use]
    pub fn spawn(endpoint: ServeEndpoint) -> Self {
        let (tx, rx) = mpsc::sync_channel::<InputEvent>(CHANNEL_CAPACITY);
        let sent_count = Arc::new(AtomicU64::new(0));
        let failed_count = Arc::new(AtomicU64::new(0));
        let sent_c = Arc::clone(&sent_count);
        let failed_c = Arc::clone(&failed_count);
        let worker = thread::spawn(move || worker_loop(&endpoint, &rx, &sent_c, &failed_c));
        Self {
            tx: Some(tx),
            sent_count,
            failed_count,
            worker: Some(worker),
        }
    }

    /// Queue an input event for delivery without blocking the caller.
    pub fn send(&self, event: InputEvent) {
        if let Some(tx) = &self.tx
            && tx.try_send(event).is_err()
        {
            self.failed_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Total events acknowledged `HTTP 200` by `xsim-serve`.
    #[must_use]
    pub fn sent_count(&self) -> u64 {
        self.sent_count.load(Ordering::Relaxed)
    }

    /// Total events that failed delivery.
    #[must_use]
    pub fn failed_count(&self) -> u64 {
        self.failed_count.load(Ordering::Relaxed)
    }
}

impl Drop for ServeInputClient {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.worker.take() {
            drop(handle.join());
        }
    }
}

fn worker_loop(
    endpoint: &ServeEndpoint,
    rx: &Receiver<InputEvent>,
    sent: &AtomicU64,
    failed: &AtomicU64,
) {
    while let Ok(first) = rx.recv() {
        let batch = drain_coalesced(first, rx);
        for ev in batch {
            if post_input_event(endpoint, ev).is_ok() {
                sent.fetch_add(1, Ordering::Relaxed);
            } else {
                failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Coalesce consecutive `TouchMove` events queued during a stall while keeping edges intact.
fn drain_coalesced(first: InputEvent, rx: &Receiver<InputEvent>) -> Vec<InputEvent> {
    let mut out = vec![first];
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, InputEvent::TouchMove { .. })
            && matches!(out.last(), Some(InputEvent::TouchMove { .. }))
        {
            if let Some(last) = out.last_mut() {
                *last = ev;
            }
        } else {
            out.push(ev);
        }
    }
    out
}

fn post_input_event(endpoint: &ServeEndpoint, ev: InputEvent) -> Result<(), String> {
    let payload = ev.encode().map_err(|err| format!("encode error: {err}"))?;
    let header = format!(
        "POST /input HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let mut resp = [0_u8; 64];
    let n = match endpoint {
        ServeEndpoint::Unix(path) => {
            let mut stream = UnixStream::connect(path).map_err(|e| e.to_string())?;
            stream
                .set_read_timeout(Some(IO_TIMEOUT))
                .map_err(|e| e.to_string())?;
            stream
                .set_write_timeout(Some(IO_TIMEOUT))
                .map_err(|e| e.to_string())?;
            stream
                .write_all(header.as_bytes())
                .map_err(|e| e.to_string())?;
            stream.write_all(&payload).map_err(|e| e.to_string())?;
            read_status_prefix(&mut stream, &mut resp)?
        }
        ServeEndpoint::Tcp(addr) => {
            let mut stream =
                TcpStream::connect_timeout(addr, IO_TIMEOUT).map_err(|e| e.to_string())?;
            stream
                .set_read_timeout(Some(IO_TIMEOUT))
                .map_err(|e| e.to_string())?;
            stream
                .set_write_timeout(Some(IO_TIMEOUT))
                .map_err(|e| e.to_string())?;
            stream
                .write_all(header.as_bytes())
                .map_err(|e| e.to_string())?;
            stream.write_all(&payload).map_err(|e| e.to_string())?;
            read_status_prefix(&mut stream, &mut resp)?
        }
    };
    let line = std::str::from_utf8(resp.get(..n).unwrap_or_default())
        .map_err(|_| "invalid HTTP status line".to_owned())?;
    if line.starts_with("HTTP/1.1 200") {
        Ok(())
    } else {
        Err(format!("unexpected /input HTTP status: {line}"))
    }
}

fn read_status_prefix(reader: &mut impl Read, buf: &mut [u8; 64]) -> Result<usize, String> {
    match reader.read(buf) {
        Ok(n) => Ok(n),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Ok(0),
        Err(err) => Err(err.to_string()),
    }
}

/// Map a `winit` physical key event to USB HID keyboard usage or synthetic Home button.
#[must_use]
pub const fn map_winit_key(key: PhysicalKey, pressed: bool) -> Option<InputEvent> {
    let PhysicalKey::Code(code) = key else {
        return None;
    };
    if matches!(code, KeyCode::Home) && pressed {
        return Some(InputEvent::HomeButton);
    }
    let Some(usage) = keycode_to_hid_usage(code) else {
        return None;
    };
    Some(InputEvent::KeyPress {
        hid_usage: usage,
        pressed,
    })
}

const fn keycode_to_hid_usage(code: KeyCode) -> Option<u16> {
    match code {
        KeyCode::KeyA => Some(0x04),
        KeyCode::KeyB => Some(0x05),
        KeyCode::KeyC => Some(0x06),
        KeyCode::KeyD => Some(0x07),
        KeyCode::KeyE => Some(0x08),
        KeyCode::KeyF => Some(0x09),
        KeyCode::KeyG => Some(0x0A),
        KeyCode::KeyH => Some(0x0B),
        KeyCode::KeyI => Some(0x0C),
        KeyCode::KeyJ => Some(0x0D),
        KeyCode::KeyK => Some(0x0E),
        KeyCode::KeyL => Some(0x0F),
        KeyCode::KeyM => Some(0x10),
        KeyCode::KeyN => Some(0x11),
        KeyCode::KeyO => Some(0x12),
        KeyCode::KeyP => Some(0x13),
        KeyCode::KeyQ => Some(0x14),
        KeyCode::KeyR => Some(0x15),
        KeyCode::KeyS => Some(0x16),
        KeyCode::KeyT => Some(0x17),
        KeyCode::KeyU => Some(0x18),
        KeyCode::KeyV => Some(0x19),
        KeyCode::KeyW => Some(0x1A),
        KeyCode::KeyX => Some(0x1B),
        KeyCode::KeyY => Some(0x1C),
        KeyCode::KeyZ => Some(0x1D),
        KeyCode::Digit1 => Some(0x1E),
        KeyCode::Digit2 => Some(0x1F),
        KeyCode::Digit3 => Some(0x20),
        KeyCode::Digit4 => Some(0x21),
        KeyCode::Digit5 => Some(0x22),
        KeyCode::Digit6 => Some(0x23),
        KeyCode::Digit7 => Some(0x24),
        KeyCode::Digit8 => Some(0x25),
        KeyCode::Digit9 => Some(0x26),
        KeyCode::Digit0 => Some(0x27),
        KeyCode::Enter => Some(0x28),
        KeyCode::Escape => Some(0x29),
        KeyCode::Backspace => Some(0x2A),
        KeyCode::Tab => Some(0x2B),
        KeyCode::Space => Some(0x2C),
        KeyCode::ArrowRight => Some(0x4F),
        KeyCode::ArrowLeft => Some(0x50),
        KeyCode::ArrowDown => Some(0x51),
        KeyCode::ArrowUp => Some(0x52),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use xsim_serve::config::{LogVerbosity, ServeConfig};
    use xsim_serve::server::ServeHandle;

    use super::*;

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        PathBuf::from(format!("/tmp/xsim-viewer-in-{tag}-{nanos}"))
    }

    #[test]
    fn maps_home_and_hid_keys() {
        assert_eq!(
            map_winit_key(PhysicalKey::Code(KeyCode::Home), true),
            Some(InputEvent::HomeButton)
        );
        assert_eq!(
            map_winit_key(PhysicalKey::Code(KeyCode::KeyA), true),
            Some(InputEvent::KeyPress {
                hid_usage: 0x04,
                pressed: true
            })
        );
    }

    #[test]
    fn delivers_events_to_live_serve_unix_socket() {
        let dir = unique_tmp_dir("unix");
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let display_sock = dir.join("display.sock");
        let input_sock = dir.join("input.sock");
        let serve_sock = dir.join("serve.sock");

        let cfg = ServeConfig {
            display_socket: display_sock,
            input_socket: input_sock.clone(),
            shm_path: None,
            serve_socket: Some(serve_sock.clone()),
            http_listen: None,
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            verbosity: LogVerbosity::Quiet,
        };
        let Ok(handle) = ServeHandle::start(&cfg) else {
            panic!("ServeHandle failed to start");
        };
        let Ok(mut bridge) = UnixStream::connect(&input_sock) else {
            panic!("connect input.sock failed");
        };
        assert!(
            bridge
                .set_read_timeout(Some(Duration::from_secs(2)))
                .is_ok()
        );
        thread::sleep(Duration::from_millis(50));

        let client = ServeInputClient::spawn(ServeEndpoint::Unix(serve_sock));
        client.send(InputEvent::TouchDown {
            x_norm_bp: 2500,
            y_norm_bp: 5000,
        });
        client.send(InputEvent::TouchUp {
            x_norm_bp: 2500,
            y_norm_bp: 5000,
        });
        drop(client);

        let mut pkt = [0_u8; 48];
        assert!(bridge.read_exact(&mut pkt).is_ok());
        assert!(bridge.read_exact(&mut pkt).is_ok());
        drop(handle);
        assert!(std::fs::remove_dir_all(dir).is_ok());
    }
}
