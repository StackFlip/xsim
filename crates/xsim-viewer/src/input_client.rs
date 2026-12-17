//! Non-blocking HTTP `POST /input` client forwarding touch and HID keys to `xsim-serve`.

use std::io::{self, Cursor, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use winit::keyboard::{KeyCode, PhysicalKey};
use xsim_serve::InputEvent;

const IO_TIMEOUT: Duration = Duration::from_secs(2);
const CHANNEL_CAPACITY: usize = 256;
/// Includes headers and accommodates a full-resolution PNG screenshot.
const MAX_HTTP_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;

#[derive(PartialEq, Eq)]
enum Release {
    Touch,
    Finger(u8),
    Key(u16),
    Button(xsim_serve::HardwareButton),
}

fn release(event: InputEvent) -> Option<Release> {
    match event {
        InputEvent::TouchUp { .. } => Some(Release::Touch),
        InputEvent::FingerTouchUp { finger, .. } => Some(Release::Finger(finger)),
        InputEvent::KeyPress {
            hid_usage,
            pressed: false,
        } => Some(Release::Key(hid_usage)),
        InputEvent::HardwareButton {
            button,
            pressed: false,
        } => Some(Release::Button(button)),
        _ => None,
    }
}

fn is_motion(event: InputEvent) -> bool {
    matches!(
        event,
        InputEvent::TouchMove { .. }
            | InputEvent::FingerTouchMove { .. }
            | InputEvent::ScrollDelta { .. }
    )
}

/// Endpoint selection matching `xsim serve` listeners (`AF_UNIX` or `TCP`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeEndpoint {
    Unix(PathBuf),
    Tcp(SocketAddr),
}

