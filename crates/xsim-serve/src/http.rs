//! `HTTP/1.1` + `RFC 6455` WebSocket control, screenshot, `MJPEG`, and `AVCC H.264` handlers for `xsim-serve`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, ErrorKind, IoSlice, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::a11y::A11yHub;
use crate::audio::{AudioHealth, AudioServer, MAX_UPLOAD_BYTES};
use crate::auth::{
    AuthDecision, ServeOptions, authorize_request, handle_oauth_token_request, now_unix_secs,
    parse_stream_fps, percent_decode,
};
use crate::codec_ffi::H264BackendKind;
use crate::config::SimctlControlConfig;
use crate::encode::{FramePacer, H264StreamEncoder, encode_bgra_to_jpeg_into_view};
use crate::frame_store::{
    DisplayOrientation, FrameStore, FrameView, ScreenshotError, ShmFrameReader,
};
use crate::hub::{HUB_HTML, SelfHubDescriptor, discover_fleet_devices};
use crate::input::InputForwarder;
use crate::mcp::{McpDispatchCtx, handle_mcp_http};
use crate::net_proxy::NetProxyHub;
use crate::opus_ogg::{OggOpusStreamer, opus_available};
use crate::web_inspector::{WebInspectorHub, WebTextError};
use crate::websocket::{
    WsOpcode, compute_ws_accept, read_ws_frame, write_ws_frame, write_ws_header,
};
use crate::{FRAME_HEADER_LEN, FrameHeader, InputEvent, MAX_COORD_BASIS_POINTS, VideoCodec};

const MAX_HEADER_LINES: usize = 64;
const MAX_LINE_BYTES: usize = 8192;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const WAIT_TICK: Duration = Duration::from_millis(250);

/// Bidirectional byte stream abstraction unifying `TCP` and `AF_UNIX` listeners.
pub trait BidirStream: Read + Write + Send + AsRawFd + std::fmt::Debug + 'static {
    /// Request early video backpressure where supported. Local streams
    /// already block on their Unix socket queue.
    fn limit_unsent_video(&self) {}

    /// Interrupt pending reads and writes during server shutdown.
    fn cancel(&self);

    /// Clone the underlying OS stream handle for split reader/writer WebSocket threads.
    ///
    /// # Errors
    /// Returns an `io::Error` if duplicating the descriptor fails.
    fn try_clone_box(&self) -> io::Result<Box<dyn BidirStream>>;

    /// Configure the stream's read timeout.
    ///
    /// # Errors
    /// Returns an `io::Error` if configuring the socket timeout fails.
    fn set_read_timeout_opt(&self, dur: Option<Duration>) -> io::Result<()>;

    /// Configure the stream's write timeout.
    ///
    /// # Errors
    /// Returns an `io::Error` if configuring the socket timeout fails.
    fn set_write_timeout_opt(&self, dur: Option<Duration>) -> io::Result<()>;
}

impl BidirStream for TcpStream {
    fn limit_unsent_video(&self) {
        // This is a latency optimization. A restricted socket can still stream.
        if let Err(error) = crate::codec_ffi::limit_unsent_video(self) {
            drop(writeln!(
                io::stderr(),
                "xsim-serve: TCP_NOTSENT_LOWAT unavailable: {error}"
            ));
        }
    }

    fn cancel(&self) {
        drop(self.shutdown(Shutdown::Both));
    }

    fn try_clone_box(&self) -> io::Result<Box<dyn BidirStream>> {
        Ok(Box::new(self.try_clone()?))
    }

    fn set_read_timeout_opt(&self, dur: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(dur)
    }

    fn set_write_timeout_opt(&self, dur: Option<Duration>) -> io::Result<()> {
        self.set_write_timeout(dur)
    }
}

impl BidirStream for UnixStream {
    fn cancel(&self) {
        drop(self.shutdown(Shutdown::Both));
    }

    fn try_clone_box(&self) -> io::Result<Box<dyn BidirStream>> {
        Ok(Box::new(self.try_clone()?))
    }

    fn set_read_timeout_opt(&self, dur: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(dur)
    }

    fn set_write_timeout_opt(&self, dur: Option<Duration>) -> io::Result<()> {
        self.set_write_timeout(dur)
    }
}

const MAX_HTTP_SESSIONS: usize = 64;
const MAX_VIDEO_SESSIONS: usize = 8;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
// Allow one outstanding simctl app operation plus request I/O to finish.
const DRAIN_TIMEOUT: Duration = SIMCTL_APP_OP_TIMEOUT.saturating_add(REQUEST_TIMEOUT);
const REJECTION_TIMEOUT: Duration = Duration::from_millis(10);
const KEEP_ALIVE_IDLE: Duration = Duration::from_secs(15);

/// Shared across TCP and Unix listeners. Each entry owns a duplicate socket
/// for shutdown, never a lock held across request handling.
#[derive(Debug, Default)]
pub(crate) struct Sessions {
    sockets: Mutex<BTreeMap<RawFd, Box<dyn BidirStream>>>,
    drained: Condvar,
    videos: AtomicUsize,
    last_h264_backend: AtomicU8,
}

#[derive(Debug, PartialEq, Eq)]
enum RegistrationError {
    Unavailable,
    Saturated,
}

struct ConnectionPermit {
    sessions: Arc<Sessions>,
    fd: RawFd,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut sockets = self
            .sessions
            .sockets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        sockets.remove(&self.fd);
        if sockets.is_empty() {
            self.sessions.drained.notify_all();
        }
    }
}

struct VideoPermit<'a>(&'a AtomicUsize);

impl Drop for VideoPermit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Sessions {
    // Zero is reserved for servers that have not encoded an H.264 packet yet.
    const NVENC: u8 = 1;
    const VAAPI: u8 = 2;
    const OPENH264: u8 = 3;

    pub(crate) fn active_video_streams(&self) -> usize {
        self.videos.load(Ordering::Relaxed)
    }

    fn record_h264_backend(&self, kind: H264BackendKind) {
        let tag = match kind {
            H264BackendKind::Nvenc => Self::NVENC,
            H264BackendKind::Vaapi => Self::VAAPI,
            H264BackendKind::Openh264 => Self::OPENH264,
        };
        self.last_h264_backend.store(tag, Ordering::Relaxed);
    }

    fn last_h264_backend(&self) -> Option<&'static str> {
        match self.last_h264_backend.load(Ordering::Relaxed) {
            Self::NVENC => Some(H264BackendKind::Nvenc.as_str()),
            Self::VAAPI => Some(H264BackendKind::Vaapi.as_str()),
            Self::OPENH264 => Some(H264BackendKind::Openh264.as_str()),
            _ => None,
        }
    }

    fn register(
        self: &Arc<Self>,
        stream: &dyn BidirStream,
        shutdown: &AtomicBool,
    ) -> Result<ConnectionPermit, RegistrationError> {
        let mut sockets = self.sockets.lock().unwrap_or_else(PoisonError::into_inner);
        if shutdown.load(Ordering::Acquire) {
            return Err(RegistrationError::Unavailable);
        }
        if sockets.len() >= MAX_HTTP_SESSIONS {
            return Err(RegistrationError::Saturated);
        }
        let socket = stream
            .try_clone_box()
            .map_err(|_| RegistrationError::Unavailable)?;
        let fd = socket.as_raw_fd();
        sockets.insert(fd, socket);
        Ok(ConnectionPermit {
            sessions: Arc::clone(self),
            fd,
        })
    }

    fn video(&self) -> Option<VideoPermit<'_>> {
        self.videos
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_VIDEO_SESSIONS).then_some(count + 1)
            })
            .ok()
            .map(|_| VideoPermit(&self.videos))
    }

    pub(crate) fn cancel(&self) {
        let sockets = self.sockets.lock().unwrap_or_else(PoisonError::into_inner);
        for socket in sockets.values() {
            socket.cancel();
        }
    }

    pub(crate) fn wait_drained(&self) {
        self.wait_drained_for(DRAIN_TIMEOUT);
    }

    fn wait_drained_for(&self, timeout: Duration) {
        let sockets = self.sockets.lock().unwrap_or_else(PoisonError::into_inner);
        let (sockets, _) = self
            .drained
            .wait_timeout_while(sockets, timeout, |s| !s.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
        let count = sockets.len();
        let videos = self.active_video_streams();
        drop(sockets);
        if count > 0 {
            drop(writeln!(
                io::stderr(),
                "xsim-serve shutdown timed out after {timeout:?} with {count} active sessions ({videos} video)"
            ));
        }
    }
}

/// Shared service state passed to each accepted HTTP/WebSocket connection worker.
#[derive(Debug, Clone)]
pub struct ServeCtx {
    pub(crate) sessions: Arc<Sessions>,
    pub store: Arc<FrameStore>,
    pub input: Arc<InputForwarder>,
    pub a11y: Option<Arc<A11yHub>>,
    pub audio: Option<Arc<AudioServer>>,
    pub webinspector: Option<Arc<WebInspectorHub>>,
    pub net_proxy: Option<Arc<NetProxyHub>>,
    pub shutdown: Arc<AtomicBool>,
    pub ffmpeg_bin: Arc<Path>,
    pub control: Option<SimctlControlConfig>,
    pub options: ServeOptions,
    pub http_addr: Option<SocketAddr>,
}

fn configure_tcp_stream(stream: &TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    // Headers and bodies are separate writes. Waiting for the header ACK can
    // delay a small keep-alive response by the peer's delayed ACK timer.
    stream.set_nodelay(true)
}

/// Accept `TCP` HTTP/WebSocket clients until `shutdown`.
pub fn run_tcp_accept_loop(listener: &TcpListener, ctx: &ServeCtx) {
    while !ctx.shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if ctx.shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let Err(err) = configure_tcp_stream(&stream) {
                    drop(writeln!(io::stderr(), "xsim-serve TCP setup failed: {err}"));
                    continue;
                }
                spawn_connection(Box::new(stream), ctx);
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(_) => break,
        }
    }
}

/// Accept `AF_UNIX` HTTP/WebSocket clients on `serve.sock` until `shutdown`.
pub fn run_unix_accept_loop(listener: &UnixListener, ctx: &ServeCtx) {
    while !ctx.shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if ctx.shutdown.load(Ordering::Acquire) {
                    break;
                }
                if stream.set_nonblocking(false).is_ok() {
                    spawn_connection(Box::new(stream), ctx);
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(_) => break,
        }
    }
}

fn reject_saturated(mut stream: Box<dyn BidirStream>) {
    // Bound work on the listener thread even if the peer never sends a request.
    if stream
        .set_write_timeout_opt(Some(REJECTION_TIMEOUT))
        .is_err()
    {
        return;
    }
    write_json_status(
        &mut *stream,
        "503 Service Unavailable",
        &ErrorResp {
            error: "too_many_sessions",
        },
    );
    // Consume even fragmented request headers so closing TCP does not reset
    // a normal GET. The deadline applies across all reads.
    let mut reader = BufReader::new(RequestReader {
        stream,
        deadline: Some(Instant::now() + REJECTION_TIMEOUT),
    });
    for _ in 0..=MAX_HEADER_LINES {
        match read_http_line(&mut reader) {
            Ok(line) if !line.trim().is_empty() => {}
            _ => break,
        }
    }
}

fn spawn_connection(stream: Box<dyn BidirStream>, ctx: &ServeCtx) {
    let permit = match ctx.sessions.register(&*stream, &ctx.shutdown) {
        Ok(permit) => permit,
        Err(RegistrationError::Saturated) => return reject_saturated(stream),
        Err(RegistrationError::Unavailable) => return,
    };
    let ctx = ctx.clone();
    // A failed spawn drops the closure and returns its permit.
    drop(thread::Builder::new().spawn(move || {
        let _permit = permit;
        serve_stream(stream, &ctx);
    }));
}

/// One parsed `HTTP/1.1` request.
#[derive(Debug)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: String,
    /// Header names are in lower case.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Serialize)]
struct ForwardedResp {
    forwarded: u64,
}

#[derive(Debug, Serialize)]
struct ShutdownResp {
    shutting_down: bool,
}

#[derive(Debug, Serialize)]
struct ErrorResp<'a> {
    error: &'a str,
}

#[derive(Debug, Serialize)]
struct OkResp {
    ok: bool,
}

struct HttpResponder<'a> {
    writer: &'a mut dyn Write,
    keep_alive: bool,
}

impl HttpResponder<'_> {
    fn json_ok<T: Serialize>(&mut self, body: &T) -> bool {
        self.json_status("200 OK", body)
    }

    fn json_status<T: Serialize>(&mut self, status: &str, body: &T) -> bool {
        let json = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
        self.bytes(status, "application/json", &json)
    }

    fn control_err(&mut self, (status, err): (&'static str, &'static str)) -> bool {
        self.json_status(status, &ErrorResp { error: err })
    }

    fn bytes(&mut self, status: &str, content_type: &str, body: &[u8]) -> bool {
        write_http_bytes_mode(self.writer, status, content_type, body, self.keep_alive)
    }
}

/// Reads a request with one deadline for all of it, so that a slow peer cannot stretch it.
#[derive(Debug)]
pub struct RequestReader {
    pub stream: Box<dyn BidirStream>,
    pub deadline: Option<Instant>,
}

