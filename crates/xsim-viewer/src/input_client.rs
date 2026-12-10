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

/// Coalesce consecutive move events queued during a stall while keeping edges intact.
fn drain_coalesced(first: InputEvent, rx: &Receiver<InputEvent>) -> Vec<InputEvent> {
    let mut out = vec![first];
    while let Ok(ev) = rx.try_recv() {
        let same_single_move = matches!(ev, InputEvent::TouchMove { .. })
            && matches!(out.last(), Some(InputEvent::TouchMove { .. }));
        let same_multi_move = matches!(
            (ev, out.last()),
            (
                InputEvent::FingerTouchMove { finger: f1, .. },
                Some(InputEvent::FingerTouchMove { finger: f2, .. })
            ) if f1 == *f2
        );
        if same_single_move || same_multi_move {
            if let Some(last) = out.last_mut() {
                *last = ev;
            }
        } else {
            out.push(ev);
        }
    }
    out
}

/// Request `POST /control/shake` on `xsim-serve`.
///
/// # Errors
/// Returns an error string if the endpoint fails or returns non-200 HTTP status.
pub fn request_control_shake(endpoint: &ServeEndpoint) -> Result<(), String> {
    let (status, _) = http_request_raw(endpoint, "POST", "/control/shake", &[])?;
    if status == 200 {
        Ok(())
    } else {
        Err(format!("POST /control/shake returned HTTP {status}"))
    }
}

/// Request `POST /control/orientation` on `xsim-serve`.
///
/// # Errors
/// Returns an error string if the endpoint fails or returns non-200 HTTP status.
pub fn request_control_orientation(
    endpoint: &ServeEndpoint,
    orientation: &str,
) -> Result<(), String> {
    let (status, _) = http_request_raw(
        endpoint,
        "POST",
        "/control/orientation",
        orientation.as_bytes(),
    )?;
    if status == 200 {
        Ok(())
    } else {
        Err(format!("POST /control/orientation returned HTTP {status}"))
    }
}

/// Request `GET /clipboard` on `xsim-serve`.
///
/// # Errors
/// Returns an error string on transport error, non-200 HTTP status, or non-UTF-8 body.
pub fn request_get_clipboard(endpoint: &ServeEndpoint) -> Result<String, String> {
    let (status, body) = http_request_raw(endpoint, "GET", "/clipboard", &[])?;
    if status != 200 {
        return Err(format!("GET /clipboard returned HTTP {status}"));
    }
    String::from_utf8(body).map_err(|e| format!("clipboard response not UTF-8: {e}"))
}

/// Request `POST /clipboard` on `xsim-serve`.
///
/// # Errors
/// Returns an error string on transport error or non-200 HTTP status.
pub fn request_post_clipboard(endpoint: &ServeEndpoint, text: &str) -> Result<(), String> {
    let (status, _) = http_request_raw(endpoint, "POST", "/clipboard", text.as_bytes())?;
    if status == 200 {
        Ok(())
    } else {
        Err(format!("POST /clipboard returned HTTP {status}"))
    }
}

/// Fetch `GET /screenshot.png` bytes from `xsim-serve`.
///
/// # Errors
/// Returns an error string on transport error or non-200 HTTP status.
pub fn request_screenshot_png(endpoint: &ServeEndpoint) -> Result<Vec<u8>, String> {
    let (status, body) = http_request_raw(endpoint, "GET", "/screenshot.png", &[])?;
    if status == 200 {
        Ok(body)
    } else {
        Err(format!("GET /screenshot.png returned HTTP {status}"))
    }
}

fn http_request_raw(
    endpoint: &ServeEndpoint,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), String> {
    let header = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut raw = Vec::new();
    match endpoint {
        ServeEndpoint::Unix(sock) => {
            let mut stream = UnixStream::connect(sock).map_err(|e| e.to_string())?;
            configure_and_exchange(&mut stream, header.as_bytes(), body, &mut raw)?;
        }
        ServeEndpoint::Tcp(addr) => {
            let mut stream =
                TcpStream::connect_timeout(addr, IO_TIMEOUT).map_err(|e| e.to_string())?;
            configure_and_exchange(&mut stream, header.as_bytes(), body, &mut raw)?;
        }
    }
    parse_http_response(&raw)
}

fn configure_and_exchange<S: Read + Write>(
    stream: &mut S,
    header: &[u8],
    body: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), String> {
    stream.write_all(header).map_err(|e| e.to_string())?;
    if !body.is_empty() {
        stream.write_all(body).map_err(|e| e.to_string())?;
    }
    stream.flush().map_err(|e| e.to_string())?;
    stream.read_to_end(out).map_err(|e| e.to_string())?;
    Ok(())
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response".to_owned())?;
    let head = std::str::from_utf8(raw.get(..split).unwrap_or_default())
        .map_err(|_| "invalid HTTP headers".to_owned())?;
    let first_line = head
        .lines()
        .next()
        .ok_or_else(|| "missing HTTP status line".to_owned())?;
    let code = first_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("unparseable HTTP status `{first_line}`"))?;
    let body = raw.get(split + 4..).unwrap_or_default().to_vec();
    Ok((code, body))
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