/// Asynchronous input forwarder that never stalls the `winit` / `Vulkan` UI thread.
#[derive(Debug)]
pub struct ServeInputClient {
    tx: Option<SyncSender<()>>,
    pending: Arc<Mutex<Vec<InputEvent>>>,
    sent_count: Arc<AtomicU64>,
    failed_count: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl ServeInputClient {
    /// Spawn a background worker posting 6-byte binary [`InputEvent`] packets to `POST /input`.
    #[must_use]
    pub fn spawn(endpoint: ServeEndpoint) -> Self {
        let (tx, rx) = mpsc::sync_channel(1);
        let pending = Arc::new(Mutex::new(Vec::with_capacity(CHANNEL_CAPACITY)));
        let queued = Arc::clone(&pending);
        let sent_count = Arc::new(AtomicU64::new(0));
        let failed_count = Arc::new(AtomicU64::new(0));
        let sent_c = Arc::clone(&sent_count);
        let failed_c = Arc::clone(&failed_count);
        let worker =
            thread::spawn(move || worker_loop(&endpoint, &rx, &queued, &sent_c, &failed_c));
        Self {
            tx: Some(tx),
            pending,
            sent_count,
            failed_count,
            worker: Some(worker),
        }
    }

    /// Queue an input event for delivery without blocking the caller.
    pub fn send(&self, event: InputEvent) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if pending.len() >= CHANNEL_CAPACITY {
            let Some(edge) = release(event) else {
                self.failed_count.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let evict = pending
                .iter()
                .copied()
                .position(is_motion)
                .or_else(|| pending.iter().position(|queued| release(*queued).is_none()));
            if let Some(index) = evict {
                pending.remove(index);
                self.failed_count.fetch_add(1, Ordering::Relaxed);
            } else if let Some(previous) = pending
                .iter_mut()
                .find(|queued| release(**queued).as_ref() == Some(&edge))
            {
                // Only releases remain, so there is no intervening press to preserve.
                *previous = event;
                return;
            }
            // Beyond the normal budget only a distinct key, finger or button can add an edge.
        }
        // The worker takes the entire batch under this lock. Only the first event wakes it.
        if pending.is_empty() && self.tx.as_ref().is_none_or(|tx| tx.try_send(()).is_err()) {
            self.failed_count.fetch_add(1, Ordering::Relaxed);
            return;
        }
        pending.push(event);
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

    #[cfg(test)]
    fn shutdown_and_counts(mut self) -> (u64, u64) {
        self.tx.take();
        if let Some(handle) = self.worker.take() {
            drop(handle.join());
        }
        (
            self.sent_count.load(Ordering::Relaxed),
            self.failed_count.load(Ordering::Relaxed),
        )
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
    rx: &Receiver<()>,
    pending: &Mutex<Vec<InputEvent>>,
    sent: &AtomicU64,
    failed: &AtomicU64,
) {
    let mut conn: Option<KeepAliveStream> = None;
    let mut batch = Vec::with_capacity(CHANNEL_CAPACITY);
    while rx.recv().is_ok() {
        {
            let mut queued = pending.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::swap(&mut batch, &mut queued);
        }
        coalesce_moves(&mut batch);
        for ev in batch.drain(..) {
            if post_input_keep_alive(endpoint, &mut conn, ev).is_ok() {
                sent.fetch_add(1, Ordering::Relaxed);
            } else {
                failed.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Coalesce consecutive move events queued during a stall while keeping edges intact.
fn coalesce_moves(batch: &mut Vec<InputEvent>) {
    batch.dedup_by(|next, previous| {
        let same = match (*next, *previous) {
            (InputEvent::TouchMove { .. }, InputEvent::TouchMove { .. }) => true,
            (
                InputEvent::FingerTouchMove { finger: a, .. },
                InputEvent::FingerTouchMove { finger: b, .. },
            ) => a == b,
            _ => false,
        };
        if same {
            *previous = *next;
        }
        same
    });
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

/// Request a software keyboard action and return the server's JSON response.
///
/// # Errors
/// Returns an error on transport failure, non-200 HTTP status, or a non-UTF-8 body.
pub fn request_control_keyboard(endpoint: &ServeEndpoint, mode: &str) -> Result<String, String> {
    let (status, body) = http_request_raw(endpoint, "POST", "/control/keyboard", mode.as_bytes())?;
    if status != 200 {
        return Err(format!("POST /control/keyboard returned HTTP {status}"));
    }
    String::from_utf8(body).map_err(|e| format!("keyboard response not UTF-8: {e}"))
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
    let mut stream = KeepAliveStream::connect(endpoint)?;
    configure_and_exchange(&mut stream, header.as_bytes(), body, &mut raw)?;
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
    let received = stream
        .take(MAX_HTTP_RESPONSE_BYTES + 1)
        .read_to_end(out)
        .map_err(|e| format!("read HTTP response failed: {e}"))?;
    if u64::try_from(received).unwrap_or(u64::MAX) > MAX_HTTP_RESPONSE_BYTES {
        return Err(format!(
            "HTTP response exceeds {MAX_HTTP_RESPONSE_BYTES} bytes"
        ));
    }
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

enum KeepAliveStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl KeepAliveStream {
    fn connect(endpoint: &ServeEndpoint) -> Result<Self, String> {
        match endpoint {
            ServeEndpoint::Unix(path) => {
                let stream = UnixStream::connect(path).map_err(|e| e.to_string())?;
                stream
                    .set_read_timeout(Some(IO_TIMEOUT))
                    .map_err(|e| e.to_string())?;
                stream
                    .set_write_timeout(Some(IO_TIMEOUT))
                    .map_err(|e| e.to_string())?;
                Ok(Self::Unix(stream))
            }
            ServeEndpoint::Tcp(addr) => {
                let stream =
                    TcpStream::connect_timeout(addr, IO_TIMEOUT).map_err(|e| e.to_string())?;
                stream.set_nodelay(true).map_err(|e| e.to_string())?;
                stream
                    .set_read_timeout(Some(IO_TIMEOUT))
                    .map_err(|e| e.to_string())?;
                stream
                    .set_write_timeout(Some(IO_TIMEOUT))
                    .map_err(|e| e.to_string())?;
                Ok(Self::Tcp(stream))
            }
        }
    }
}

impl Read for KeepAliveStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.read(buf),
            Self::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for KeepAliveStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(s) => s.write(buf),
            Self::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(s) => s.flush(),
            Self::Tcp(s) => s.flush(),
        }
    }
}

fn post_input_keep_alive(
    endpoint: &ServeEndpoint,
    conn: &mut Option<KeepAliveStream>,
    ev: InputEvent,
) -> Result<(), String> {
    let payload = ev.encode().map_err(|err| format!("encode error: {err}"))?;
    let mut req_buf = [0_u8; 192];
    let req_len = encode_keep_alive_input_req(&payload, &mut req_buf)?;
    let req_bytes = req_buf
        .get(..req_len)
        .ok_or_else(|| "encoded request bounds error".to_owned())?;

    for _attempt in 0..2 {
        let was_reused = conn.is_some();
        if conn.is_none() {
            *conn = Some(KeepAliveStream::connect(endpoint)?);
        }
        let Some(stream) = conn.as_mut() else {
            return Err("keep-alive stream unavailable".to_owned());
        };
        match exchange_keep_alive_input(stream, req_bytes) {
            Ok((200, should_close)) => {
                if should_close {
                    *conn = None;
                }
                return Ok(());
            }
            Ok((code, _)) => {
                *conn = None;
                return Err(format!("unexpected /input HTTP status: {code}"));
            }
            Err(err) => {
                *conn = None;
                if !was_reused {
                    return Err(err);
                }
            }
        }
    }
    Err("keep-alive /input retry exhausted".to_owned())
}

fn encode_keep_alive_input_req(payload: &[u8], out: &mut [u8; 192]) -> Result<usize, String> {
    let mut cursor = Cursor::new(out.as_mut_slice());
    write!(
        cursor,
        "POST /input HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        payload.len()
    )
    .map_err(|e| e.to_string())?;
    cursor.write_all(payload).map_err(|e| e.to_string())?;
    usize::try_from(cursor.position()).map_err(|e| e.to_string())
}

fn exchange_keep_alive_input(
    stream: &mut KeepAliveStream,
    req_bytes: &[u8],
) -> Result<(u16, bool), String> {
    stream.write_all(req_bytes).map_err(|e| e.to_string())?;
    let mut resp_buf = [0_u8; 512];
    let mut total = 0_usize;
    let head_end = loop {
        if let Some(end) = find_header_end(resp_buf.get(..total).unwrap_or_default()) {
            break end;
        }
        let dst = resp_buf
            .get_mut(total..)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "HTTP response headers exceeded 512 bytes".to_owned())?;
        let n = stream.read(dst).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("unexpected EOF before HTTP response headers".to_owned());
        }
        total += n;
    };
    let head_bytes = resp_buf.get(..head_end).unwrap_or_default();
    let (status, content_len, conn_close) = parse_keep_alive_headers(head_bytes)?;
    let already_read = total.saturating_sub(head_end + 4);
    let body_rem = content_len.unwrap_or(0).saturating_sub(already_read);
    if body_rem > 0 {
        drain_keep_alive_body(stream, body_rem)?;
    }
    Ok((status, conn_close || content_len.is_none()))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_keep_alive_headers(head_bytes: &[u8]) -> Result<(u16, Option<usize>, bool), String> {
    let head =
        std::str::from_utf8(head_bytes).map_err(|_| "invalid HTTP response headers".to_owned())?;
    let mut lines = head.split("\r\n");
    let first = lines
        .next()
        .ok_or_else(|| "missing HTTP status line".to_owned())?;
    let code = first
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("unparseable HTTP status `{first}`"))?;
    let mut content_len = None;
    let mut conn_close = false;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let trimmed = val.trim();
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_len = trimmed.parse::<usize>().ok();
            } else if name.trim().eq_ignore_ascii_case("connection")
                && trimmed.eq_ignore_ascii_case("close")
            {
                conn_close = true;
            }
        }
    }
    Ok((code, content_len, conn_close))
}

fn drain_keep_alive_body(stream: &mut KeepAliveStream, mut remaining: usize) -> Result<(), String> {
    let mut scratch = [0_u8; 128];
    while remaining > 0 {
        let want = remaining.min(scratch.len());
        let dst = scratch
            .get_mut(..want)
            .ok_or_else(|| "body scratch bounds error".to_owned())?;
        let n = stream.read(dst).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("unexpected EOF reading HTTP response body".to_owned());
        }
        remaining -= n;
    }
    Ok(())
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
    fn releases_displace_motion_and_preserve_order_when_full() {
        let (tx, rx) = mpsc::sync_channel(1);
        let client = ServeInputClient {
            tx: Some(tx),
            pending: Arc::default(),
            sent_count: Arc::default(),
            failed_count: Arc::default(),
            worker: None,
        };
        let down = InputEvent::TouchDown {
            x_norm_bp: 1,
            y_norm_bp: 1,
        };
        client.send(down);
        for x in 1..CHANNEL_CAPACITY {
            client.send(InputEvent::TouchMove {
                x_norm_bp: u16::try_from(x).unwrap(),
                y_norm_bp: 0,
            });
        }
        let releases = [
            InputEvent::TouchUp {
                x_norm_bp: 0,
                y_norm_bp: 0,
            },
            InputEvent::FingerTouchUp {
                finger: 1,
                x_norm_bp: 0,
                y_norm_bp: 0,
            },
            InputEvent::KeyPress {
                hid_usage: 4,
                pressed: false,
            },
        ];
        for release in releases {
            client.send(release);
        }
        rx.try_recv().unwrap();
        let mut batch = client.pending.lock().unwrap();
        assert_eq!(batch.len(), CHANNEL_CAPACITY);
        assert_eq!(client.failed_count(), 3);
        coalesce_moves(&mut batch);
        assert_eq!(batch[0], down);
        assert_eq!(
            batch[1],
            InputEvent::TouchMove {
                x_norm_bp: 255,
                y_norm_bp: 0
            }
        );
        assert_eq!(batch[2..], releases);
    }