impl Read for RequestReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            self.stream.set_read_timeout_opt(Some(remaining))?;
        }
        self.stream.read(buf)
    }
}

fn serve_stream(stream: Box<dyn BidirStream>, ctx: &ServeCtx) {
    if stream.set_write_timeout_opt(Some(REQUEST_TIMEOUT)).is_err() {
        return;
    }
    let Ok(mut writer) = stream.try_clone_box() else {
        return;
    };
    let mut reader = BufReader::new(RequestReader {
        stream,
        deadline: None,
    });
    while !ctx.shutdown.load(Ordering::Acquire) {
        reader.get_mut().deadline = Some(Instant::now() + REQUEST_TIMEOUT);
        let req = match parse_http_request(&mut reader) {
            Ok(Some(req)) => req,
            Err(err) if err.kind() == ErrorKind::FileTooLarge => {
                write_json_status(
                    &mut *writer,
                    "413 Payload Too Large",
                    &ErrorResp {
                        error: "body_too_large",
                    },
                );
                return;
            }
            Err(err) if err.kind() == ErrorKind::InvalidData => {
                write_json_status(
                    &mut *writer,
                    "400 Bad Request",
                    &ErrorResp {
                        error: "invalid_request",
                    },
                );
                return;
            }
            _ => return,
        };
        if !check_request_auth(&mut *writer, &req, ctx, wants_keep_alive(&req)) {
            return;
        }
        let _video = if is_video_request(&req) {
            let Some(permit) = ctx.sessions.video() else {
                write_json_status(
                    &mut *writer,
                    "503 Service Unavailable",
                    &ErrorResp {
                        error: "video_session_limit",
                    },
                );
                return;
            };
            Some(permit)
        } else {
            None
        };
        if req.method == "GET" && req.path == "/ws" {
            reader.get_mut().deadline = None;
            handle_websocket(reader, writer, &req, ctx);
            return;
        }
        let keep_alive = wants_keep_alive(&req);
        if !dispatch_non_ws_request(&mut *writer, &req, ctx, keep_alive) || !keep_alive {
            return;
        }
        reader.get_mut().deadline = Some(Instant::now() + KEEP_ALIVE_IDLE);
        if !matches!(reader.fill_buf(), Ok(bytes) if !bytes.is_empty()) {
            return;
        }
    }
}

fn check_request_auth(
    writer: &mut dyn Write,
    req: &HttpRequest,
    ctx: &ServeCtx,
    keep_alive: bool,
) -> bool {
    let qtok = query_param(&req.query, "token").map(percent_decode);
    // Mic injection and network active-flag syncing mutate device state under the control scope.
    let auth_path = if req.method == "POST" && req.path.starts_with("/audio/mic/") {
        "/control/mic"
    } else if req.method == "POST" && req.path == "/net/sync" {
        "/control/net"
    } else {
        &req.path
    };
    match authorize_request(
        &ctx.options.auth,
        &req.method,
        auth_path,
        &req.headers,
        qtok.as_deref(),
        now_unix_secs(),
    ) {
        AuthDecision::Allow(_) => true,
        AuthDecision::Unauthorized(detail) => {
            let body = serde_json::json!({ "error": "unauthorized", "detail": detail }).to_string();
            let conn = if keep_alive { "keep-alive" } else { "close" };
            let hdr = format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"xsim-serve\"\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
                body.len()
            );
            let _ok = writer.write_all(hdr.as_bytes()).is_ok()
                && writer.write_all(body.as_bytes()).is_ok()
                && writer.flush().is_ok();
            false
        }
        AuthDecision::Forbidden(detail) => {
            let body = serde_json::json!({ "error": "forbidden", "detail": detail }).to_string();
            let _ok = write_http_bytes_mode(
                writer,
                "403 Forbidden",
                "application/json",
                body.as_bytes(),
                keep_alive,
            );
            false
        }
    }
}

fn is_video_request(req: &HttpRequest) -> bool {
    req.method == "GET"
        && (matches!(req.path.as_str(), "/stream.mjpeg" | "/stream.xsf0")
            || (req.path == "/ws" && query_param(&req.query, "video").is_some()))
}

fn wants_keep_alive(req: &HttpRequest) -> bool {
    let closes_stream = matches!(
        (req.method.as_str(), req.path.as_str()),
        (
            "GET",
            "/audio.pcm" | "/audio.opus" | "/stream.mjpeg" | "/stream.xsf0" | "/ws"
        ) | ("POST", "/shutdown")
    );
    if closes_stream {
        return false;
    }
    req.headers.get("connection").is_some_and(|val| {
        val.split(',')
            .any(|tok| tok.trim().eq_ignore_ascii_case("keep-alive"))
    })
}

fn dispatch_non_ws_request(
    writer: &mut dyn BidirStream,
    req: &HttpRequest,
    ctx: &ServeCtx,
    keep_alive: bool,
) -> bool {
    let mut resp = HttpResponder { writer, keep_alive };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/" | "/hub") => {
            let html = if ctx.options.auth.watch_only {
                include_str!("viewer.html")
            } else {
                HUB_HTML
            };
            resp.bytes("200 OK", "text/html; charset=utf-8", html.as_bytes())
        }
        ("GET", "/devices") => {
            let list =
                discover_fleet_devices(ctx.options.state_dir.as_deref(), &self_hub_desc(ctx));
            resp.json_ok(&list)
        }
        ("GET", "/displays") => resp.json_ok(&ctx.store.displays()),
        ("GET", "/a11y/snapshot" | "/ax") => handle_a11y(&mut resp, ctx),
        ("GET", "/health") => handle_health(&mut resp, req, ctx),
        ("POST", "/audio/mic/pcm" | "/audio/mic/tone" | "/audio/mic/clear") => {
            handle_mic(&mut resp, req, ctx)
        }
        ("POST", "/net/evaluate") => handle_net_evaluate(&mut resp, &req.body, ctx),
        ("POST", "/net/record") => handle_net_record(&mut resp, &req.body, ctx),
        ("POST", "/net/sync") => handle_net_sync(&mut resp, ctx),
        ("GET", "/audio.pcm") => {
            handle_audio_pcm_stream(writer, ctx);
            false
        }
        ("GET", "/audio.opus") => {
            handle_audio_opus_stream(writer, ctx);
            false
        }
        ("GET", "/screenshot.png") => handle_screenshot(&mut resp, req, ctx),
        ("GET", "/stream.mjpeg") => {
            handle_mjpeg_stream(writer, req, ctx);
            false
        }
        ("GET", "/stream.xsf0") => {
            handle_xsf0_stream(writer, req, ctx);
            false
        }
        ("POST", "/oauth/token") => handle_oauth_token(&mut resp, req, ctx),
        ("POST", "/mcp") => handle_mcp_route(&mut resp, req, ctx),
        ("POST", "/input") => handle_post_input(&mut resp, &req.body, ctx),
        ("GET", "/foreground") => handle_foreground(&mut resp, ctx),
        ("POST", "/control/keyframe") => {
            ctx.store.request_keyframe();
            resp.json_ok(&OkResp { ok: true })
        }
        ("POST", "/control/shake") => handle_control_shake(&mut resp, ctx),
        ("POST", "/control/orientation") => handle_control_orientation(&mut resp, req, ctx),
        ("POST", "/control/keyboard") => handle_control_keyboard(&mut resp, &req.body, ctx),
        ("POST", "/control/app/launch") => handle_control_app_launch(&mut resp, &req.body, ctx),
        ("POST", "/control/app/terminate") => {
            handle_control_app_terminate(&mut resp, &req.body, ctx)
        }
        ("GET", "/clipboard") => handle_get_clipboard(&mut resp, ctx),
        ("POST", "/clipboard") => handle_post_clipboard(&mut resp, &req.body, ctx),
        ("POST", "/shutdown") => handle_shutdown(&mut resp, ctx),
        _ => resp.json_status("404 Not Found", &ErrorResp { error: "not_found" }),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Tone {
    freq_hz: f64,
    amplitude: f64,
    duration_ms: u32,
    #[serde(default, rename = "loop")]
    looping: bool,
}

fn parse_loop(query: &str) -> Result<bool, &'static str> {
    match query_param(query, "loop") {
        None | Some("0" | "false") => Ok(false),
        Some("1" | "true") => Ok(true),
        _ => Err("invalid_loop"),
    }
}

fn parse_tone(req: &HttpRequest) -> Result<Tone, &'static str> {
    if !req.body.is_empty() {
        return serde_json::from_slice(&req.body).map_err(|_| "invalid_tone_json");
    }
    let param = |name| query_param(&req.query, name).ok_or("missing_tone_parameter");
    Ok(Tone {
        freq_hz: param("freq")?.parse().map_err(|_| "invalid_frequency")?,
        amplitude: param("amplitude")?
            .parse()
            .map_err(|_| "invalid_amplitude")?,
        duration_ms: param("duration_ms")?
            .parse()
            .map_err(|_| "invalid_duration")?,
        looping: parse_loop(&req.query)?,
    })
}

fn queue_mic(req: &HttpRequest, audio: &AudioServer) -> Result<(usize, bool), &'static str> {
    if req.path == "/audio/mic/pcm" {
        let looping = parse_loop(&req.query)?;
        return Ok((audio.mic.upload(&req.body, looping)?, looping));
    }
    let tone = parse_tone(req)?;
    let frames = audio
        .mic
        .tone(tone.freq_hz, tone.amplitude, tone.duration_ms, tone.looping)?;
    Ok((frames, tone.looping))
}

fn handle_mic(resp: &mut HttpResponder<'_>, req: &HttpRequest, ctx: &ServeCtx) -> bool {
    let Some(audio) = ctx.audio.as_deref() else {
        return resp.control_err(("503 Service Unavailable", "audio_unconfigured"));
    };
    if req.path == "/audio/mic/clear" {
        audio.mic.clear();
        return resp.json_ok(&OkResp { ok: true });
    }
    match queue_mic(req, audio) {
        Ok((frames, looping)) => resp.json_ok(&serde_json::json!({
            "ok": true, "frames_queued": frames, "looping": looping
        })),
        Err(error) => resp.control_err(("400 Bad Request", error)),
    }
}

fn handle_net_evaluate(resp: &mut HttpResponder<'_>, body: &[u8], ctx: &ServeCtx) -> bool {
    let Some(hub) = ctx.net_proxy.as_deref() else {
        return resp.control_err(("503 Service Unavailable", "net_proxy_unconfigured"));
    };
    match hub.evaluate_json(body) {
        Ok(decision) => resp.json_ok(&decision),
        Err(_) => resp.control_err(("400 Bad Request", "invalid_net_request")),
    }
}

fn handle_net_record(resp: &mut HttpResponder<'_>, body: &[u8], ctx: &ServeCtx) -> bool {
    let Some(hub) = ctx.net_proxy.as_deref() else {
        return resp.control_err(("503 Service Unavailable", "net_proxy_unconfigured"));
    };
    match hub.record_json(body) {
        Ok(receipt) => resp.json_ok(&receipt),
        Err(_) => resp.control_err(("400 Bad Request", "invalid_net_record")),
    }
}

fn handle_net_sync(resp: &mut HttpResponder<'_>, ctx: &ServeCtx) -> bool {
    let Some(hub) = ctx.net_proxy.as_deref() else {
        return resp.control_err(("503 Service Unavailable", "net_proxy_unconfigured"));
    };
    match hub.sync_active_flag() {
        Ok(active) => resp.json_ok(&serde_json::json!({"ok": true, "active": active})),
        Err(_) => resp.control_err(("500 Internal Server Error", "net_sync_failed")),
    }
}

fn handle_a11y(resp: &mut HttpResponder<'_>, ctx: &ServeCtx) -> bool {
    let udid = ctx
        .control
        .as_ref()
        .map_or("", |control| control.udid.as_str());
    let result = ctx
        .a11y
        .as_ref()
        .ok_or_else(|| "a11y socket disabled".to_owned())
        .and_then(|hub| hub.capture_snapshot(&ctx.store, udid));
    match result {
        Ok(snapshot) => resp.json_ok(&snapshot),
        Err(detail) => resp.json_status(
            "503 Service Unavailable",
            &serde_json::json!({"error":"live accessibility unavailable", "detail":detail}),
        ),
    }
}

#[derive(Serialize)]
struct HealthResponse {
    #[serde(flatten)]
    health: crate::frame_store::HealthReport,
    audio: AudioHealth,
    pub orientation: &'static str,
    a11y_clients: usize,
    webinspector_clients: usize,
    active_video_streams: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_h264_backend: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frame_black_top_pct: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frame_black_bottom_pct: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frame_black_corners_pct: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frame_black_edge_max_pct: Option<u8>,
}