/// Map a `winit` physical key event to USB HID Usage Page `0x07`.
#[must_use]
pub const fn map_winit_key(key: PhysicalKey, pressed: bool) -> Option<InputEvent> {
    let PhysicalKey::Code(code) = key else {
        return None;
    };
    let Some(usage) = keycode_to_hid_usage(code) else {
        return None;
    };
    Some(InputEvent::KeyPress {
        hid_usage: usage,
        pressed,
    })
}

const fn keycode_to_hid_usage(code: KeyCode) -> Option<u16> {
    if let Some(alpha) = hid_alpha_digit(code) {
        return Some(alpha);
    }
    if let Some(punct) = hid_punct_nav(code) {
        return Some(punct);
    }
    hid_fn_mod(code)
}

const fn hid_alpha_digit(code: KeyCode) -> Option<u16> {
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
        _ => None,
    }
}

const fn hid_punct_nav(code: KeyCode) -> Option<u16> {
    match code {
        KeyCode::Enter => Some(0x28),
        KeyCode::Escape => Some(0x29),
        KeyCode::Backspace => Some(0x2A),
        KeyCode::Tab => Some(0x2B),
        KeyCode::Space => Some(0x2C),
        KeyCode::Minus => Some(0x2D),
        KeyCode::Equal => Some(0x2E),
        KeyCode::BracketLeft => Some(0x2F),
        KeyCode::BracketRight => Some(0x30),
        KeyCode::Backslash => Some(0x31),
        KeyCode::Semicolon => Some(0x33),
        KeyCode::Quote => Some(0x34),
        KeyCode::Backquote => Some(0x35),
        KeyCode::Comma => Some(0x36),
        KeyCode::Period => Some(0x37),
        KeyCode::Slash => Some(0x38),
        KeyCode::CapsLock => Some(0x39),
        KeyCode::Insert => Some(0x49),
        KeyCode::Home => Some(0x4A),
        KeyCode::PageUp => Some(0x4B),
        KeyCode::Delete => Some(0x4C),
        KeyCode::End => Some(0x4D),
        KeyCode::PageDown => Some(0x4E),
        KeyCode::ArrowRight => Some(0x4F),
        KeyCode::ArrowLeft => Some(0x50),
        KeyCode::ArrowDown => Some(0x51),
        KeyCode::ArrowUp => Some(0x52),
        _ => None,
    }
}

const fn hid_fn_mod(code: KeyCode) -> Option<u16> {
    match code {
        KeyCode::F1 => Some(0x3A),
        KeyCode::F2 => Some(0x3B),
        KeyCode::F3 => Some(0x3C),
        KeyCode::F4 => Some(0x3D),
        KeyCode::F5 => Some(0x3E),
        KeyCode::F6 => Some(0x3F),
        KeyCode::F7 => Some(0x40),
        KeyCode::F8 => Some(0x41),
        KeyCode::F9 => Some(0x42),
        KeyCode::F10 => Some(0x43),
        KeyCode::F11 => Some(0x44),
        KeyCode::F12 => Some(0x45),
        KeyCode::ControlLeft => Some(0xE0),
        KeyCode::ShiftLeft => Some(0xE1),
        KeyCode::AltLeft => Some(0xE2),
        KeyCode::SuperLeft => Some(0xE3),
        KeyCode::ControlRight => Some(0xE4),
        KeyCode::ShiftRight => Some(0xE5),
        KeyCode::AltRight => Some(0xE6),
        KeyCode::SuperRight => Some(0xE7),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use xsim_serve::config::{AudioBackendKind, LogVerbosity, ServeConfig};
    use xsim_serve::server::ServeHandle;

    use super::*;

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        PathBuf::from(format!("/tmp/xsim-viewer-in-{tag}-{nanos}"))
    }

    #[test]
    fn maps_full_hid_usage_table_and_modifiers() {
        assert_eq!(
            map_winit_key(PhysicalKey::Code(KeyCode::Escape), true),
            Some(InputEvent::KeyPress {
                hid_usage: 0x29,
                pressed: true
            })
        );
        assert_eq!(
            map_winit_key(PhysicalKey::Code(KeyCode::Home), true),
            Some(InputEvent::KeyPress {
                hid_usage: 0x4A,
                pressed: true
            })
        );
        assert_eq!(
            map_winit_key(PhysicalKey::Code(KeyCode::ControlLeft), true),
            Some(InputEvent::KeyPress {
                hid_usage: 0xE0,
                pressed: true
            })
        );
        assert_eq!(
            map_winit_key(PhysicalKey::Code(KeyCode::F12), false),
            Some(InputEvent::KeyPress {
                hid_usage: 0x45,
                pressed: false
            })
        );
        assert_eq!(
            map_winit_key(PhysicalKey::Code(KeyCode::Slash), true),
            Some(InputEvent::KeyPress {
                hid_usage: 0x38,
                pressed: true
            })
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
            audio_socket: None,
            audio_backend: AudioBackendKind::Auto,
            control: None,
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