    #[test]
    fn release_only_backlog_preserves_distinct_controls() {
        let (tx, rx) = mpsc::sync_channel(1);
        let client = ServeInputClient {
            tx: Some(tx),
            pending: Arc::default(),
            sent_count: Arc::default(),
            failed_count: Arc::default(),
            worker: None,
        };
        for hid_usage in 0..u16::try_from(CHANNEL_CAPACITY).unwrap() {
            client.send(InputEvent::KeyPress {
                hid_usage,
                pressed: false,
            });
        }
        for x_norm_bp in 0..10 {
            client.send(InputEvent::TouchUp {
                x_norm_bp,
                y_norm_bp: 0,
            });
        }
        rx.try_recv().unwrap();
        let batch = client.pending.lock().unwrap();
        assert_eq!(batch.len(), CHANNEL_CAPACITY + 1);
        assert_eq!(
            batch.last(),
            Some(&InputEvent::TouchUp {
                x_norm_bp: 9,
                y_norm_bp: 0
            })
        );
        assert_eq!(client.failed_count(), 0);
    }

    #[test]
    fn raw_http_rejects_oversized_response() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = ServeEndpoint::Tcp(listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            assert_keyboard_request(&socket, "get").unwrap();
            io::copy(
                &mut io::repeat(0).take(MAX_HTTP_RESPONSE_BYTES + 1),
                &mut socket,
            )
            .unwrap();
        });
        assert!(
            request_control_keyboard(&endpoint, "get")
                .unwrap_err()
                .contains("exceeds")
        );
        server.join().unwrap();
    }

    #[test]
    fn raw_http_times_out_on_stalled_peer() {
        let path = unique_tmp_dir("stalled");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let (done, wait) = mpsc::channel();
        let server = thread::spawn(move || {
            let (_socket, _) = listener.accept().unwrap();
            wait.recv_timeout(IO_TIMEOUT * 3).unwrap();
        });
        let error = request_get_clipboard(&ServeEndpoint::Unix(path.clone())).unwrap_err();
        done.send(()).unwrap();
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
        assert!(error.contains("read HTTP response failed"));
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
            prefetch_dyld_dir: None,
            http_listen: None,
            ffmpeg_bin: PathBuf::from("ffmpeg"),
            verbosity: LogVerbosity::Quiet,
            a11y_socket: None,
            audio_socket: None,
            webinspector_socket: None,
            mdns_socket: None,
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

    fn assert_keyboard_request(stream: &TcpStream, mode: &str) -> io::Result<()> {
        use std::io::{BufRead, BufReader};

        let mut reader = BufReader::new(stream);
        let mut headers = reader.by_ref().lines();
        assert_eq!(
            headers.next().transpose()?.as_deref(),
            Some("POST /control/keyboard HTTP/1.1")
        );
        let mut length = None;
        for line in headers {
            let line = line?;
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.parse::<usize>().ok();
            }
        }
        assert_eq!(length, Some(mode.len()));
        let mut body = vec![0; mode.len()];
        reader.read_exact(&mut body)?;
        assert_eq!(body, mode.as_bytes());
        Ok(())
    }

    #[test]
    fn keyboard_control_posts_mode_and_checks_http_status() -> Result<(), Box<dyn std::error::Error>>
    {
        const RESPONSE: &str = r#"{"ok":true,"keyboard":"shown"}"#;
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let endpoint = ServeEndpoint::Tcp(listener.local_addr()?);
        let server = thread::spawn(move || -> io::Result<()> {
            for (mode, status) in [("toggle", "200 OK"), ("get", "501 Not Implemented")] {
                let (mut stream, _) = listener.accept()?;
                stream.set_read_timeout(Some(IO_TIMEOUT))?;
                assert_keyboard_request(&stream, mode)?;
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{RESPONSE}",
                    RESPONSE.len()
                )?;
            }
            Ok(())
        });
        assert_eq!(request_control_keyboard(&endpoint, "toggle")?, RESPONSE);
        let error = request_control_keyboard(&endpoint, "get")
            .err()
            .ok_or("expected HTTP error")?;
        assert!(error.contains("501"));
        server.join().map_err(|_| "mock keyboard server failed")??;
        Ok(())
    }

    fn read_exact_mock_http_request(stream: &mut TcpStream) -> bool {
        let mut buf = [0_u8; 256];
        let mut total = 0_usize;
        let head_end = loop {
            if let Some(pos) = find_header_end(buf.get(..total).unwrap_or_default()) {
                break pos;
            }
            let Some(dst) = buf.get_mut(total..) else {
                return false;
            };
            match stream.read(dst) {
                Ok(0) | Err(_) => return false,
                Ok(n) => total += n,
            }
        };
        let have_body = total.saturating_sub(head_end + 4);
        let mut rem = [0_u8; 16];
        if have_body < 6 {
            let need = 6 - have_body;
            if stream
                .read_exact(rem.get_mut(..need).unwrap_or_default())
                .is_err()
            {
                return false;
            }
        }
        true
    }

    #[test]
    fn keep_alive_worker_reuses_connection_and_recovers_on_peer_close() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicU64::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            accepts_srv.fetch_add(1, Ordering::Relaxed);
            for _ in 0..2 {
                assert!(read_exact_mock_http_request(&mut s1));
                s1.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok",
                )
                .unwrap();
            }
            drop(s1);
            let (mut s2, _) = listener.accept().unwrap();
            accepts_srv.fetch_add(1, Ordering::Relaxed);
            assert!(read_exact_mock_http_request(&mut s2));
            s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });

        let client = ServeInputClient::spawn(ServeEndpoint::Tcp(addr));
        client.send(InputEvent::TouchDown {
            x_norm_bp: 1000,
            y_norm_bp: 2000,
        });
        client.send(InputEvent::TouchMove {
            x_norm_bp: 1500,
            y_norm_bp: 2500,
        });
        client.send(InputEvent::TouchUp {
            x_norm_bp: 1500,
            y_norm_bp: 2500,
        });
        assert_eq!(client.shutdown_and_counts(), (3, 0));
        server.join().unwrap();
        assert_eq!(accepts.load(Ordering::Relaxed), 2);
    }
}