fn handle_health(resp: &mut HttpResponder<'_>, req: &HttpRequest, ctx: &ServeCtx) -> bool {
    let Ok(display_id) = parse_display_id(&req.query) else {
        return resp.json_status(
            "400 Bad Request",
            &ErrorResp {
                error: "invalid_display_id",
            },
        );
    };
    let audio = ctx.audio.as_ref().map_or_else(
        || AudioHealth {
            backend: "disabled",
            ..AudioHealth::default()
        },
        |srv| srv.health(),
    );
    let health = ctx.store.health_for_display(
        display_id,
        ctx.input.is_connected(),
        audio.connected,
        audio.frames_received,
        ctx.audio.as_ref().map(|_| audio.backend.to_owned()),
        opus_available(),
    );
    let (
        frame_black_top_pct,
        frame_black_bottom_pct,
        frame_black_corners_pct,
        frame_black_edge_max_pct,
    ) = if query_param(&req.query, "frame_stats") == Some("1") {
        ctx.store
            .frame_black_stats(display_id)
            .map_or((None, None, None, None), |stats| {
                (
                    Some(stats.top),
                    Some(stats.bottom),
                    Some(stats.corners),
                    Some(stats.edge_max),
                )
            })
    } else {
        (None, None, None, None)
    };
    resp.json_ok(&HealthResponse {
        health,
        audio,
        orientation: ctx.store.orientation().as_str(),
        a11y_clients: ctx.a11y.as_ref().map_or(0, |hub| hub.client_count()),
        webinspector_clients: ctx
            .webinspector
            .as_ref()
            .map_or(0, |hub| hub.client_count()),
        active_video_streams: ctx.sessions.active_video_streams(),
        last_h264_backend: ctx.sessions.last_h264_backend(),
        frame_black_top_pct,
        frame_black_bottom_pct,
        frame_black_corners_pct,
        frame_black_edge_max_pct,
    })
}

fn handle_oauth_token(resp: &mut HttpResponder<'_>, req: &HttpRequest, ctx: &ServeCtx) -> bool {
    let ctype = req.headers.get("content-type").map(String::as_str);
    let (status, json_body) =
        handle_oauth_token_request(&ctx.options.auth, &req.body, ctype, now_unix_secs());
    resp.bytes(
        http_status_line(status),
        "application/json",
        json_body.as_bytes(),
    )
}

fn handle_mcp_route(resp: &mut HttpResponder<'_>, req: &HttpRequest, ctx: &ServeCtx) -> bool {
    if !ctx.options.mcp_enabled {
        return resp.json_status(
            "404 Not Found",
            &ErrorResp {
                error: "mcp_disabled",
            },
        );
    }
    let mcp_ctx = McpDispatchCtx {
        store: &ctx.store,
        input: &ctx.input,
        audio: ctx.audio.as_deref(),
        state_dir: ctx.options.state_dir.as_deref(),
        self_desc: self_hub_desc(ctx),
        control: ctx.control.as_ref(),
    };
    let (status, json_body) = handle_mcp_http(&mcp_ctx, &req.body);
    resp.bytes(
        http_status_line(status),
        "application/json",
        json_body.as_bytes(),
    )
}

fn self_hub_desc(ctx: &ServeCtx) -> SelfHubDescriptor {
    let udid = ctx
        .control
        .as_ref()
        .map_or_else(|| "local-sim".to_owned(), |c| c.udid.clone());
    let display_ids: Vec<u32> = ctx
        .store
        .displays()
        .into_iter()
        .map(|d| d.display_id)
        .collect();
    SelfHubDescriptor {
        udid: udid.clone(),
        name: udid,
        http_addr: ctx.http_addr,
        display_ids: if display_ids.is_empty() {
            vec![0]
        } else {
            display_ids
        },
    }
}

const fn http_status_line(code: u16) -> &'static str {
    match code {
        202 => "202 Accepted",
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        413 => "413 Payload Too Large",
        500 => "500 Internal Server Error",
        503 => "503 Service Unavailable",
        _ => "200 OK",
    }
}

fn handle_screenshot(resp: &mut HttpResponder<'_>, req: &HttpRequest, ctx: &ServeCtx) -> bool {
    let Ok(display_id) = parse_display_id(&req.query) else {
        return resp.json_status(
            "400 Bad Request",
            &ErrorResp {
                error: "invalid_display_id",
            },
        );
    };
    let raw = query_param(&req.query, "raw") == Some("1");
    match ctx.store.screenshot_png(display_id, raw) {
        Ok(shot) => resp.bytes("200 OK", "image/png", &shot.bytes),
        Err(ScreenshotError::NoFrame) => {
            let (status, error) = if display_id == 0 {
                ("503 Service Unavailable", "no_frame_yet")
            } else {
                ("404 Not Found", "display_not_found")
            };
            resp.json_status(status, &ErrorResp { error })
        }
        Err(ScreenshotError::Retryable) => resp.json_status(
            "503 Service Unavailable",
            &serde_json::json!({"error":"frame_unavailable", "retryable":true}),
        ),
        Err(ScreenshotError::Encode(_)) => resp.json_status(
            "500 Internal Server Error",
            &ErrorResp {
                error: "png_encode_failed",
            },
        ),
    }
}

fn handle_post_input(resp: &mut HttpResponder<'_>, body: &[u8], ctx: &ServeCtx) -> bool {
    if body.first() == Some(&b'{') {
        return handle_json_input(resp, body, ctx);
    }
    // Binary HTTP and WS clients send raw framebuffer coordinates. The viewer
    // already inverts its viewport rotation and the hub displays raw MJPEG.
    let Ok(ev) = InputEvent::decode(body) else {
        return resp.json_status(
            "400 Bad Request",
            &ErrorResp {
                error: "invalid_input_event",
            },
        );
    };
    match ctx.input.forward_event(ev) {
        Ok(forwarded) => resp.json_ok(&ForwardedResp { forwarded }),
        Err(_) => resp.json_status(
            "503 Service Unavailable",
            &ErrorResp {
                error: "input_unavailable",
            },
        ),
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum JsonInputPayload {
    Tap {
        x: f64,
        y: f64,
        #[serde(default)]
        normalized: bool,
        scale: Option<f64>,
    },
    Button {
        button: String,
        hold_ms: Option<u64>,
    },
    Swipe(Swipe),
    Gesture {
        gesture: String,
    },
    Text {
        text: String,
        #[serde(default)]
        mode: TextMode,
    },
}

#[derive(Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum TextMode {
    #[default]
    Auto,
    Hid,
    Paste,
    Web,
}

#[derive(serde::Deserialize)]
struct Swipe {
    from_x: f64,
    from_y: f64,
    to_x: f64,
    to_y: f64,
    duration_ms: Option<u64>,
    hold_ms: Option<u64>,
    steps: Option<u16>,
    #[serde(default)]
    normalized: bool,
    scale: Option<f64>,
}

const INVALID_INPUT: ControlError = ("400 Bad Request", "invalid_input_event");
const INPUT_UNAVAILABLE: ControlError = ("503 Service Unavailable", "input_unavailable");
const MAX_PRESS_MS: u64 = 5000;
const SWIPE_HOLD_STEP_MS: u64 = 40;
const MAX_SWIPE_STEPS: u16 = 60;
const HID_INTERVAL: Duration = Duration::from_millis(14);
const AUTO_HID_LIMIT: usize = 64;

fn handle_json_input(resp: &mut HttpResponder<'_>, body: &[u8], ctx: &ServeCtx) -> bool {
    let Ok(payload) = serde_json::from_slice::<JsonInputPayload>(body) else {
        return resp.control_err(INVALID_INPUT);
    };
    let result = match payload {
        JsonInputPayload::Tap {
            x,
            y,
            normalized,
            scale,
        } => tap(ctx, x, y, normalized, scale),
        JsonInputPayload::Button { button, hold_ms } => press_button(ctx, &button, hold_ms),
        JsonInputPayload::Swipe(swipe) => swipe.send(ctx),
        JsonInputPayload::Gesture { gesture } => send_gesture(ctx, &gesture),
        JsonInputPayload::Text { text, mode } => send_text(ctx, &text, mode),
    };
    match result {
        Ok(forwarded) => resp.json_ok(&serde_json::json!({"ok":true,"forwarded":forwarded})),
        Err(err) => resp.control_err(err),
    }
}

fn send_gesture(ctx: &ServeCtx, gesture: &str) -> Result<u64, ControlError> {
    match gesture {
        "home" => press_button(ctx, "home", None),
        "app-switcher" => double_press_home(ctx),
        _ => Swipe::named(gesture).and_then(|s| s.send(ctx)),
    }
}

fn double_press_home(ctx: &ServeCtx) -> Result<u64, ControlError> {
    let first = press_button(ctx, "home", Some(40))?;
    thread::sleep(Duration::from_millis(80));
    Ok(first + press_button(ctx, "home", Some(40))?)
}

fn forward(ctx: &ServeCtx, event: InputEvent) -> Result<u64, ControlError> {
    ctx.input
        .forward_event(event)
        .map_err(|_| INPUT_UNAVAILABLE)
}

fn press_button(ctx: &ServeCtx, name: &str, hold: Option<u64>) -> Result<u64, ControlError> {
    use crate::HardwareButton;
    let button = match name {
        "home" => HardwareButton::Home,
        "lock" => HardwareButton::Lock,
        "volume-up" => HardwareButton::VolumeUp,
        "volume-down" => HardwareButton::VolumeDown,
        "ringer" => HardwareButton::Ringer,
        _ => return Err(INVALID_INPUT),
    };
    let Some(ms) = hold else {
        return forward(ctx, InputEvent::HardwareButtonTap { button });
    };
    let down = forward(
        ctx,
        InputEvent::HardwareButton {
            button,
            pressed: true,
        },
    )?;
    thread::sleep(Duration::from_millis(ms.clamp(10, MAX_PRESS_MS)));
    Ok(down
        + forward(
            ctx,
            InputEvent::HardwareButton {
                button,
                pressed: false,
            },
        )?)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "rounded basis points are finite and clamped to 0..=10000"
)]
fn basis_points(ratio: f64, normalized: bool) -> Result<u16, ControlError> {
    let bounds = if normalized { 0.0..=1.0 } else { -0.05..=1.05 };
    if !bounds.contains(&ratio) {
        return Err(INVALID_INPUT);
    }
    Ok((ratio * 10_000.0).round().clamp(0.0, 10_000.0) as u16)
}

impl DisplayOrientation {
    /// Invert the screenshot rotation once, before interpolating raw touches.
    pub(crate) fn transform_viewport_bp(self, u: u16, v: u16) -> (u16, u16) {
        let max = MAX_COORD_BASIS_POINTS;
        let (u, v) = (u.min(max), v.min(max));
        match self {
            Self::Portrait => (u, v),
            Self::PortraitUpsideDown => (max - u, max - v),
            Self::LandscapeRight => (v, max - u),
            Self::LandscapeLeft => (max - v, u),
        }
    }
}

type InputPoint = Result<(u16, u16), ControlError>;

fn coordinates(
    ctx: &ServeCtx,
    normalized: bool,
    scale: Option<f64>,
) -> Result<impl Fn(f64, f64) -> InputPoint, ControlError> {
    let health = ctx.store.health(false);
    if !normalized && (health.width == 0 || health.height == 0) {
        return Err(("503 Service Unavailable", "display_unavailable"));
    }
    let orientation = ctx.store.orientation();
    let (width, height) = match orientation {
        DisplayOrientation::LandscapeLeft | DisplayOrientation::LandscapeRight => {
            (health.height, health.width)
        }
        _ => (health.width, health.height),
    };
    // Pixel density is a property of the raw display, independent of rotation.
    let scale = scale.unwrap_or(match health.width {
        ..=450 => 1.0,
        451..=900 => 2.0,
        _ => 3.0,
    });
    if !scale.is_finite() || scale <= 0.0 {
        return Err(INVALID_INPUT);
    }
    let convert = move |n, dim| {
        basis_points(
            if normalized {
                n
            } else {
                n * scale / f64::from(dim)
            },
            normalized,
        )
    };
    Ok(move |x, y| Ok(orientation.transform_viewport_bp(convert(x, width)?, convert(y, height)?)))
}

fn tap(
    ctx: &ServeCtx,
    x: f64,
    y: f64,
    normalized: bool,
    scale: Option<f64>,
) -> Result<u64, ControlError> {
    let (x_norm_bp, y_norm_bp) = coordinates(ctx, normalized, scale)?(x, y)?;
    let down = forward(
        ctx,
        InputEvent::TouchDown {
            x_norm_bp,
            y_norm_bp,
        },
    )?;
    thread::sleep(Duration::from_millis(25));
    Ok(down
        + forward(
            ctx,
            InputEvent::TouchUp {
                x_norm_bp,
                y_norm_bp,
            },
        )?)
}

impl Swipe {
    fn named(name: &str) -> Result<Self, ControlError> {
        let (from_x, from_y, to_x, to_y, duration_ms, hold_ms, steps) = match name {
            "control-center" => (0.88, 0.025, 0.88, 0.35, 240, 0, 12),
            "notification-center" => (0.35, 0.02, 0.35, 0.45, 240, 0, 12),
            "back" => (0.008, 0.50, 0.72, 0.50, 240, 0, 14),
            _ => return Err(INVALID_INPUT),
        };
        Ok(Self {
            from_x,
            from_y,
            to_x,
            to_y,
            duration_ms: Some(duration_ms),
            hold_ms: Some(hold_ms),
            steps: Some(steps),
            normalized: true,
            scale: None,
        })
    }

    fn send(&self, ctx: &ServeCtx) -> Result<u64, ControlError> {
        let point = coordinates(ctx, self.normalized, self.scale)?;
        let from = point(self.from_x, self.from_y)?;
        let to = point(self.to_x, self.to_y)?;
        let steps = u32::from(self.steps.unwrap_or(12).clamp(2, MAX_SWIPE_STEPS));
        SwipeTiming::new(self.duration_ms, self.hold_ms)
            .send(|event| ctx.input.forward_event(event), from, to, steps)
            .map_err(|_| INPUT_UNAVAILABLE)
    }
}

/// Movement and stationary hold durations shared by HTTP and MCP swipes.
#[derive(Debug)]
pub(crate) struct SwipeTiming {
    duration: Duration,
    hold: Duration,
}

impl SwipeTiming {
    pub(crate) const DEFAULT_MS: u64 = 220;
    pub(crate) const MIN_MS: u64 = 20;
    pub(crate) const MAX_MS: u64 = MAX_PRESS_MS;
    pub(crate) const MAX_HOLD_MS: u64 = 3000;

    pub(crate) fn new(duration_ms: Option<u64>, hold_ms: Option<u64>) -> Self {
        let ms = duration_ms
            .unwrap_or(Self::DEFAULT_MS)
            .clamp(Self::MIN_MS, Self::MAX_MS);
        Self {
            duration: Duration::from_millis(ms),
            hold: Duration::from_millis(hold_ms.unwrap_or(0).min(Self::MAX_HOLD_MS)),
        }
    }

    pub(crate) fn send(
        &self,
        mut forward: impl FnMut(InputEvent) -> Result<u64, String>,
        from: (u16, u16),
        to: (u16, u16),
        steps: u32,
    ) -> Result<u64, String> {
        let hold_ticks = u32::try_from(self.hold.as_millis() / u128::from(SWIPE_HOLD_STEP_MS))
            .map_err(|_| "swipe hold overflow".to_owned())?;
        let down = forward(InputEvent::TouchDown {
            x_norm_bp: from.0,
            y_norm_bp: from.1,
        })?;
        let mut last = from;
        let moves =
            paced_moves(&mut forward, &mut last, to, steps, self.duration).and_then(|count| {
                // Keep a long hold active with stationary moves at the endpoint.
                if hold_ticks > 0 {
                    return paced_moves(&mut forward, &mut last, to, hold_ticks, self.hold)
                        .map(|held| count + held);
                }
                if !self.hold.is_zero() {
                    thread::sleep(self.hold);
                }
                Ok(count)
            });
        // Always attempt release after a successful down. Preserve the first error.
        let up = forward(InputEvent::TouchUp {
            x_norm_bp: last.0,
            y_norm_bp: last.1,
        });
        Ok(down + moves? + up?)
    }
}

fn paced_moves(
    forward: &mut impl FnMut(InputEvent) -> Result<u64, String>,
    last: &mut (u16, u16),
    (end_x, end_y): (u16, u16),
    steps: u32,
    duration: Duration,
) -> Result<u64, String> {
    let (x, y) = *last;
    let start = Instant::now();
    let mut sent = 0;
    for step in 1..=steps {
        let interpolate = |a: u16, b: u16| {
            let weighted = u32::from(a) * (steps - step) + u32::from(b) * step;
            u16::try_from((weighted + steps / 2) / steps)
                .map_err(|_| "swipe coordinate overflow".to_owned())
        };
        thread::sleep((duration * step / steps).saturating_sub(start.elapsed()));
        let x_norm_bp = interpolate(x, end_x)?;
        let y_norm_bp = interpolate(y, end_y)?;
        sent += forward(InputEvent::TouchMove {
            x_norm_bp,
            y_norm_bp,
        })?;
        *last = (x_norm_bp, y_norm_bp);
    }
    Ok(sent)
}

fn send_text(ctx: &ServeCtx, text: &str, mode: TextMode) -> Result<u64, ControlError> {
    if text.is_empty() {
        return Err(("400 Bad Request", "empty_text"));
    }
    // Enter and Tab can submit the form or move focus before typing finishes.
    let paste = match mode {
        TextMode::Auto => {
            ctx.control.is_some()
                && (!text.is_ascii()
                    || text.len() > AUTO_HID_LIMIT
                    || text.contains(['\r', '\n', '\t']))
        }
        TextMode::Hid => false,
        TextMode::Paste => true,
        TextMode::Web => return insert_web_text(ctx, text),
    };
    if paste {
        let ctrl = ctx
            .control
            .as_ref()
            .ok_or(("501 Not Implemented", "control_unconfigured"))?;
        run_simctl_control_with_stdin(ctrl, &["pbcopy", &ctrl.udid], text.as_bytes())?;
        confirm_clipboard(ctrl, text.as_bytes())?;
        return key_chord(ctx, 0x19, Some(0xE3));
    }
    let keys = text
        .bytes()
        .map(ascii_to_hid)
        .collect::<Option<Vec<_>>>()
        .ok_or(("400 Bad Request", "unsupported_non_ascii_text"))?;
    let mut total = 0;
    for (usage, shift) in keys {
        if ctx.shutdown.load(Ordering::Acquire) {
            return Err(INPUT_UNAVAILABLE);
        }
        total += key_chord(ctx, usage, shift.then_some(0xE1))?;
    }
    Ok(total)
}

fn insert_web_text(ctx: &ServeCtx, text: &str) -> Result<u64, ControlError> {
    let no_target = ("503 Service Unavailable", "web_target_unavailable");
    let hub = ctx.webinspector.as_ref().ok_or(no_target)?;
    hub.insert_text(text).map_err(|err| match err {
        WebTextError::NoTarget => no_target,
        WebTextError::NotEditable => ("409 Conflict", "web_field_not_editable"),
        WebTextError::EvaluationFailed => ("502 Bad Gateway", "web_evaluation_failed"),
    })?;
    // No Indigo packets were sent.
    Ok(0)
}

fn key_chord(ctx: &ServeCtx, usage: u16, modifier: Option<u16>) -> Result<u64, ControlError> {
    let key = |hid_usage, pressed| {
        let count = forward(ctx, InputEvent::KeyPress { hid_usage, pressed })?;
        thread::sleep(HID_INTERVAL);
        Ok::<_, ControlError>(count)
    };
    send_chord(modifier, key, || {
        let result = ctx
            .input
            .forward_key_tap(usage)
            .map_err(|_| INPUT_UNAVAILABLE);
        if result.is_ok() {
            thread::sleep(HID_INTERVAL * 2);
        }
        result
    })
}

fn send_chord(
    modifier: Option<u16>,
    mut key: impl FnMut(u16, bool) -> Result<u64, ControlError>,
    tap: impl FnOnce() -> Result<u64, ControlError>,
) -> Result<u64, ControlError> {
    let Some(usage) = modifier else { return tap() };
    let down = key(usage, true)?;
    let tapped = tap();
    let released = key(usage, false);
    Ok(down + tapped? + released?)
}

const fn ascii_to_hid(byte: u8) -> Option<(u16, bool)> {
    match byte {
        b'a'..=b'z' => Some((4 + (byte - b'a') as u16, false)),
        b'A'..=b'Z' => Some((4 + (byte - b'A') as u16, true)),
        b'1'..=b'9' => Some((0x1E + (byte - b'1') as u16, false)),
        b'0' => Some((0x27, false)),
        b'\n' | b'\r' => Some((0x28, false)),
        b'\x08' | b'\x7f' => Some((0x2A, false)),
        b'\t' => Some((0x2B, false)),
        b' ' => Some((0x2C, false)),
        _ => ascii_punct_to_hid(byte),
    }
}

const fn ascii_punct_to_hid(byte: u8) -> Option<(u16, bool)> {
    match byte {
        b'!' => Some((0x1E, true)),
        b'@' => Some((0x1F, true)),
        b'#' => Some((0x20, true)),
        b'$' => Some((0x21, true)),
        b'%' => Some((0x22, true)),
        b'^' => Some((0x23, true)),
        b'&' => Some((0x24, true)),
        b'*' => Some((0x25, true)),
        b'(' => Some((0x26, true)),
        b')' => Some((0x27, true)),
        b'-' | b'_' => Some((0x2D, byte == b'_')),
        b'=' | b'+' => Some((0x2E, byte == b'+')),
        b'[' | b'{' => Some((0x2F, byte == b'{')),
        b']' | b'}' => Some((0x30, byte == b'}')),
        b'\\' | b'|' => Some((0x31, byte == b'|')),
        b';' | b':' => Some((0x33, byte == b':')),
        b'\'' | b'"' => Some((0x34, byte == b'"')),
        b'`' | b'~' => Some((0x35, byte == b'~')),
        b',' | b'<' => Some((0x36, byte == b'<')),
        b'.' | b'>' => Some((0x37, byte == b'>')),
        b'/' | b'?' => Some((0x38, byte == b'?')),
        _ => None,
    }
}

fn handle_shutdown(resp: &mut HttpResponder<'_>, ctx: &ServeCtx) -> bool {
    let sent = resp.json_ok(&ShutdownResp {
        shutting_down: true,
    });
    ctx.shutdown.store(true, Ordering::SeqCst);
    ctx.store.mark_shutdown();
    ctx.sessions.cancel();
    sent
}

fn handle_control_shake(resp: &mut HttpResponder<'_>, ctx: &ServeCtx) -> bool {
    let Some(ctrl) = ctx.control.as_ref() else {
        return resp.json_status(
            "501 Not Implemented",
            &ErrorResp {
                error: "control_unconfigured",
            },
        );
    };
    let udid = ctrl.udid.clone();
    match run_simctl_control(ctrl, &["ui", &udid, "shake"], None) {
        Ok(_) => resp.json_ok(&OkResp { ok: true }),
        Err(status_and_err) => resp.control_err(status_and_err),
    }
}

fn handle_control_orientation(
    resp: &mut HttpResponder<'_>,
    req: &HttpRequest,
    ctx: &ServeCtx,
) -> bool {
    let Some(parsed) = std::str::from_utf8(&req.body)
        .ok()
        .and_then(|raw| DisplayOrientation::from_cli_str(raw.trim()))
    else {
        return resp.control_err(("400 Bad Request", "invalid_orientation"));
    };
    if query_param(&req.query, "state_only") != Some("1") {
        let Some(ctrl) = ctx.control.as_ref() else {
            return resp.control_err(("501 Not Implemented", "control_unconfigured"));
        };
        let args = ["ui", &ctrl.udid, "orientation", parsed.as_str()];
        if let Err(err) = run_simctl_control(ctrl, &args, None) {
            return resp.control_err(err);
        }
    }
    ctx.store.set_orientation(parsed);
    resp.json_ok(&OkResp { ok: true })
}

fn handle_control_keyboard(resp: &mut HttpResponder<'_>, body: &[u8], ctx: &ServeCtx) -> bool {
    let mode = match std::str::from_utf8(body).map(str::trim) {
        Ok("") => "toggle",
        Ok(mode @ ("show" | "hide" | "toggle" | "get")) => mode,
        _ => return resp.control_err(("400 Bad Request", "invalid_keyboard_mode")),
    };
    let Some(ctrl) = ctx.control.as_ref() else {
        return resp.control_err(("501 Not Implemented", "control_unconfigured"));
    };
    match run_keyboard_control(ctrl, mode) {
        Ok(state) => resp.json_ok(&serde_json::json!({"ok": true, "keyboard": state})),
        Err(err) => resp.control_err(err),
    }
}

fn run_keyboard_control(
    ctrl: &SimctlControlConfig,
    mode: &str,
) -> Result<&'static str, ControlError> {
    let run = |mode: &str| run_simctl_control(ctrl, &["ui", &ctrl.udid, "keyboard", mode], None);
    if let Some(state) = keyboard_state(&run(mode)?) {
        return Ok(state);
    }
    match mode {
        "show" => Ok("shown"),
        "hide" => Ok("hidden"),
        _ => keyboard_state(&run("get")?).ok_or(("502 Bad Gateway", "invalid_keyboard_state")),
    }
}

fn keyboard_state(stdout: &[u8]) -> Option<&'static str> {
    match std::str::from_utf8(stdout).ok()?.trim() {
        "shown" => Some("shown"),
        "hidden" => Some("hidden"),
        _ => None,
    }
}

#[derive(serde::Deserialize)]
struct AppControlReq {
    bundle_id: String,
    #[serde(default)]
    terminate_running: bool,
}

fn parse_valid_bundle_id(body: &[u8]) -> Result<AppControlReq, &'static str> {
    let req: AppControlReq =
        serde_json::from_slice(body).map_err(|_| "invalid_app_control_json")?;
    let id = req.bundle_id.as_str();
    if id.is_empty()
        || id.len() > 256
        || id.starts_with('-')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("invalid_bundle_id");
    }
    Ok(req)
}

fn app_not_running(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("not running")
        || lower.contains("nothing to terminate")
        || lower.contains("no matching")
        || lower.contains("not active")
        || lower.contains("err=nil")
}

fn run_simctl_app_op(
    ctrl: &SimctlControlConfig,
    sub_args: &[&str],
) -> Result<Vec<u8>, (&'static str, String)> {
    let mut cmd = simctl_command(ctrl, &["--engine", &ctrl.engine, "simctl"]);
    cmd.args(sub_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| ("502 Bad Gateway", format!("simctl spawn failed: {e}")))?;
    let deadline = Instant::now() + SIMCTL_APP_OP_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child
                    .wait_with_output()
                    .map_err(|e| ("502 Bad Gateway", format!("simctl wait failed: {e}")))?;
                if output.status.success() {
                    return Ok(output.stdout);
                }
                let err = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                let out = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                let msg = if err.is_empty() { out } else { err };
                return Err((
                    "502 Bad Gateway",
                    if msg.is_empty() {
                        format!("simctl exited {}", output.status)
                    } else {
                        msg
                    },
                ));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    drop(child.kill());
                    drop(child.wait());
                    return Err(("504 Gateway Timeout", "simctl_timeout".to_owned()));
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(("502 Bad Gateway", format!("simctl wait failed: {e}"))),
        }
    }
}

fn handle_control_app_terminate(resp: &mut HttpResponder<'_>, body: &[u8], ctx: &ServeCtx) -> bool {
    let req = match parse_valid_bundle_id(body) {
        Ok(v) => v,
        Err(err) => return resp.control_err(("400 Bad Request", err)),
    };
    let Some(ctrl) = ctx.control.as_ref() else {
        return resp.control_err(("501 Not Implemented", "control_unconfigured"));
    };
    let udid = ctrl.udid.clone();
    match run_simctl_app_op(ctrl, &["terminate", &udid, &req.bundle_id]) {
        Ok(_) => resp.json_ok(&OkResp { ok: true }),
        Err((_, ref detail)) if app_not_running(detail) => resp.json_ok(&OkResp { ok: true }),
        Err((status, detail)) => resp.json_status(status, &serde_json::json!({"error": detail})),
    }
}

fn handle_control_app_launch(resp: &mut HttpResponder<'_>, body: &[u8], ctx: &ServeCtx) -> bool {
    let req = match parse_valid_bundle_id(body) {
        Ok(v) => v,
        Err(err) => return resp.control_err(("400 Bad Request", err)),
    };
    let Some(ctrl) = ctx.control.as_ref() else {
        return resp.control_err(("501 Not Implemented", "control_unconfigured"));
    };
    let udid = ctrl.udid.clone();
    if req.terminate_running
        && run_simctl_app_op(ctrl, &["terminate", &udid, &req.bundle_id]).is_ok()
    {
        thread::sleep(Duration::from_millis(250));
    }
    match run_simctl_app_op(ctrl, &["launch", &udid, &req.bundle_id]) {
        Ok(_) => resp.json_ok(&OkResp { ok: true }),
        Err((status, detail)) => resp.json_status(status, &serde_json::json!({"error": detail})),
    }
}

fn handle_get_clipboard(resp: &mut HttpResponder<'_>, ctx: &ServeCtx) -> bool {
    let Some(ctrl) = ctx.control.as_ref() else {
        return resp.json_status(
            "501 Not Implemented",
            &ErrorResp {
                error: "control_unconfigured",
            },
        );
    };
    let udid = ctrl.udid.clone();
    match run_simctl_control(ctrl, &["pbpaste", &udid], None) {
        Ok(bytes) => resp.bytes("200 OK", "text/plain; charset=utf-8", &bytes),
        Err(status_and_err) => resp.control_err(status_and_err),
    }
}

fn handle_post_clipboard(resp: &mut HttpResponder<'_>, body: &[u8], ctx: &ServeCtx) -> bool {
    if std::str::from_utf8(body).is_err() {
        return resp.json_status(
            "400 Bad Request",
            &ErrorResp {
                error: "invalid_utf8",
            },
        );
    }
    let Some(ctrl) = ctx.control.as_ref() else {
        return resp.json_status(
            "501 Not Implemented",
            &ErrorResp {
                error: "control_unconfigured",
            },
        );
    };
    let udid = ctrl.udid.clone();
    match run_simctl_control_with_stdin(ctrl, &["pbcopy", &udid], body) {
        Ok(_) => resp.json_ok(&OkResp { ok: true }),
        Err(status_and_err) => resp.control_err(status_and_err),
    }
}

pub(crate) fn run_clipboard_paste(control: Option<&SimctlControlConfig>) -> Result<String, String> {
    let ctrl = control.ok_or_else(|| "simctl control unconfigured".to_owned())?;
    let bytes = run_simctl_control(ctrl, &["pbpaste", &ctrl.udid], None)
        .map_err(|(_, msg)| msg.to_owned())?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) fn run_clipboard_copy(
    control: Option<&SimctlControlConfig>,
    text: &str,
) -> Result<(), String> {
    let ctrl = control.ok_or_else(|| "simctl control unconfigured".to_owned())?;
    let _out = run_simctl_control_with_stdin(ctrl, &["pbcopy", &ctrl.udid], text.as_bytes())
        .map_err(|(_, msg)| msg.to_owned())?;
    Ok(())
}

const PASTE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);
const PASTE_CONFIRM_ATTEMPTS: usize = 5;
const PASTE_RETRY_INTERVAL: Duration = Duration::from_millis(20);

/// Never issue Cmd-V for a stale pasteboard. Share one deadline across reads.
fn confirm_clipboard(ctrl: &SimctlControlConfig, expected: &[u8]) -> Result<(), ControlError> {
    let deadline = Instant::now() + PASTE_CONFIRM_TIMEOUT;
    for attempt in 0..PASTE_CONFIRM_ATTEMPTS {
        if attempt > 0 {
            thread::sleep(
                PASTE_RETRY_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
            );
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let mut cmd = simctl_command(ctrl, &["--engine", &ctrl.engine, "simctl"]);
        cmd.args(["pbpaste", &ctrl.udid]);
        if run_child_with_timeout(cmd, None, remaining)? == expected {
            return Ok(());
        }
    }
    Err(("504 Gateway Timeout", "clipboard_unconfirmed"))
}

const SIMCTL_APP_OP_TIMEOUT: Duration = Duration::from_secs(30);
const SIMCTL_CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
const SIMCTL_FOREGROUND_TIMEOUT: Duration = Duration::from_secs(15);

type ControlError = (&'static str, &'static str);

fn simctl_command(ctrl: &SimctlControlConfig, args: &[&str]) -> Command {
    let mut cmd = Command::new(&ctrl.simctl_bin);
    cmd.args(args)
        .env("XSIM_STATE_DIR", &ctrl.state_dir)
        .env("XSIM_RUNTIMES_DIR", &ctrl.runtimes_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn run_simctl_control_with_stdin(
    ctrl: &SimctlControlConfig,
    sub_args: &[&str],
    bytes: &[u8],
) -> Result<Vec<u8>, ControlError> {
    run_simctl_control(ctrl, sub_args, Some(bytes))
}

fn run_simctl_control(
    ctrl: &SimctlControlConfig,
    sub_args: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> Result<Vec<u8>, ControlError> {
    let mut cmd = simctl_command(ctrl, &["--engine", &ctrl.engine, "simctl"]);
    cmd.args(sub_args);
    run_child_with_timeout(cmd, stdin_bytes, SIMCTL_CONTROL_TIMEOUT)
}

/// Run `xsim --engine <engine> internal frontmost <udid>` with a 15 s timeout for `GET /foreground`.
fn run_simctl_frontmost(
    ctrl: &SimctlControlConfig,
    timeout: Duration,
) -> Result<Vec<u8>, ControlError> {
    let cmd = simctl_command(
        ctrl,
        &[
            "--engine",
            &ctrl.engine,
            "internal",
            "frontmost",
            &ctrl.udid,
        ],
    );
    run_child_with_timeout(cmd, None, timeout)
}

fn run_child_with_timeout(
    mut cmd: Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<Vec<u8>, ControlError> {
    let (mut parent, child_io) = UnixStream::pair().map_err(|_| CHILD_OUTPUT_ERROR)?;
    parent
        .set_nonblocking(true)
        .map_err(|_| CHILD_OUTPUT_ERROR)?;
    let input = if stdin_bytes.is_some() {
        Stdio::from(OwnedFd::from(
            child_io.try_clone().map_err(|_| CHILD_INPUT_ERROR)?,
        ))
    } else {
        Stdio::null()
    };
    let mut child = cmd
        .stdin(input)
        .stdout(Stdio::from(OwnedFd::from(child_io)))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ("502 Bad Gateway", "simctl_spawn_failed"))?;
    // Command retains its copy of the child's endpoint after spawn.
    drop(cmd);
    let result = exchange_child_io(
        &mut child,
        &mut parent,
        stdin_bytes,
        Instant::now() + timeout,
    );
    if result.is_err() {
        drop(child.kill());
        drop(child.wait());
    }
    result
}

const CHILD_INPUT_ERROR: ControlError = ("502 Bad Gateway", "simctl_stdin_failed");
const CHILD_OUTPUT_ERROR: ControlError = ("502 Bad Gateway", "simctl_stdout_failed");
const CHILD_POLL: Duration = Duration::from_millis(5);

// A single nonblocking socket drains output while supplying input. Descendants
// retaining the child's descriptors cannot pin a reader thread past the deadline.
fn exchange_child_io(
    child: &mut std::process::Child,
    socket: &mut UnixStream,
    mut input: Option<&[u8]>,
    deadline: Instant,
) -> Result<Vec<u8>, ControlError> {
    let mut output = Vec::new();
    let mut buf = [0_u8; 16384];
    let mut eof = false;
    while Instant::now() < deadline {
        let mut progress = false;
        if let Some(bytes) = input {
            match socket.write(bytes) {
                Ok(n) if n == bytes.len() => {
                    socket
                        .shutdown(Shutdown::Write)
                        .map_err(|_| CHILD_INPUT_ERROR)?;
                    input = None;
                }
                Ok(0) => return Err(CHILD_INPUT_ERROR),
                Ok(n) => {
                    input = bytes.get(n..);
                    progress = true;
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => return Err(CHILD_INPUT_ERROR),
            }
        }
        if !eof {
            match socket.read(&mut buf) {
                Ok(0) => eof = true,
                Ok(n) => {
                    output.extend_from_slice(buf.get(..n).ok_or(CHILD_OUTPUT_ERROR)?);
                    progress = true;
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(_) => return Err(CHILD_OUTPUT_ERROR),
            }
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|_| ("502 Bad Gateway", "simctl_wait_failed"))?
        {
            if !status.success() {
                return Err(("502 Bad Gateway", "simctl_failed"));
            }
            if eof && input.is_none() {
                return Ok(output);
            }
        }
        if !progress {
            thread::sleep(CHILD_POLL.min(deadline.saturating_duration_since(Instant::now())));
        }
    }
    Err(("504 Gateway Timeout", "simctl_timeout"))
}

/// Foreground-app payload returned by `GET /foreground` (`bundleId: null` on the home screen).
#[derive(Debug, Serialize, PartialEq, Eq)]
struct ForegroundResp {
    #[serde(rename = "bundleId")]
    bundle_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u64>,
}

/// Validate simctl's `{"bundleId":..,"pid":..}` / `{"bundleId":null}` / `null` output.
fn parse_foreground(stdout: &[u8]) -> Option<ForegroundResp> {
    let value: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    if value.is_null() {
        return Some(ForegroundResp {
            bundle_id: None,
            pid: None,
        });
    }
    let obj = value.as_object()?;
    let bundle_id = match obj.get("bundleId")? {
        serde_json::Value::Null => None,
        serde_json::Value::String(id) if !id.is_empty() => Some(id.clone()),
        _ => return None,
    };
    let pid = match obj.get("pid") {
        None | Some(serde_json::Value::Null) => None,
        Some(raw) => Some(raw.as_u64()?),
    };
    Some(ForegroundResp { bundle_id, pid })
}

fn handle_foreground(resp: &mut HttpResponder<'_>, ctx: &ServeCtx) -> bool {
    let Some(ctrl) = ctx.control.as_ref() else {
        return resp.json_status(
            "501 Not Implemented",
            &ErrorResp {
                error: "control_unconfigured",
            },
        );
    };
    match run_simctl_frontmost(ctrl, SIMCTL_FOREGROUND_TIMEOUT) {
        Ok(stdout) => match parse_foreground(&stdout) {
            Some(fg) => resp.json_ok(&fg),
            None => resp.json_status(
                "502 Bad Gateway",
                &ErrorResp {
                    error: "invalid_foreground_response",
                },
            ),
        },
        Err(status_and_err) => resp.control_err(status_and_err),
    }
}

fn handle_audio_pcm_stream(writer: &mut dyn BidirStream, ctx: &ServeCtx) {
    let Some(audio) = ctx.audio.as_ref() else {
        write_json_status(
            writer,
            "503 Service Unavailable",
            &ErrorResp {
                error: "audio_unconfigured",
            },
        );
        return;
    };
    let rx = audio.subscribe();
    let hdr = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: application/octet-stream\r\n",
        "Cache-Control: no-cache\r\n",
        "Connection: close\r\n\r\n"
    );
    if writer.write_all(hdr.as_bytes()).is_err() || writer.flush().is_err() {
        return;
    }
    while !ctx.shutdown.load(Ordering::Relaxed) {
        match rx.recv_timeout(WAIT_TICK) {
            Ok(chunk) => {
                if writer.write_all(&chunk).is_err() || writer.flush().is_err() {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if idle_stream_closed(writer) {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn handle_audio_opus_stream(writer: &mut dyn BidirStream, ctx: &ServeCtx) {
    let Some(audio) = ctx.audio.as_ref() else {
        write_json_status(
            writer,
            "503 Service Unavailable",
            &ErrorResp {
                error: "audio_unconfigured",
            },
        );
        return;
    };
    let Ok(mut ogg) = OggOpusStreamer::try_new(0x7873_696d) else {
        write_json_status(
            writer,
            "503 Service Unavailable",
            &ErrorResp {
                error: "libopus_unavailable",
            },
        );
        return;
    };
    let rx = audio.subscribe();
    let hdr = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: audio/ogg; codecs=opus\r\n",
        "Cache-Control: no-cache\r\n",
        "Connection: close\r\n\r\n"
    );
    let init_pages = ogg.take_stream_headers();
    if writer.write_all(hdr.as_bytes()).is_err()
        || writer.write_all(&init_pages).is_err()
        || writer.flush().is_err()
    {
        return;
    }
    while !ctx.shutdown.load(Ordering::Relaxed) {
        match rx.recv_timeout(WAIT_TICK) {
            Ok(chunk) => {
                let Ok(pages) = ogg.push_f32le_pcm(&chunk) else {
                    continue;
                };
                if !pages.is_empty()
                    && (writer.write_all(&pages).is_err() || writer.flush().is_err())
                {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if idle_stream_closed(writer) {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

// Streaming is the last response on the connection. A static display or
// silent device may produce no writes to reveal a disconnected peer.
fn idle_stream_closed(stream: &mut dyn BidirStream) -> bool {
    const PROBE_TIMEOUT: Duration = Duration::from_millis(1);
    if stream.set_read_timeout_opt(Some(PROBE_TIMEOUT)).is_err() {
        return true;
    }
    match stream.read(&mut [0]) {
        Err(e) => !matches!(
            e.kind(),
            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
        ),
        Ok(n) => n == 0,
    }
}

fn handle_mjpeg_stream(writer: &mut dyn BidirStream, req: &HttpRequest, ctx: &ServeCtx) {
    let Ok(display_id) = parse_display_id(&req.query) else {
        write_json_status(
            writer,
            "400 Bad Request",
            &ErrorResp {
                error: "invalid_display_id",
            },
        );
        return;
    };
    let hdr = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: multipart/x-mixed-replace; boundary=xsimframe\r\n",
        "Cache-Control: no-cache\r\n",
        "Connection: close\r\n\r\n"
    );
    if writer.write_all(hdr.as_bytes()).is_err() || writer.flush().is_err() {
        return;
    }
    let mut last_seq = 0_u64;
    let mut shm_reader = ShmFrameReader::new();
    let mut jpeg = Vec::with_capacity(128 * 1024);
    let mut part_hdr = String::with_capacity(96);
    while !ctx.shutdown.load(Ordering::Relaxed) {
        let Some(frame) =
            ctx.store
                .wait_next_for_display_into(display_id, last_seq, WAIT_TICK, &mut shm_reader)
        else {
            if idle_stream_closed(writer) {
                break;
            }
            continue;
        };
        let view = frame.as_view();
        last_seq = view.seq;
        if encode_bgra_to_jpeg_into_view(view, &ctx.ffmpeg_bin, &mut jpeg).is_err() {
            continue;
        }
        part_hdr.clear();
        if write!(
            &mut part_hdr,
            "--xsimframe\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
            jpeg.len()
        )
        .is_err()
        {
            continue;
        }
        if writer.write_all(part_hdr.as_bytes()).is_err()
            || writer.write_all(&jpeg).is_err()
            || writer.write_all(b"\r\n").is_err()
            || writer.flush().is_err()
        {
            break;
        }
    }
}

/// Per-connection `XSF0` video pump: paced frames, keyframe requests, and `H.264` encoding.
struct VideoPump {
    display_id: u32,
    h264: Option<H264StreamEncoder>,
    pacer: FramePacer,
    last_seq: u64,
    last_kf_gen: u64,
    shm_reader: ShmFrameReader,
    payload: Vec<u8>,
}

impl VideoPump {
    fn new(codec: VideoCodec, display_id: u32, fps: u32, ctx: &ServeCtx) -> Self {
        Self {
            display_id,
            h264: (codec == VideoCodec::AvccH264).then(|| {
                H264StreamEncoder::with_preference_and_fps(ctx.options.codec_preference, fps)
            }),
            pacer: FramePacer::new(fps, Instant::now()),
            last_seq: 0,
            last_kf_gen: ctx.store.keyframe_gen(),
            shm_reader: ShmFrameReader::new(),
            payload: Vec::new(),
        }
    }

    /// Wait up to [`WAIT_TICK`] for the next paced packet (`None` = nothing to send yet).
    ///
    /// A pending keyframe request always bypasses the frame-interval throttle.
    fn next_packet(&mut self, ctx: &ServeCtx) -> Option<VideoPacket<'_>> {
        // Wait before materializing a SHM slot so throttled frames never copy pixels.
        let remaining = self.pacer.remaining(Instant::now());
        if !remaining.is_zero()
            && !ctx
                .store
                .wait_keyframe_after(self.last_kf_gen, remaining.min(WAIT_TICK))
        {
            return None;
        }
        let (frame, force_idr) = ctx.store.wait_next_or_keyframe_into(
            self.display_id,
            self.last_seq,
            self.last_kf_gen,
            WAIT_TICK,
            &mut self.shm_reader,
        )?;
        let view = frame.as_view();
        let generation = ctx.store.keyframe_gen();
        let Ok((packet, backend)) = encode_xsf0_packet(
            view,
            self.h264.as_mut(),
            &ctx.ffmpeg_bin,
            force_idr,
            &mut self.payload,
        ) else {
            self.last_seq = view.seq;
            // A pending IDR will bypass the pacer again on retry. Bound the
            // failure rate even if the codec is persistently unavailable.
            let _shutdown = ctx.store.wait_shutdown(WAIT_TICK);
            return None;
        };
        let Some(packet) = packet else {
            // Keep the sequence and any IDR pending. Retry at the normal
            // cadence even if the display never publishes another update.
            let _shutdown = ctx
                .store
                .wait_shutdown(self.pacer.interval().min(WAIT_TICK));
            return None;
        };
        self.last_seq = view.seq;
        if let Some(kind) = backend {
            ctx.sessions.record_h264_backend(kind);
        }
        if force_idr {
            self.last_kf_gen = generation;
        }
        let now = Instant::now();
        self.pacer.mark_emitted(now);
        if backend == Some(H264BackendKind::Openh264) {
            let bitrate = crate::codec_ffi::openh264::target_bitrate(view.width, view.height);
            self.pacer
                .charge_payload(now, packet.payload.len(), bitrate);
        }
        Some(packet)
    }
}

fn handle_xsf0_stream(writer: &mut dyn BidirStream, req: &HttpRequest, ctx: &ServeCtx) {
    let Ok(display_id) = parse_display_id(&req.query) else {
        write_json_status(
            writer,
            "400 Bad Request",
            &ErrorResp {
                error: "invalid_display_id",
            },
        );
        return;
    };
    let Some(codec) = parse_video_codec(&req.query, "codec", VideoCodec::Mjpeg) else {
        write_json_status(
            writer,
            "400 Bad Request",
            &ErrorResp {
                error: "unsupported_codec",
            },
        );
        return;
    };
    let Ok(fps) = parse_stream_fps(query_param(&req.query, "fps"), ctx.options.target_fps) else {
        write_json_status(
            writer,
            "400 Bad Request",
            &ErrorResp {
                error: "invalid_fps",
            },
        );
        return;
    };
    if codec == VideoCodec::AvccH264 {
        writer.limit_unsent_video();
    }
    let hdr = concat!(
        "HTTP/1.1 200 OK\r\n",
        "Content-Type: application/octet-stream\r\n",
        "Cache-Control: no-cache\r\n",
        "Connection: close\r\n\r\n"
    );
    if writer.write_all(hdr.as_bytes()).is_err() || writer.flush().is_err() {
        return;
    }
    let mut pump = VideoPump::new(codec, display_id, fps, ctx);
    while !ctx.shutdown.load(Ordering::Relaxed) {
        let start = Instant::now();
        let Some(pkt) = pump.next_packet(ctx) else {
            if start.elapsed() >= WAIT_TICK && idle_stream_closed(writer) {
                break;
            }
            continue;
        };
        if pkt.write_to(writer, false).is_err() {
            break;
        }
    }
}

/// Validated `/ws` upgrade parameters.
struct WsParams<'a> {
    display_id: u32,
    sec_key: &'a str,
    video_codec: Option<VideoCodec>,
    fps: u32,
}

fn parse_ws_params(req: &HttpRequest, default_fps: u32) -> Result<WsParams<'_>, &'static str> {
    let display_id = parse_display_id(&req.query)?;
    let sec_key = req
        .headers
        .get("sec-websocket-key")
        .ok_or("missing_ws_key")?;
    let video_codec = match query_param(&req.query, "video") {
        None => None,
        Some("mjpeg") => Some(VideoCodec::Mjpeg),
        Some("h264") => Some(VideoCodec::AvccH264),
        Some(_) => return Err("unsupported_codec"),
    };
    let fps = parse_stream_fps(query_param(&req.query, "fps"), default_fps)?;
    Ok(WsParams {
        display_id,
        sec_key,
        video_codec,
        fps,
    })
}

fn handle_websocket(
    mut reader: BufReader<RequestReader>,
    mut writer: Box<dyn BidirStream>,
    req: &HttpRequest,
    ctx: &ServeCtx,
) {
    if ctx.options.auth.watch_only && !is_video_request(req) {
        write_json_status(
            &mut writer,
            "403 Forbidden",
            &ErrorResp {
                error: "watch_only",
            },
        );
        return;
    }
    let params = match parse_ws_params(req, ctx.options.target_fps) {
        Ok(params) => params,
        Err(error) => {
            write_json_status(&mut writer, "400 Bad Request", &ErrorResp { error });
            return;
        }
    };
    let WsParams {
        display_id,
        sec_key,
        video_codec,
        fps,
    } = params;
    if video_codec == Some(VideoCodec::AvccH264) {
        writer.limit_unsent_video();
    }
    let accept = compute_ws_accept(sec_key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if writer.write_all(resp.as_bytes()).is_err() || writer.flush().is_err() {
        return;
    }
    if reader
        .get_ref()
        .stream
        .set_read_timeout_opt(Some(WAIT_TICK))
        .is_err()
    {
        return;
    }

    let writer_shared = Arc::new(Mutex::new(writer));
    let ws_stop = Arc::new(AtomicBool::new(false));
    let video_thread = video_codec.map(|codec| {
        let ctx_c = ctx.clone();
        let w_c = Arc::clone(&writer_shared);
        let stop_c = Arc::clone(&ws_stop);
        thread::spawn(move || ws_video_loop(&w_c, codec, (display_id, fps), &ctx_c, &stop_c))
    });

    ws_input_loop(&mut reader, &writer_shared, ctx, &ws_stop);
    ws_stop.store(true, Ordering::SeqCst);
    if let Some(handle) = video_thread {
        handle.join().ok();
    }
}

fn ws_video_loop(
    writer: &Mutex<Box<dyn BidirStream>>,
    codec: VideoCodec,
    (display_id, fps): (u32, u32),
    ctx: &ServeCtx,
    ws_stop: &AtomicBool,
) {
    let mut pump = VideoPump::new(codec, display_id, fps, ctx);
    while !ws_stop.load(Ordering::Relaxed) && !ctx.shutdown.load(Ordering::Relaxed) {
        let Some(pkt) = pump.next_packet(ctx) else {
            continue;
        };
        let mut guard = writer.lock().unwrap_or_else(PoisonError::into_inner);
        if pkt.write_to(&mut **guard, true).is_err() {
            ws_stop.store(true, Ordering::SeqCst);
            break;
        }
    }
}

fn ws_input_loop(
    reader: &mut BufReader<RequestReader>,
    writer: &Mutex<Box<dyn BidirStream>>,
    ctx: &ServeCtx,
    ws_stop: &AtomicBool,
) {
    while !ws_stop.load(Ordering::Relaxed) && !ctx.shutdown.load(Ordering::Relaxed) {
        match read_ws_frame(reader, MAX_BODY_BYTES) {
            Ok(frame) => match frame.opcode {
                WsOpcode::Binary | WsOpcode::Text if ctx.options.auth.watch_only => {
                    let mut guard = writer.lock().unwrap_or_else(PoisonError::into_inner);
                    ws_stop.store(true, Ordering::SeqCst);
                    write_ws_frame(&mut **guard, WsOpcode::Close, &1008_u16.to_be_bytes()).ok();
                    break;
                }
                WsOpcode::Binary => {
                    if let Ok(ev) = InputEvent::decode(&frame.payload) {
                        ctx.input.forward_event(ev).ok();
                    }
                }
                WsOpcode::Ping => {
                    let mut guard = writer.lock().unwrap_or_else(PoisonError::into_inner);
                    if write_ws_frame(&mut **guard, WsOpcode::Pong, &frame.payload).is_err() {
                        break;
                    }
                }
                WsOpcode::Close => {
                    let mut guard = writer.lock().unwrap_or_else(PoisonError::into_inner);
                    write_ws_frame(&mut **guard, WsOpcode::Close, &[]).ok();
                    break;
                }
                WsOpcode::Continuation | WsOpcode::Text | WsOpcode::Pong => {}
            },
            Err(err)
                if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut => {}
            Err(_) => break,
        }
    }
}

fn encode_xsf0_packet<'a>(
    frame: FrameView<'_>,
    h264: Option<&mut H264StreamEncoder>,
    ffmpeg_bin: &Path,
    force_idr: bool,
    payload: &'a mut Vec<u8>,
) -> Result<(Option<VideoPacket<'a>>, Option<H264BackendKind>), String> {
    let (codec, backend) = if let Some(encoder) = h264 {
        let kind = encoder.encode_into(frame, force_idr, payload)?;
        if payload.is_empty() {
            return Ok((None, Some(kind)));
        }
        (VideoCodec::AvccH264, Some(kind))
    } else {
        encode_bgra_to_jpeg_into_view(frame, ffmpeg_bin, payload)?;
        (VideoCodec::Mjpeg, None)
    };
    let header = FrameHeader {
        codec,
        width: frame.width,
        height: frame.height,
        seq: frame.seq,
        payload_len: u32::try_from(payload.len()).map_err(|_| "payload exceeds u32")?,
    }
    .encode()
    .map_err(|e| e.to_string())?;
    Ok((Some(VideoPacket { header, payload }), backend))
}

struct VideoPacket<'a> {
    header: [u8; FRAME_HEADER_LEN],
    payload: &'a [u8],
}

impl VideoPacket<'_> {
    fn write_to(&self, writer: &mut dyn Write, websocket: bool) -> io::Result<()> {
        if websocket {
            write_ws_header(
                writer,
                WsOpcode::Binary,
                self.header.len() + self.payload.len(),
            )?;
        }
        let mut parts = [IoSlice::new(&self.header), IoSlice::new(self.payload)];
        let mut slices = parts.as_mut_slice();
        while !slices.is_empty() {
            match writer.write_vectored(slices) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(written) => IoSlice::advance_slices(&mut slices, written),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        writer.flush()
    }
}

fn parse_video_codec(query: &str, key: &str, default_codec: VideoCodec) -> Option<VideoCodec> {
    match query_param(query, key) {
        None => Some(default_codec),
        Some("mjpeg") => Some(VideoCodec::Mjpeg),
        Some("h264") => Some(VideoCodec::AvccH264),
        Some(_) => None,
    }
}

fn parse_display_id(query: &str) -> Result<u32, &'static str> {
    match query_param(query, "display_id") {
        None | Some("") => Ok(0),
        Some(raw) => raw.parse::<u32>().map_err(|_| "invalid_display_id"),
    }
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(v);
        }
    }
    None
}

/// Read one request. `None` means that the peer closed the connection between requests.
///
/// # Errors
/// Returns `InvalidData` for a malformed request, `FileTooLarge` for an oversized body, and
/// otherwise the error of the connection.
pub fn parse_http_request<R: Read>(reader: &mut BufReader<R>) -> io::Result<Option<HttpRequest>> {
    let Some(mut request) = parse_http_head(reader)? else {
        return Ok(None);
    };
    read_http_body(reader, &mut request)?;
    Ok(Some(request))
}

/// Read one request up to its body, which stays empty. `None` means that the peer closed the
/// connection between requests.
///
/// # Errors
/// Returns `InvalidData` for a malformed request, and otherwise the error of the connection.
pub fn parse_http_head<R: Read>(reader: &mut BufReader<R>) -> io::Result<Option<HttpRequest>> {
    let req_line = read_http_line(reader)?;
    if req_line.is_empty() {
        return Ok(None);
    }
    let mut parts = req_line.trim_end_matches(['\r', '\n']).split_whitespace();
    let (Some(method), Some(target), Some(_ver)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "malformed HTTP request line",
        ));
    };
    let (path, query) = target.split_once('?').map_or((target, ""), |(p, q)| (p, q));
    Ok(Some(HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        headers: parse_headers(reader)?,
        body: Vec::new(),
    }))
}

/// Read the body that belongs to the head in `request`.
///
/// # Errors
/// Returns `InvalidData` for an unreadable length, `FileTooLarge` for an oversized body, and
/// otherwise the error of the connection.
pub fn read_http_body<R: Read>(
    reader: &mut BufReader<R>,
    request: &mut HttpRequest,
) -> io::Result<()> {
    let content_len = request
        .headers
        .get("content-length")
        .map_or(Ok(0), |v| v.parse::<usize>())
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "invalid content length"))?;
    let limit = if request.method == "POST" && request.path == "/audio/mic/pcm" {
        MAX_UPLOAD_BYTES
    } else {
        MAX_BODY_BYTES
    };
    if content_len > limit {
        return Err(io::Error::new(ErrorKind::FileTooLarge, "body too large"));
    }
    request.body = vec![0_u8; content_len];
    reader.read_exact(&mut request.body)
}

fn read_http_line(reader: &mut impl BufRead) -> io::Result<String> {
    let mut line = String::new();
    reader.take(MAX_LINE_BYTES as u64).read_line(&mut line)?;
    if !line.is_empty() && !line.ends_with('\n') {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "long or incomplete HTTP line",
        ));
    }
    Ok(line)
}

fn parse_headers<R: Read>(reader: &mut BufReader<R>) -> io::Result<BTreeMap<String, String>> {
    let mut headers = BTreeMap::new();
    let mut count = 0_usize;
    while count < MAX_HEADER_LINES {
        let line = read_http_line(reader)?;
        if line == "\r\n" || line == "\n" {
            return Ok(headers);
        }
        if line.is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "incomplete HTTP headers",
            ));
        }
        if let Some((name, val)) = line.trim_end_matches(['\r', '\n']).split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_owned());
        }
        count = count.saturating_add(1);
    }
    Err(io::Error::new(
        ErrorKind::InvalidData,
        "too many HTTP headers",
    ))
}

fn write_json_status<T: Serialize>(writer: &mut dyn Write, status: &str, body: &T) {
    let json = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let _ = write_http_bytes_mode(writer, status, "application/json", &json, false);
}

/// Write a whole response. Returns whether the peer took it.
pub fn write_http_bytes_mode(
    writer: &mut dyn Write,
    status: &str,
    content_type: &str,
    body: &[u8],
    keep_alive: bool,
) -> bool {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let hdr = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n",
        body.len()
    );
    writer.write_all(hdr.as_bytes()).is_ok()
        && writer.write_all(body).is_ok()
        && writer.flush().is_ok()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn tcp_responses_do_not_wait_for_header_ack() -> io::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let _client = TcpStream::connect(listener.local_addr()?)?;
        let (stream, _) = listener.accept()?;
        configure_tcp_stream(&stream)?;
        assert!(stream.nodelay()?);
        Ok(())
    }

    struct PumpFile(PathBuf);

    impl Drop for PumpFile {
        fn drop(&mut self) {
            drop(std::fs::remove_file(&self.0));
        }
    }

    fn video_ctx(tag: &str) -> io::Result<(ServeCtx, PumpFile)> {
        let ctx = ServeCtx {
            sessions: Arc::default(),
            store: Arc::default(),
            input: Arc::default(),
            a11y: None,
            audio: None,
            webinspector: None,
            net_proxy: None,
            shutdown: Arc::default(),
            ffmpeg_bin: Arc::from(Path::new("unused")),
            control: None,
            options: ServeOptions::default(),
            http_addr: None,
        };
        let path = PathBuf::from(format!("/tmp/xsim-pump-{tag}-{}.shm", std::process::id()));
        let mut file = std::fs::File::create_new(&path)?;
        let guard = PumpFile(path);
        file.write_all(&crate::frame_store::test_ring_header(64 * 64 * 4, 7, 0, 64))?;
        file.write_all(&[0x7f; 64 * 64 * 4])?;
        ctx.store.publish_shm_slot(
            crate::frame_store::ShmSlotMeta {
                shm_path: guard.0.clone(),
                shm_gen: 1,
                offset: 64,
                payload_len: 64 * 64 * 4,
                seq: 7,
                width: 64,
                height: 64,
                bytes_per_row: 256,
                pixel_format: crate::ingest::XSIM_FRAME_BGRA,
                received_at: Instant::now(),
            },
            0,
        );
        Ok((ctx, guard))
    }

    #[test]
    fn silent_audio_disconnect_releases_the_http_session() -> io::Result<()> {
        let (mut ctx, _file) = video_ctx("silent-audio")?;
        ctx.audio = Some(Arc::new(AudioServer::new(
            crate::config::AudioBackendKind::Null,
        )));
        for path in ["/audio.pcm", "/audio.opus"] {
            let (mut client, server) = UnixStream::pair()?;
            client.set_read_timeout(Some(Duration::from_secs(2)))?;
            spawn_connection(Box::new(server), &ctx);
            write!(client, "GET {path} HTTP/1.1\r\n\r\n")?;
            let mut status = String::new();
            BufReader::new(&client).read_line(&mut status)?;
            assert!(status.starts_with("HTTP/1.1 200"), "{status}");
            assert_eq!(ctx.sessions.sockets.lock().unwrap().len(), 1);
            drop(client);
            ctx.sessions.wait_drained_for(WAIT_TICK * 6);
            assert!(ctx.sessions.sockets.lock().unwrap().is_empty(), "{path}");
        }
        Ok(())
    }

    #[test]
    fn paced_video_skips_shm_until_due_and_bounds_the_wait() -> io::Result<()> {
        let (ctx, _file) = video_ctx("paced")?;
        let mut pump = VideoPump::new(VideoCodec::Mjpeg, 0, 1, &ctx);
        let empty = pump.shm_reader.scratch_ptr();
        pump.pacer.mark_emitted(Instant::now());
        assert!(pump.next_packet(&ctx).is_none());
        assert!(!pump.pacer.remaining(Instant::now()).is_zero());
        assert_eq!(pump.shm_reader.maps_opened(), 0);
        assert_eq!(pump.shm_reader.scratch_ptr(), empty);
        assert_eq!(pump.last_seq, 0);

        pump.pacer = FramePacer::new(1, Instant::now());
        assert!(pump.next_packet(&ctx).is_some());
        assert_eq!(pump.shm_reader.maps_opened(), 1);
        assert_ne!(pump.shm_reader.scratch_ptr(), empty);
        assert_eq!(pump.last_seq, 7);
        assert_eq!(ctx.sessions.last_h264_backend(), None);
        Ok(())
    }

    #[test]
    fn idr_wakes_paced_video_in_the_same_call_and_can_reuse_a_static_frame() -> io::Result<()> {
        // The first packet includes codec initialization on cold CI workers.
        const ENCODER_STARTUP_LIMIT: Duration = Duration::from_secs(5);
        let (ctx, _file) = video_ctx("idr")?;
        let mut pump = VideoPump::new(VideoCodec::AvccH264, 0, 1, &ctx);
        pump.pacer.mark_emitted(Instant::now());
        let store = Arc::clone(&ctx.store);
        let request = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            store.request_keyframe()
        });
        let start = Instant::now();
        assert!(pump.next_packet(&ctx).is_some());
        assert!(start.elapsed() < ENCODER_STARTUP_LIMIT);
        assert_eq!(pump.last_kf_gen, request.join().unwrap());
        assert_eq!(pump.last_seq, 7);
        assert_eq!(pump.shm_reader.maps_opened(), 1);

        let generation = ctx.store.request_keyframe();
        assert!(pump.next_packet(&ctx).is_some());
        assert_eq!(pump.last_kf_gen, generation);
        assert_eq!(pump.last_seq, 7);
        Ok(())
    }

    #[test]
    fn inverse_rotation_preserves_edges_and_clamps_before_subtraction() {
        use DisplayOrientation::{LandscapeLeft, LandscapeRight, Portrait, PortraitUpsideDown};
        for (orientation, point, corner) in [
            (Portrait, (1200, 3400), (10_000, 0)),
            (PortraitUpsideDown, (8800, 6600), (0, 10_000)),
            (LandscapeRight, (3400, 8800), (0, 0)),
            (LandscapeLeft, (6600, 1200), (10_000, 10_000)),
        ] {
            assert_eq!(orientation.transform_viewport_bp(1200, 3400), point);
            assert_eq!(orientation.transform_viewport_bp(u16::MAX, 0), corner);
        }
    }

    #[test]
    fn failed_swipe_releases_last_successful_point_and_preserves_first_error() {
        let timing = SwipeTiming::new(Some(20), Some(40));
        for (failure, last) in [(1, None), (2, Some(0)), (3, Some(500)), (4, Some(1000))] {
            let mut events = Vec::new();
            let result = timing.send(
                |event| {
                    events.push(event);
                    if events.len() == failure {
                        Err("first failure".into())
                    } else if matches!(event, InputEvent::TouchUp { .. }) {
                        Err("cleanup failed".into())
                    } else {
                        Ok(1)
                    }
                },
                (0, 200),
                (1000, 200),
                2,
            );
            assert_eq!(result.unwrap_err(), "first failure");
            if let Some(x_norm_bp) = last {
                assert_eq!(events.len(), failure + 1);
                assert_eq!(
                    events.last(),
                    Some(&InputEvent::TouchUp {
                        x_norm_bp,
                        y_norm_bp: 200
                    })
                );
            } else {
                assert_eq!(events.len(), 1);
            }
        }
    }

    #[test]
    fn swipe_timing_defaults_and_clamps_before_scheduling() {
        for (duration, hold, expected_ms, expected_hold) in [
            (None, None, 220, 0),
            (Some(0), Some(0), 20, 0),
            (Some(250), Some(41), 250, 41),
            (Some(u64::MAX), Some(u64::MAX), 5000, 3000),
        ] {
            let timing = SwipeTiming::new(duration, hold);
            assert_eq!(timing.duration, Duration::from_millis(expected_ms));
            assert_eq!(timing.hold, Duration::from_millis(expected_hold));
        }
    }

    fn mock_ctrl(tag: &str, body: &str) -> (SimctlControlConfig, PathBuf) {
        let root = PathBuf::from(format!("/tmp/xsim-serve-http-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).unwrap();
        let bin = root.join("mock-xsim.sh");
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        crate::test_support::make_executable(&bin).unwrap();
        let ctrl = SimctlControlConfig {
            simctl_bin: bin,
            udid: "22222222-2222-2222-2222-222222222222".to_owned(),
            state_dir: root.join("state"),
            runtimes_dir: root.join("runtimes"),
            engine: "podman".to_owned(),
        };
        (ctrl, root)
    }

    #[test]
    fn parse_foreground_accepts_app_home_and_rejects_garbage() {
        let app = parse_foreground(br#"{"bundleId":"com.apple.mobilesafari","pid":123}"#).unwrap();
        assert_eq!(app.bundle_id.as_deref(), Some("com.apple.mobilesafari"));
        assert_eq!(app.pid, Some(123));
        let no_pid = parse_foreground(br#"{"bundleId":"com.example.app"}"#).unwrap();
        assert_eq!(
            (no_pid.bundle_id.as_deref(), no_pid.pid),
            (Some("com.example.app"), None)
        );
        for home in [&b"null\n"[..], br#"{"bundleId":null}"#] {
            let fg = parse_foreground(home).unwrap();
            assert_eq!((fg.bundle_id, fg.pid), (None, None));
        }
        for bad in [
            &b""[..],
            b"not json",
            b"[]",
            br#"{"pid":1}"#,
            br#"{"bundleId":7}"#,
            br#"{"bundleId":"","pid":1}"#,
            br#"{"bundleId":"a","pid":"x"}"#,
        ] {
            assert!(
                parse_foreground(bad).is_none(),
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn frontmost_runs_internal_verb_without_simctl_subcommand_and_maps_failures() {
        assert_eq!(SIMCTL_FOREGROUND_TIMEOUT, SIMCTL_CONTROL_TIMEOUT);
        let (ctrl, root) = mock_ctrl(
            "fg",
            "printf '%s|%s|%s\\n' \"$XSIM_STATE_DIR\" \"$XSIM_RUNTIMES_DIR\" \"$*\" >&2\necho '{\"bundleId\":\"com.a.b\",\"pid\":9}'",
        );
        let out = run_simctl_frontmost(&ctrl, SIMCTL_FOREGROUND_TIMEOUT).unwrap();
        assert_eq!(parse_foreground(&out).unwrap().pid, Some(9));

        let (failing, root_f) = mock_ctrl("fg-fail", "exit 3");
        assert_eq!(
            run_simctl_frontmost(&failing, SIMCTL_FOREGROUND_TIMEOUT),
            Err(("502 Bad Gateway", "simctl_failed"))
        );
        let (slow, root_s) = mock_ctrl("fg-slow", "sleep 5");
        let t0 = Instant::now();
        assert_eq!(
            run_simctl_frontmost(&slow, Duration::from_millis(200)),
            Err(("504 Gateway Timeout", "simctl_timeout"))
        );
        assert!(t0.elapsed() < Duration::from_secs(3));
        let missing = SimctlControlConfig {
            simctl_bin: root.join("absent"),
            ..ctrl
        };
        assert_eq!(
            run_simctl_frontmost(&missing, Duration::from_secs(1)),
            Err(("502 Bad Gateway", "simctl_spawn_failed"))
        );
        for dir in [root, root_f, root_s] {
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn named_gestures_cover_control_center_and_back_edge_thresholds() {
        let cc = Swipe::named("control-center").unwrap();
        assert!(cc.from_x >= 0.85 && cc.from_y <= 0.05);
        assert!(cc.to_y >= 0.30);
        assert_eq!(cc.hold_ms, Some(0));

        let nc = Swipe::named("notification-center").unwrap();
        assert!(nc.from_y <= 0.05 && nc.to_y >= 0.40);
        assert_eq!(nc.hold_ms, Some(0));

        let back = Swipe::named("back").unwrap();
        assert!(back.from_x <= 0.01);
        assert!(back.to_x >= 0.70);
        assert_eq!(back.hold_ms, Some(0));

        assert!(Swipe::named("home").is_err());
        assert!(Swipe::named("app-switcher").is_err());
        assert!(Swipe::named("unknown").is_err());
    }

    #[test]
    fn chord_releases_shift_and_command_even_if_tap_and_cleanup_fail() {
        for modifier in [0xe1, 0xe3] {
            let mut sent = Vec::new();
            let result = send_chord(
                Some(modifier),
                |usage, down| {
                    sent.push((usage, down));
                    if down { Ok(1) } else { Err(INVALID_INPUT) }
                },
                || Err(INPUT_UNAVAILABLE),
            );
            assert_eq!(result, Err(INPUT_UNAVAILABLE));
            assert_eq!(sent, [(modifier, true), (modifier, false)]);
        }
    }

    #[test]
    fn idr_generation_survives_encode_failure() -> io::Result<()> {
        let (mut ctx, _file) = video_ctx("failed-idr")?;
        ctx.options.codec_preference = crate::codec_ffi::CodecPreference::Openh264;
        let mut pump = VideoPump::new(VideoCodec::AvccH264, 0, 1, &ctx);
        let generation = ctx.store.request_keyframe();
        let mut frame = (*ctx.store.latest().unwrap()).clone();
        let stride = frame.bytes_per_row;
        frame.bytes_per_row = 1;
        ctx.store.publish(frame.clone(), 0);
        assert!(pump.next_packet(&ctx).is_none());
        assert_eq!(ctx.sessions.last_h264_backend(), None);
        assert_eq!(pump.last_kf_gen, 0);
        frame.bytes_per_row = stride;
        ctx.store.publish(frame, 0);
        assert!(pump.next_packet(&ctx).is_some());
        assert_eq!(ctx.sessions.last_h264_backend(), Some("openh264"));
        assert_eq!(pump.last_kf_gen, generation);
        Ok(())
    }

    #[test]
    fn video_permits_and_last_backend_have_independent_lifetimes() {
        let sessions = Sessions::default();
        assert_eq!(sessions.active_video_streams(), 0);
        assert_eq!(sessions.last_h264_backend(), None);
        let video = sessions.video().unwrap();
        assert_eq!(sessions.active_video_streams(), 1);
        for kind in [
            H264BackendKind::Nvenc,
            H264BackendKind::Vaapi,
            H264BackendKind::Openh264,
        ] {
            sessions.record_h264_backend(kind);
            assert_eq!(sessions.last_h264_backend(), Some(kind.as_str()));
        }
        drop(video);
        assert_eq!(sessions.active_video_streams(), 0);
        assert_eq!(sessions.last_h264_backend(), Some("openh264"));
    }

    #[test]
    fn shutdown_stops_waiting_for_a_stalled_worker() -> io::Result<()> {
        let sessions = Arc::new(Sessions::default());
        let (conn, _peer) = UnixStream::pair()?;
        let shutdown = AtomicBool::new(false);
        let permit = sessions.register(&conn, &shutdown).unwrap();
        let (release, stuck) = std::sync::mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let _permit = permit;
            let _released = stuck.recv_timeout(Duration::from_secs(3));
        });
        shutdown.store(true, Ordering::Release);
        sessions.cancel();
        let timeout = Duration::from_millis(20);
        let start = Instant::now();
        sessions.wait_drained_for(timeout);
        assert!(start.elapsed() >= timeout && start.elapsed() < Duration::from_secs(1));
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(sessions.sockets.lock().unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn session_limits_recover_on_drop_and_close_on_shutdown() -> io::Result<()> {
        let sessions = Arc::new(Sessions::default());
        let shutdown = AtomicBool::new(false);
        let (conn, mut peer) = UnixStream::pair()?;
        let mut permits = (0..MAX_HTTP_SESSIONS)
            .map(|_| sessions.register(&conn, &shutdown).unwrap())
            .collect::<Vec<_>>();
        assert!(matches!(
            sessions.register(&conn, &shutdown),
            Err(RegistrationError::Saturated)
        ));
        drop(permits.pop());
        assert!(sessions.register(&conn, &shutdown).is_ok());
        let mut videos = (0..MAX_VIDEO_SESSIONS)
            .map(|_| sessions.video().unwrap())
            .collect::<Vec<_>>();
        assert!(sessions.video().is_none());
        drop(videos.pop());
        assert!(sessions.video().is_some());
        shutdown.store(true, Ordering::Release);
        sessions.cancel();
        peer.set_read_timeout(Some(Duration::from_secs(1)))?;
        assert_eq!(peer.read(&mut [0])?, 0);
        assert!(matches!(
            sessions.register(&conn, &shutdown),
            Err(RegistrationError::Unavailable)
        ));
        drop(permits);
        sessions.wait_drained();
        Ok(())
    }

    #[test]
    fn request_and_header_lines_stop_at_limit_without_newline() {
        for prefix in ["", "GET / HTTP/1.1\r\n"] {
            let data = format!("{prefix}{}", "a".repeat(MAX_LINE_BYTES * 8));
            let mut reader = BufReader::with_capacity(1, io::Cursor::new(data.as_bytes()));
            assert!(
                matches!(parse_http_request(&mut reader), Err(e) if e.kind() == ErrorKind::InvalidData)
            );
            assert_eq!(
                reader.into_inner().position(),
                (prefix.len() + MAX_LINE_BYTES) as u64
            );
        }
    }

    #[test]
    fn expired_request_deadline_rejects_even_ready_bytes() -> io::Result<()> {
        let (conn, mut peer) = UnixStream::pair()?;
        peer.write_all(b"GET /health HTTP/1.1\r\n\r\n")?;
        let mut reader = RequestReader {
            stream: Box::new(conn),
            deadline: Some(Instant::now()),
        };
        assert_eq!(
            reader.read(&mut [0]).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        Ok(())
    }

    #[test]
    fn child_io_drains_large_duplex_payload_and_times_out_on_inherited_output() {
        let mut echo = Command::new("cat");
        echo.arg("-");
        let bytes = vec![42; 1024 * 1024];
        let output = run_child_with_timeout(echo, Some(&bytes), Duration::from_secs(3)).unwrap();
        assert_eq!(bytes, output);
        let mut inherited = Command::new("sh");
        inherited.args(["-c", "sleep 1 & exit 0"]);
        assert_eq!(
            run_child_with_timeout(inherited, None, Duration::from_millis(100)),
            Err(("504 Gateway Timeout", "simctl_timeout"))
        );
    }

    #[derive(Default)]
    struct ShortWriter {
        bytes: Vec<u8>,
        interrupted: bool,
    }

    impl Write for ShortWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let n = buf.len().min(3);
            self.bytes.extend_from_slice(&buf[..n]);
            Ok(n)
        }

        fn write_vectored(&mut self, slices: &[IoSlice<'_>]) -> io::Result<usize> {
            if !self.interrupted {
                self.interrupted = true;
                return Err(ErrorKind::Interrupted.into());
            }
            let before = self.bytes.len();
            self.bytes
                .extend(slices.iter().flat_map(|s| s.iter()).take(7));
            Ok(self.bytes.len() - before)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn short_vectored_writes_preserve_xsf0_and_websocket_boundaries() -> io::Result<()> {
        let packet = VideoPacket {
            header: [4; FRAME_HEADER_LEN],
            payload: &[7; 2048],
        };
        let mut plain = ShortWriter::default();
        packet.write_to(&mut plain, false)?;
        assert_eq!(&plain.bytes[..FRAME_HEADER_LEN], &packet.header);
        assert_eq!(&plain.bytes[FRAME_HEADER_LEN..], packet.payload);
        let mut ws = ShortWriter::default();
        packet.write_to(&mut ws, true)?;
        let decoded = read_ws_frame(&mut ws.bytes.as_slice(), 4096)?;
        assert_eq!(decoded.payload, plain.bytes);
        Ok(())
    }
}
