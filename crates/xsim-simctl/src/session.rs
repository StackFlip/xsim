//! Live container/daemon session lifecycle (`boot`, `shutdown`, `bootstatus`, `screenshot`, `spawn`, `launch`, `install`).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use xsim_core::env::XsimPaths;
use xsim_core::oci_pin::OciImagePin;
use xsim_runtime::guest_abi::{AbiGuestArch, AbiHostArch};
use xsim_runtime::host_check::{check_current_host, current_host_arch};
use xsim_runtime::jetsam::read_proc_start_ticks;
use xsim_runtime::manifest::{
    CiProfile, ContainerIsolationProfile, ContainerLaunchOptions, ContainerNetworkMode,
    ContainerSeccompPosture, ContainerUidGid, EMBEDDED_IN_CONTAINER_BOOT_READINESS_PY,
    GuestDiagnostics, detect_host_cpu_count, detect_host_total_memory_bytes, write_seccomp_profile,
};
use xsim_runtime::supervisor::{
    FleetSupervisor, HostAdmissionPolicy, LeaseOwnerKind, LeaseRequest, ResetPolicy,
    read_json_file, write_json_atomic,
};
use xsim_runtime::tz::{is_valid_timezone_name, resolve_host_timezone};
use xsim_runtime::{
    ContainerEngine, DiscoveredRuntime, EMBEDDED_IN_CONTAINER_BOOT_PY, PreparedSessionLaunch,
    STALE_CACHE_HINT, SpawnEnv, build_exec_spawn_argv_with_env, ensure_oci_image_present,
};

use crate::device_types::has_60hz_screen;
use crate::ipa::PreparedInstallApp;
use crate::runtime_cmd::check_pinned_platform;
use crate::store::{
    DeviceLayout, FileLock, SessionRecord, StoredDevice, device_layout, generate_uuid_v4_upper,
    read_bundle_plist, save_session_record,
};

// Allow ten seconds beyond the maximum guest launch watchdog.
const EXEC_TIMEOUT: Duration = Duration::from_secs(910);
const ENGINE_TIMEOUT: Duration = Duration::from_secs(8);
// Give the guest the same shutdown window during rollback as during stop.
const GUEST_STOP_SECS: &str = "3";
// Leave room for engine cleanup after the guest exits.
const ENGINE_RM_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const STAGE_TIMEOUT: Duration = Duration::from_secs(120);
const GPUD_SHUTDOWN_GRACE: Duration = Duration::from_millis(6500);
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
/// The first snapshot after boot waits while the guest starts accessibility.
pub(crate) const A11Y_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_BOOT_TIMEOUT_SECS: u64 = 180;
const DEFAULT_SIMCTL_LEASE_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const MVH_MAGIC: u32 = 0x3156_4d58;
const MVH_OP_PING: u32 = 0;
const MVH_OP_BIND_DEVICE_ENDPOINT: u32 = 26;
const MVH_OP_UNBIND_DEVICE_ENDPOINT: u32 = 27;
const MVH_FLAG_INLINE_BYTES: u32 = 2;
const MVH_REQ_LEN: usize = 48;
const MVH_RESP_LEN: usize = 32;
const MVH_MAX_RESP_PAYLOAD: usize = 65_536;
const MAX_HTTP_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const PINNED_OCI_TOML: &str = include_str!("../../../pins/oci.toml");
const DEFAULT_LOCAL_OCI_TAG: &str = "localhost/xsim-runtime:v1-dev";
const SOCK_FILES: [&str; 11] = [
    "display.sock",
    "input.sock",
    "audio.sock",
    "a11y.sock",
    "webinspector.sock",
    "frames.shm",
    "gpud.sock",
    "power.sock",
    "serve.sock",
    "mdns.sock",
    "net-active",
];

/// Health JSON subset returned by `GET /health` on `serve.sock`.
#[derive(Debug, Clone, Deserialize)]
pub struct ServeHealth {
    pub ok: bool,
    pub frames_received: u64,
    pub input_connected: bool,
    #[serde(default)]
    pub orientation: Option<String>,
    #[serde(default)]
    pub frame_black_top_pct: Option<u8>,
    #[serde(default)]
    pub frame_black_bottom_pct: Option<u8>,
    #[serde(default)]
    pub frame_black_corners_pct: Option<u8>,
    #[serde(default)]
    pub frame_black_edge_max_pct: Option<u8>,
}

/// Send HTTP `GET` over an `AF_UNIX` socket and return `(status_code, body)`.
///
/// # Errors
/// Returns an error string on socket I/O errors or malformed HTTP responses.
pub fn unix_http_get(sock_path: &Path, path: &str) -> Result<(u16, Vec<u8>), String> {
    unix_http_request(sock_path, "GET", path, &[], HTTP_TIMEOUT)
}

/// Fetch the live accessibility snapshot. The first one after boot starts accessibility.
///
/// # Errors
/// Returns an error string on socket I/O errors or malformed HTTP responses.
pub(crate) fn a11y_snapshot_get(socket_dir: &Path) -> Result<(u16, Vec<u8>), String> {
    let socket = socket_dir.join("serve.sock");
    unix_http_request(&socket, "GET", "/a11y/snapshot", &[], A11Y_SNAPSHOT_TIMEOUT)
}

/// Send HTTP `POST` over an `AF_UNIX` socket and return `(status_code, body)`.
///
/// # Errors
/// Returns an error string on socket I/O errors or malformed HTTP responses.
pub fn unix_http_post(sock_path: &Path, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
    unix_http_request(sock_path, "POST", path, body, HTTP_TIMEOUT)
}

struct HttpResponse {
    stream: UnixStream,
    start: Instant,
    timeout: Duration,
}

impl Read for HttpResponse {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self.timeout.saturating_sub(self.start.elapsed());
        if remaining.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(remaining))?;
        self.stream.read(buf)
    }
}

fn connect_http(path: &Path, timeout: Duration) -> std::io::Result<UnixStream> {
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
    };
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    let stream = UnixStream::from(fd);
    // Install SO_SNDTIMEO before connect, which can block on a full listen queue.
    stream.set_write_timeout(Some(timeout))?;
    connect(&stream, &SocketAddrUnix::new(path)?)?;
    Ok(stream)
}

/// Send one HTTP request over an `AF_UNIX` socket and return `(status_code, body)`.
///
/// # Errors
/// Returns an error string on socket I/O errors, malformed HTTP responses, or a timeout.
pub fn unix_http_request(
    sock_path: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let start = Instant::now();
    let mut stream = connect_http(sock_path, timeout)
        .map_err(|e| format!("connect `{}` failed: {e}", sock_path.display()))?;
    stream
        .set_write_timeout(Some(timeout.saturating_sub(start.elapsed())))
        .map_err(|e| format!("set_write_timeout failed: {e}"))?;
    let hdr = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(hdr.as_bytes())
        .and_then(|()| stream.write_all(body))
        .map_err(|e| format!("write HTTP request failed: {e}"))?;

    let mut raw = Vec::new();
    let mut limited = HttpResponse {
        stream,
        start,
        timeout,
    }
    .take(u64::try_from(MAX_HTTP_RESPONSE_BYTES).unwrap_or(u64::MAX));
    limited
        .read_to_end(&mut raw)
        .map_err(|e| format!("read HTTP response failed: {e}"))?;
    let Some(split_pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("malformed HTTP response: missing header terminator".to_owned());
    };
    let head_bytes = raw.get(..split_pos).unwrap_or_default();
    let status_line = std::str::from_utf8(head_bytes)
        .map_err(|_| "non-UTF8 HTTP header".to_owned())?
        .lines()
        .next()
        .ok_or_else(|| "empty HTTP response".to_owned())?;
    let code_tok = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("malformed HTTP status line: `{status_line}`"))?;
    let code: u16 = code_tok
        .parse()
        .map_err(|_| format!("invalid HTTP status code `{code_tok}`"))?;
    raw.drain(..split_pos + 4);
    Ok((code, raw))
}

/// Bound even a blocked Unix socket connect or a slow trickle of response bytes.
pub(crate) fn timed_get(
    socket: impl AsRef<Path>,
    path: &str,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let (status, body) = unix_http_request(socket.as_ref(), "GET", path, &[], timeout)?;
    if status != 200 {
        return Err(format!("GET {path}: HTTP {status}"));
    }
    Ok(body)
}

/// Verify that the session, container and display server are responsive within one deadline.
///
/// # Errors
/// Returns a diagnostic on missing, stale, frozen, unhealthy or unresponsive sessions.
pub fn probe_device_watchdog(
    paths: &XsimPaths,
    udid: &str,
    timeout: Duration,
) -> Result<(), String> {
    watchdog(paths, udid, timeout).map_err(|error| error.message)
}

#[derive(Debug)]
pub(crate) struct WatchdogFailure {
    pub message: String,
    pub kind: WatchdogKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WatchdogKind {
    Lost,
    Unresponsive,
    Configuration,
}

impl From<String> for WatchdogFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            kind: WatchdogKind::Configuration,
        }
    }
}

pub(crate) fn watchdog(
    paths: &XsimPaths,
    udid: &str,
    timeout: Duration,
) -> Result<(), WatchdogFailure> {
    let start = Instant::now();
    let lost = |message| WatchdogFailure {
        message,
        kind: WatchdogKind::Lost,
    };
    let unresponsive = |message| WatchdogFailure {
        message,
        kind: WatchdogKind::Unresponsive,
    };
    let record = crate::store::load_session_record(paths, udid)?
        .ok_or_else(|| lost(format!("missing session for {udid}")))?;
    if record.udid != udid {
        return Err(format!("session mismatch for {udid}").into());
    }
    let sock = record.socket_dir.join("serve.sock");
    if !sock.try_exists().map_err(|e| e.to_string())? || fast_serve_alive(&record) == Some(false) {
        return Err(lost(format!("{udid}: missing or stale serve.sock session")));
    }
    let frozen = record
        .cgroup_freeze_path
        .as_deref()
        .and_then(is_cgroup_frozen);
    let live = fast_proc_alive(&record);
    if live == Some(false) {
        return Err(lost(format!("{udid}: stopped container")));
    }
    if record.standby || frozen == Some(true) {
        return Err(format!("{udid}: paused container").into());
    }
    if live != Some(true) || frozen.is_none() {
        let engine = ContainerEngine::parse_name(&record.engine).map_err(|e| e.to_string())?;
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(unresponsive("container watchdog timed out".to_owned()));
        }
        let out = xsim_runtime::supervisor::monitored_output(
            Command::new(engine.binary_name()).args([
                "inspect",
                "-f",
                "{{.State.Running}}|{{.State.Paused}}",
                &record.container_name,
            ]),
            remaining,
            || Err(format!("{udid}: container watchdog timed out")),
        )?;
        if !out.status.success() {
            return Err(format!("{udid}: inspect failed ({})", out.status).into());
        }
        match String::from_utf8_lossy(&out.stdout).trim() {
            "true|false" => {}
            "false|false" => return Err(lost(format!("{udid}: stopped container"))),
            _ => return Err(format!("{udid}: paused or invalid inspect response").into()),
        }
    }
    let body = timed_get(sock, "/health", timeout.saturating_sub(start.elapsed()))
        .map_err(unresponsive)?;
    if !serde_json::from_slice::<ServeHealth>(&body).is_ok_and(|health| health.ok) {
        return Err(unresponsive(format!("{udid}: unhealthy /health response")));
    }
    Ok(())
}

/// Thaw a leased device without letting an unresponsive engine block a shard.
pub(crate) fn thaw_test_device(
    paths: &XsimPaths,
    udid: &str,
    timeout: Duration,
) -> Result<(), String> {
    let Some(record) = crate::store::load_session_record(paths, udid)? else {
        return Ok(());
    };
    if record.udid != udid {
        return Err(format!("session mismatch for {udid}"));
    }
    if let Some(path) = record.cgroup_freeze_path.as_deref()
        && is_cgroup_frozen(path) == Some(true)
    {
        resume_device_fast(paths, &record, path)?;
    } else if record.standby {
        let _guard = thaw_guard(&record)?;
        let engine = ContainerEngine::parse_name(&record.engine).map_err(|e| e.to_string())?;
        let out = xsim_runtime::supervisor::monitored_output(
            Command::new(engine.binary_name()).args(["unpause", &record.container_name]),
            timeout,
            || Err(format!("{udid}: unpause timed out")),
        )?;
        if !out.status.success() {
            return Err(format!(
                "unpause {udid}: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        save_session_record(
            paths,
            &SessionRecord {
                standby: false,
                ..record
            },
        )?;
    }
    Ok(())
}

/// Probe `serve.sock` `GET /health`.
#[must_use]
pub fn probe_serve_health(sock_path: &Path) -> Option<ServeHealth> {
    let body = timed_get(sock_path, "/health", HTTP_TIMEOUT).ok()?;
    serde_json::from_slice::<ServeHealth>(&body).ok()
}

/// Probe `serve.sock` `GET /health?frame_stats=1` for frame-quiescence and blackout telemetry.
#[must_use]
pub fn probe_serve_health_with_frame_stats(sock_path: &Path) -> Option<ServeHealth> {
    let (code, body) = unix_http_get(sock_path, "/health?frame_stats=1").ok()?;
    if code != 200 {
        return None;
    }
    serde_json::from_slice::<ServeHealth>(&body).ok()
}

/// Liveness and power state of a simulator container session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    /// The display server is live but container liveness is still unconfirmed.
    Booting,
    Booted,
    Standby,
    Dead,
}

/// Probe live container state and host `xsim-serve` input readiness in a single RPC.
#[must_use]
pub fn inspect_standby_fast(record: &SessionRecord) -> Option<(SessionState, bool)> {
    let proc_alive = fast_proc_alive(record);
    if proc_alive == Some(false) {
        return Some((SessionState::Dead, false));
    }
    if record.standby
        && proc_alive == Some(true)
        && fast_serve_alive(record) == Some(true)
        && record
            .cgroup_freeze_path
            .as_deref()
            .and_then(is_cgroup_frozen)
            == Some(true)
    {
        return Some((SessionState::Standby, true));
    }
    let Some(input_connected) = probe_live_serve(record) else {
        return Some((SessionState::Dead, false));
    };
    (proc_alive == Some(true)).then(|| (inspect_live_freeze_state(record), input_connected))
}

/// Whether the display server of a live session has its input connected, or `None` when it stopped.
///
/// A busy host can miss the deadline of one health request. Callers remove the container of a
/// dead session, so a missing answer counts as a stopped server only when its process is gone.
fn probe_live_serve(record: &SessionRecord) -> Option<bool> {
    match probe_serve_health(&record.socket_dir.join("serve.sock")) {
        Some(health) => health.ok.then_some(health.input_connected),
        None => (fast_serve_alive(record) == Some(true)).then_some(false),
    }
}

/// Inspect the persisted container and host `xsim-serve` liveness and freeze state.
#[must_use]
pub fn inspect_session_state(record: &SessionRecord) -> SessionState {
    if probe_live_serve(record).is_none() {
        return SessionState::Dead;
    }
    match fast_proc_alive(record) {
        Some(false) => SessionState::Dead,
        Some(true) => inspect_live_freeze_state(record),
        None => inspect_engine_fallback_state(record),
    }
}

/// Check whether the persisted session container + `xsim-serve` daemon are both live and unpaused.
#[must_use]
pub fn is_session_live(record: &SessionRecord) -> bool {
    inspect_session_state(record) == SessionState::Booted
}

fn inspect_live_freeze_state(record: &SessionRecord) -> SessionState {
    match record
        .cgroup_freeze_path
        .as_deref()
        .and_then(is_cgroup_frozen)
    {
        Some(true) => SessionState::Standby,
        Some(false) if record.standby => {
            if inspect_container_running_paused(&record.engine, &record.container_name)
                .is_some_and(|(_, paused)| paused)
            {
                SessionState::Standby
            } else {
                SessionState::Booted
            }
        }
        Some(false) => SessionState::Booted,
        None => {
            if record.standby
                && inspect_container_running_paused(&record.engine, &record.container_name)
                    .is_some_and(|(_, paused)| paused)
            {
                SessionState::Standby
            } else {
                SessionState::Booted
            }
        }
    }
}

fn inspect_engine_fallback_state(record: &SessionRecord) -> SessionState {
    match inspect_container_running_paused(&record.engine, &record.container_name) {
        Some((_, true)) => SessionState::Standby,
        Some((true, false)) => {
            if record
                .cgroup_freeze_path
                .as_deref()
                .and_then(is_cgroup_frozen)
                == Some(true)
            {
                SessionState::Standby
            } else {
                SessionState::Booted
            }
        }
        Some((false, false)) => SessionState::Dead,
        None => SessionState::Booting,
    }
}

/// Query OCI engine whether `container_name` is currently running.
#[must_use]
pub fn container_is_running(engine: &str, container_name: &str) -> bool {
    inspect_container_running_paused(engine, container_name).is_some_and(|(running, _)| running)
}

fn inspect_container_running_paused(engine: &str, container_name: &str) -> Option<(bool, bool)> {
    let out = bounded_output(
        Command::new(engine).args([
            "inspect",
            "-f",
            "{{.State.Running}}|{{.State.Paused}}",
            container_name,
        ]),
        ENGINE_TIMEOUT,
    )
    .ok()?;
    if !out.status.success() {
        // Both engines also exit nonzero on transport and permission failures.
        let stderr = String::from_utf8_lossy(&out.stderr);
        return missing_container(&stderr, container_name).then_some((false, false));
    }
    let text = std::str::from_utf8(&out.stdout).ok()?.to_ascii_lowercase();
    let (running, paused) = text.trim().split_once('|')?;
    Some((running.trim().parse().ok()?, paused.trim().parse().ok()?))
}

fn missing_container(stderr: &str, name: &str) -> bool {
    let Some(line) = stderr.lines().last() else {
        return false;
    };
    let line = line.trim();
    let message = line.strip_prefix("Error: ").unwrap_or(line);
    let message = message
        .strip_prefix("inspecting object: ")
        .unwrap_or(message);
    let (reason, object) = message
        .split_once(": ")
        .map_or((message, None), |(reason, id)| (reason, Some(id)));
    (reason.eq_ignore_ascii_case("no such object")
        || reason.eq_ignore_ascii_case("no such container"))
        && object.is_none_or(|id| id.trim_matches('"') == name)
}

/// Read field 22 (`starttime` in clock ticks) from `/proc/<pid>/stat`, rejecting zombies.
#[must_use]
pub fn read_proc_starttime(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_starttime(&text)
}

pub(crate) fn parse_proc_stat_starttime(stat_line: &str) -> Option<u64> {
    let rparen = stat_line.rfind(')')?;
    let after = stat_line.get(rparen + 1..)?;
    let mut parts = after.split_whitespace();
    let state = parts.next()?;
    if state == "Z" || state == "X" {
        return None;
    }
    parts.nth(18)?.parse::<u64>().ok().filter(|&v| v > 0)
}

fn proc_pid_alive(pid: Option<u32>, expected_start: Option<u64>) -> Option<bool> {
    let pid = pid?;
    let expected_start = expected_start?;
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(text) => Some(parse_proc_stat_starttime(&text) == Some(expected_start)),
        Err(err) if err.kind() == ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

fn fast_proc_alive(record: &SessionRecord) -> Option<bool> {
    proc_pid_alive(record.container_pid, record.container_starttime)
}

fn fast_serve_alive(record: &SessionRecord) -> Option<bool> {
    proc_pid_alive(record.serve_pid, record.serve_starttime)
}

pub(crate) fn parse_cgroup_v2_rel_path(cgroup_text: &str) -> Option<&str> {
    for line in cgroup_text.lines() {
        if let Some(rest) = line.strip_prefix("0::") {
            let rel = rest.trim().trim_start_matches('/');
            if !rel.is_empty() {
                return Some(rel);
            }
        }
    }
    None
}

fn discover_cgroup_freeze_path(pid: u32) -> Option<PathBuf> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let rel = parse_cgroup_v2_rel_path(&text)?;
    let path = Path::new("/sys/fs/cgroup").join(rel).join("cgroup.freeze");
    OpenOptions::new().write(true).open(&path).ok()?;
    Some(path)
}

pub(crate) fn is_cgroup_frozen(freeze_path: &Path) -> Option<bool> {
    let text = fs::read_to_string(freeze_path).ok()?;
    match text.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

pub(crate) fn request_cgroup_freeze(freeze_path: &Path, freeze: bool) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .open(freeze_path)
        .map_err(|e| format!("open `{}` failed: {e}", freeze_path.display()))?;
    let target = if freeze { b"1\n" } else { b"0\n" };
    file.write_all(target)
        .and_then(|()| file.flush())
        .map_err(|e| format!("write `{}` failed: {e}", freeze_path.display()))?;
    Ok(())
}

fn wait_cgroup_frozen(freeze_path: &Path, freeze: bool, budget: Duration) -> Result<(), String> {
    let events_path = freeze_path.with_file_name("cgroup.events");
    if !events_path.is_file() {
        return Ok(());
    }
    let want = if freeze { "frozen 1" } else { "frozen 0" };
    let deadline = Instant::now() + budget;
    loop {
        if fs::read_to_string(&events_path)
            .is_ok_and(|text| text.lines().any(|ln| ln.trim() == want))
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for `{want}` in `{}`",
                events_path.display()
            ));
        }
        thread::sleep(Duration::from_micros(20));
    }
}

pub(crate) fn write_cgroup_freeze(freeze_path: &Path, freeze: bool) -> Result<(), String> {
    request_cgroup_freeze(freeze_path, freeze)?;
    wait_cgroup_frozen(freeze_path, freeze, Duration::from_millis(500))
}

fn inspect_container_init_pid(engine: &str, container_name: &str) -> Option<u32> {
    checked_container_init_pid(engine, container_name)
        .ok()
        .flatten()
}

fn checked_container_init_pid(engine: &str, container_name: &str) -> Result<Option<u32>, String> {
    let out = bounded_output(
        Command::new(engine).args(["inspect", "-f", "{{.State.Pid}}", container_name]),
        ENGINE_TIMEOUT,
    )?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let message = stderr.trim().to_ascii_lowercase();
        if message.starts_with("error: no such object:")
            || message.starts_with("error: no such container:")
        {
            return Ok(None);
        }
        return Err(format!(
            "inspect `{container_name}` failed ({}): {}",
            out.status,
            stderr.trim()
        ));
    }
    let pid = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u32>()
        .map_err(|e| format!("inspect `{container_name}` returned invalid PID: {e}"))?;
    Ok((pid > 0).then_some(pid))
}

fn run_engine_pause_op(engine: &str, op: &str, container_name: &str) -> Result<(), String> {
    let out = bounded_output(
        Command::new(engine).args([op, container_name]),
        ENGINE_TIMEOUT,
    )
    .map_err(|e| format!("`{engine} {op}` failed: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!(
        "`{engine} {op} {container_name}` failed: {}",
        stderr.trim()
    ))
}

fn short_udid_slug(udid: &str) -> String {
    use sha2::{Digest as _, Sha256};
    // Preserve a bounded AF_UNIX path while distinguishing devices with a shared prefix.
    format!(
        "sim-{:.20}",
        format!("{:x}", Sha256::digest(udid.as_bytes()))
    )
}

fn resolve_socket_dir(
    paths: &XsimPaths,
    env_vars: &BTreeMap<String, String>,
    udid: &str,
) -> PathBuf {
    let slug = short_udid_slug(udid);
    if let Some(xdg) = env_vars.get("XDG_RUNTIME_DIR")
        && !xdg.trim().is_empty()
    {
        let cand = PathBuf::from(xdg.trim()).join("xs").join(&slug);
        if cand.join("display.sock").as_os_str().len() <= 100 {
            return cand;
        }
    }
    let state_cand = paths.state_dir.join("s").join(&slug);
    if state_cand.join("display.sock").as_os_str().len() <= 100 {
        return state_cand;
    }
    PathBuf::from("/tmp").join("xsim-s").join(slug)
}

fn resolve_host_bin(
    env_vars: &BTreeMap<String, String>,
    env_key: &str,
    default_name: &str,
) -> PathBuf {
    if let Some(val) = env_vars.get(env_key) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join(default_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(default_name)
}

fn resolve_power_bridge_bin(
    env_vars: &BTreeMap<String, String>,
    runtime: &DiscoveredRuntime,
) -> Result<PathBuf, String> {
    if let Some(val) = env_vars.get("XSIM_POWER_BRIDGE_BIN")
        && !val.trim().is_empty()
    {
        return Ok(PathBuf::from(val.trim()));
    }
    if let Some(bridges) = &runtime.manifest.bridges
        && let Some(pb) = &bridges.iokit_power_bridge
        && pb.path.is_file()
    {
        return Ok(pb.path.clone());
    }
    let fallback = runtime.prepared_dir.join("bridges/iokit-power-bridge");
    if fallback.is_file() {
        return Ok(fallback);
    }
    Err(format!(
        "missing host `iokit-power-bridge` under `{}`",
        runtime.prepared_dir.display()
    ))
}

/// The write end belongs only to the boot caller. EOF without a disarm byte
/// lets a separate process clean up after signals, including SIGKILL.
pub(crate) struct BootWatch(Child);

impl BootWatch {
    fn start(paths: &XsimPaths, record: &SessionRecord) -> Result<Self, String> {
        let pid = record.serve_pid.ok_or("missing serve PID")?;
        let ticks = record.serve_starttime.ok_or("missing serve start time")?;
        let log = device_layout(paths, &record.udid)
            .host_logs_dir
            .join("boot-watch.log");
        let stderr = File::create(log).map_err(|e| format!("create boot watch log: {e}"))?;
        Command::new(resolve_simctl_control_bin())
            .args([
                "internal",
                "watch-boot",
                &record.udid,
                &pid.to_string(),
                &ticks.to_string(),
            ])
            .env("XSIM_STATE_DIR", &paths.state_dir)
            .env("XSIM_RUNTIMES_DIR", &paths.runtimes_dir)
            .env("XSIM_APPLE_STORE", &paths.apple_store)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .map(Self)
            .map_err(|e| format!("spawn boot watch: {e}"))
    }
}

impl Drop for BootWatch {
    fn drop(&mut self) {
        if let Some(mut pipe) = self.0.stdin.take() {
            drop(pipe.write_all(b"1"));
        }
        drop(self.0.wait());
    }
}

/// Recover a newly launched session if its boot caller exits during readiness.
///
/// # Errors
/// Returns pipe, state or shutdown errors. A replacement session is never targeted.
pub fn watch_boot(
    paths: &XsimPaths,
    udid: &str,
    pid: u32,
    ticks: u64,
    mut pipe: impl Read,
) -> Result<(), String> {
    if udid.is_empty() || !udid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err("invalid boot watch UDID".to_owned());
    }
    let mut byte = [0_u8];
    if pipe
        .read(&mut byte)
        .map_err(|e| format!("boot watch pipe: {e}"))?
        != 0
    {
        return Ok(());
    }
    let layout = device_layout(paths, udid);
    let lock =
        File::open(layout.device_dir).map_err(|e| format!("open device for recovery: {e}"))?;
    lock.lock()
        .map_err(|e| format!("lock device for recovery: {e}"))?;
    if let Some(record) = crate::store::load_session_record(paths, udid)?
        && record.udid == udid
        && record.serve_pid == Some(pid)
        && record.serve_starttime == Some(ticks)
    {
        shutdown_device(paths, &record)?;
    }
    Ok(())
}

struct SpawnedDaemons {
    udid: String,
    state_dir: PathBuf,
    session_dir: PathBuf,
    container_name: String,
    power_pid: u32,
    gpud_pid: Option<u32>,
    serve_pid: u32,
    vulkan_uuid: Option<String>,
    socket_dir: PathBuf,
    engine: String,
}

impl SpawnedDaemons {
    fn teardown_all(&self) {
        // Stop/remove the container before tearing down xsim-serve so backboardd
        // never sees frame.sock close while still alive ("Framebuffer Server Died").
        // Readiness may have timed out with guest writes still in flight.
        rollback_container_best_effort(&self.engine, &self.container_name, GUEST_STOP_SECS);
        shutdown_http_best_effort(&self.socket_dir.join("serve.sock"));
        terminate_pid_if_owned(self.serve_pid);
        if let Some(pid) = self.gpud_pid {
            terminate_pid_if_owned(pid);
        }
        terminate_pid_if_owned(self.power_pid);
        release_shared_gpud_for_session(&self.state_dir, &self.session_dir, &self.udid);
        clean_session_files(&self.socket_dir, &self.session_dir, &self.udid);
    }
}

/// Darling rejects writable catalog files even on a read-only bind mount.
/// Detect that before starting a guest with missing process identities.
/// The guest still checks both file contents against the pinned digests.
fn check_boot_catalog(prepared_dir: &Path) -> Result<(), String> {
    let catalog = prepared_dir.join("catalog");
    for name in ["server.v2.tsv", "entitlements.bin"] {
        let path = catalog.join(name);
        let meta = fs::symlink_metadata(&path).map_err(|e| {
            format!(
                "cannot inspect prepared catalog file `{}`: {e}",
                path.display()
            )
        })?;
        if !meta.is_file() || meta.mode() & 0o222 != 0 {
            return Err(format!(
                "prepared catalog file `{}` must be a read-only regular file. Prepare the runtime again from verified inputs.",
                path.display()
            ));
        }
    }
    Ok(())
}

/// Refuse a boot this host cannot do, before anything is pulled or started.
fn check_boot_host(
    runtime: &DiscoveredRuntime,
    image_ref: &str,
    host: AbiHostArch,
) -> Result<(), String> {
    let pin = OciImagePin::parse_toml(PINNED_OCI_TOML)
        .map_err(|e| format!("invalid embedded pins/oci.toml: {e}"))?;
    // Any other image is one the user chose, and only the engine knows what it is for.
    if image_ref == pin.pinned_ref() {
        check_pinned_platform(&pin, host)?;
    }
    check_current_host(runtime.manifest.simulator_arch)
}

#[expect(
    clippy::too_many_arguments,
    reason = "orchestrates admission lease, host daemons, OCI image pull, and readiness wait with live progress"
)]
pub(crate) fn boot_device_with_progress(
    paths: &XsimPaths,
    runtime: &DiscoveredRuntime,
    device: &StoredDevice,
    engine: ContainerEngine,
    fresh: bool,
    env_vars: &BTreeMap<String, String>,
    _device_guard: FileLock,
    on_progress: &mut dyn FnMut(&str),
) -> Result<(SessionRecord, BootWatch), String> {
    let (udid, name) = (&device.udid, &device.name);
    let mode = if fresh { "fresh" } else { "boot" };
    on_progress(&format!(
        "[boot 1/5] Preparing simulator {name} ({udid}) ({mode})..."
    ));
    let image_ref = resolve_detached_image(runtime, env_vars);
    check_boot_host(runtime, &image_ref, current_host_arch())?;
    check_boot_catalog(&runtime.prepared_dir)?;
    let backend = CiProfile::from_env(env_vars)?.gpu_backend;
    let requested_uuid = requested_gpu_uuid(backend, env_vars)?;
    let ram = detect_host_total_memory_bytes();
    let policy = admission_policy_from_env(env_vars, backend, ram);
    let supervisor = FleetSupervisor::new(&paths.state_dir, policy);
    let session_id = format!("simctl-{}", short_udid_slug(udid));
    let mut lease_req =
        build_simctl_lease_request(udid, &session_id, fresh, backend, requested_uuid, env_vars);
    let opts = boot_options(runtime, engine, env_vars, ram, on_progress)?;
    lease_req.requested_memory_bytes = admission_for_options(&opts, env_vars)?;
    let lease_guard = supervisor.acquire_lease(&lease_req)?;

    let layout = device_layout(paths, udid);
    crate::template::seed_first_boot(paths, runtime, engine, &layout, env_vars)?;
    crate::ownership::take_over(&layout, engine, on_progress)?;
    let boot_script = prepare_boot_script(&layout, fresh, engine)?;
    let socket_dir = resolve_socket_dir(paths, env_vars, udid);
    prepare_socket_dir(&socket_dir)?;

    let container_name = format!("xsim-{session_id}");
    crate::icon_cache::prepare_docker(engine, &layout.data_dir, &image_ref, on_progress);
    let (prog, argv) = build_detached_run_argv_with_options(
        &layout,
        runtime,
        udid,
        &session_id,
        &socket_dir,
        &boot_script,
        engine,
        env_vars,
        opts,
    )?;

    on_progress("[boot 2/5] Starting host display, audio, and power daemons...");
    let daemons = start_daemons_and_launch_container(
        paths,
        &layout,
        runtime,
        udid,
        &socket_dir,
        &container_name,
        &image_ref,
        engine,
        env_vars,
        &policy,
        prog,
        &argv,
        on_progress,
    )?;
    finalize_boot_session(
        paths,
        &layout,
        device,
        &daemons,
        engine,
        env_vars,
        &supervisor,
        lease_guard,
        on_progress,
    )
    .inspect_err(|_| {
        daemons.teardown_all();
        drop(fs::remove_file(&layout.session_json));
        drop(supervisor.release_session_lease(udid, LeaseOwnerKind::Simctl));
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "finalizes container boot telemetry, lease handoff, and session record persistence"
)]
fn finalize_boot_session(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    device: &StoredDevice,
    daemons: &SpawnedDaemons,
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
    supervisor: &FleetSupervisor,
    lease_guard: xsim_runtime::supervisor::LeaseGuard,
    on_progress: &mut dyn FnMut(&str),
) -> Result<(SessionRecord, BootWatch), String> {
    let (record, watch) = wait_launched_container_and_record(
        paths,
        layout,
        device,
        daemons,
        engine,
        env_vars,
        on_progress,
    )?;
    let serve_pid = record
        .serve_pid
        .ok_or_else(|| "missing xsim-serve pid after boot".to_owned())?;
    let serve_ticks = read_proc_start_ticks(serve_pid)
        .ok_or_else(|| format!("xsim-serve pid {serve_pid} exited before lease handoff"))?;
    supervisor.handoff_lease_to_process(
        lease_guard,
        serve_pid,
        serve_ticks,
        daemons.vulkan_uuid.as_deref(),
    )?;
    Ok((record, watch))
}

/// Add owner `rwx` (`0o700`) to directories under `root` without following symlinks so
/// non-root cleanup can unlink read-only (`0o555`) trees such as `PosterKit` staging dirs.
pub(crate) fn make_dirs_writable_recursive(root: &Path) {
    prepare_cleanup_dirs(root, false);
}

fn prepare_cleanup_dirs(root: &Path, prune_inaccessible: bool) {
    let Ok(meta) = fs::symlink_metadata(root) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    // OverlayFS can leave an empty root-owned, mode-000 work directory.
    // rmdir only needs write access to its parent and refuses nonempty trees.
    let access = mode & 0o777;
    if prune_inaccessible && access == 0o000 && fs::remove_dir(root).is_ok() {
        return;
    }
    if (mode & 0o700) != 0o700 {
        drop(fs::set_permissions(
            root,
            fs::Permissions::from_mode(mode | 0o700),
        ));
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        prepare_cleanup_dirs(&entry.path(), prune_inaccessible);
    }
}

// The registry covers discovery and claiming only. Directory locks remain
// held across recursive removal, including after a device rename.
pub(crate) fn reap_abandoned_dirs(
    parent: &Path,
    prefix: &str,
    registry: FileLock,
    remove: impl Fn(&Path) -> Result<(), String>,
) -> String {
    use std::fmt::Write as _;
    let mut warnings = String::new();
    let mut warn = |path: &Path, err: String| {
        writeln!(
            warnings,
            "warning: cleanup of {} failed: {err}",
            path.display()
        )
        .ok();
    };
    let mut claimed = Vec::new();
    match fs::read_dir(parent) {
        Err(err) => warn(parent, err.to_string()),
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        warn(parent, err.to_string());
                        continue;
                    }
                };
                if !entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(prefix.as_bytes())
                {
                    continue;
                }
                match claim_abandoned_dir(&entry) {
                    Ok(Some(guard)) => claimed.push((entry.path(), guard)),
                    Ok(None) => {}
                    Err(err) => warn(&entry.path(), err.to_string()),
                }
            }
        }
    }
    if let Err(err) = registry.unlock() {
        warn(parent, err.to_string());
    }
    drop(registry);
    for (path, _guard) in claimed {
        if let Err(err) = remove(&path) {
            warn(&path, err);
        }
    }
    warnings
}

fn claim_abandoned_dir(entry: &fs::DirEntry) -> std::io::Result<Option<FileLock>> {
    if !entry.file_type()?.is_dir() {
        return Ok(None);
    }
    let guard = match File::open(entry.path()) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    match guard.try_lock() {
        Ok(()) => Ok(Some(FileLock::from_locked(guard))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

/// Remove a directory tree, retrying inside Podman's subuid namespace when needed.
///
/// # Errors
/// Returns an error string if the directory still exists after host and Podman removal attempts.
pub fn remove_dir_tree(path: &Path, engine: ContainerEngine) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) => {
            prepare_cleanup_dirs(path, true);
            match fs::remove_dir_all(path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(_) => {}
            }
            if engine == ContainerEngine::Podman {
                drop(bounded_output(
                    Command::new("podman")
                        .args(["unshare", "rm", "-rf"])
                        .arg(path),
                    STAGE_TIMEOUT,
                ));
            } else if engine == ContainerEngine::Docker {
                let local_tag = OciImagePin::parse_toml(PINNED_OCI_TOML)
                    .map_or_else(|_| DEFAULT_LOCAL_OCI_TAG.to_owned(), |pin| pin.local_tag);
                let clean_bind = format!("{}:/xsim-clean:rw", path.display());
                drop(bounded_output(
                    Command::new("docker").args([
                        "run",
                        "--rm",
                        "--user",
                        "0:0",
                        "-v",
                        &clean_bind,
                        &local_tag,
                        "find",
                        "/xsim-clean",
                        "-mindepth",
                        "1",
                        "-delete",
                    ]),
                    STAGE_TIMEOUT,
                ));
                drop(fs::remove_dir_all(path));
            }
            if !path.exists() {
                return Ok(());
            }
            Err(format!("remove `{}` failed: {err}", path.display()))
        }
    }
}

fn debug_logs_enabled(env_vars: &BTreeMap<String, String>) -> bool {
    env_vars.get("XSIM_DEBUG_LOGS").is_some_and(|v| v == "1")
}

static SYSTEMD_SCOPE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// A scope runs in our child process. Acknowledge entry before exec so a
/// bus error can fall back without retrying an actual daemon failure.
fn spawn_isolated_daemon(
    role: &str,
    cmd: &mut Command,
    logs: Option<(&File, &File)>,
) -> std::io::Result<Child> {
    if let Some(bin) = find_systemd_run_for_cmd(cmd)
        && let Ok(child) = spawn_in_scope(&bin, role, cmd, logs)
    {
        return Ok(child);
    }
    daemon_output(cmd, logs)?.stdin(Stdio::null()).spawn()
}

fn daemon_output<'a>(
    cmd: &'a mut Command,
    logs: Option<(&File, &File)>,
) -> std::io::Result<&'a mut Command> {
    cmd.process_group(0);
    if let Some((out, err)) = logs {
        Ok(cmd.stdout(out.try_clone()?).stderr(err.try_clone()?))
    } else {
        Ok(cmd.stdout(Stdio::null()).stderr(Stdio::null()))
    }
}

fn spawn_in_scope(
    bin: &Path,
    role: &str,
    cmd: &Command,
    logs: Option<(&File, &File)>,
) -> std::io::Result<Child> {
    let seq = SYSTEMD_SCOPE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = process::id();
    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_read_timeout(Some(Duration::from_millis(750)))?;
    let mut wrapped = Command::new(bin);
    wrapped
        .args(["--user", "--scope", "--quiet"])
        .arg(format!("--unit=xsim-simctl-{role}-{pid}-{seq}"))
        .args([
            "--",
            "/bin/sh",
            "-c",
            r#"printf 1 >&0 && exec "$@" </dev/null"#,
            "_",
        ])
        .arg(cmd.get_program())
        .args(cmd.get_args());
    copy_cmd_env_and_cwd(cmd, &mut wrapped);
    let mut child = daemon_output(&mut wrapped, logs)?
        .stdin(std::os::fd::OwnedFd::from(writer))
        .spawn()?;
    // Close our copy so a rejected scope produces EOF immediately.
    drop(wrapped);
    let mut ack = [0];
    if reader.read_exact(&mut ack).is_ok() && ack == *b"1" {
        return Ok(child);
    }
    drop(child.kill());
    drop(child.wait());
    Err(std::io::Error::other("systemd scope unavailable"))
}

fn find_systemd_run_for_cmd(cmd: &Command) -> Option<PathBuf> {
    for (key, val_opt) in cmd.get_envs() {
        if key == "PATH" {
            let path_os = val_opt?;
            return std::env::split_paths(path_os)
                .map(|dir| dir.join("systemd-run"))
                .find(|p| p.is_file());
        }
    }
    Some(PathBuf::from("systemd-run"))
}

fn copy_cmd_env_and_cwd(src: &Command, dst: &mut Command) {
    for (k, v_opt) in src.get_envs() {
        match v_opt {
            Some(v) => {
                dst.env(k, v);
            }
            None => {
                dst.env_remove(k);
            }
        }
    }
    if let Some(dir) = src.get_current_dir() {
        dst.current_dir(dir);
    }
}

/// Default display refresh (120 Hz) in hundredths of Hz.
const DEFAULT_REFRESH_CENTIHZ: u32 = 12000;

/// The refresh of iPhones without a `ProMotion` screen (60 Hz).
const STANDARD_REFRESH_CENTIHZ: u32 = 6000;

/// Software rendering defaults to 60 Hz to reduce CPU load.
const LAVAPIPE_REFRESH_CENTIHZ: u32 = 6000;

/// Resolve display refresh rate in hundredths of Hz (`3000..=12000`): what the user asks for, or else
/// the rate of the real device's screen. `iOS` calls the display links of apps at this rate.
pub(crate) fn refresh_centihz(env_vars: &BTreeMap<String, String>, device_type_name: &str) -> u32 {
    env_vars
        .get("XSIM_REFRESH_CENTIHZ")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&hz| (3000..=12000).contains(&hz))
        .unwrap_or_else(|| {
            if CiProfile::from_env(env_vars)
                .is_ok_and(|p| p.gpu_backend.eq_ignore_ascii_case("lavapipe"))
            {
                LAVAPIPE_REFRESH_CENTIHZ
            } else if has_60hz_screen(device_type_name) {
                STANDARD_REFRESH_CENTIHZ
            } else {
                DEFAULT_REFRESH_CENTIHZ
            }
        })
}

fn prepare_boot_script(
    layout: &DeviceLayout,
    fresh: bool,
    engine: ContainerEngine,
) -> Result<PathBuf, String> {
    prepare_boot_dirs(layout, fresh, engine)?;
    for name in ["home-ready", "boot-phases.json", "fleet-gpud.json"] {
        let path = layout.session_dir.join(name);
        if let Err(err) = fs::remove_file(&path)
            && err.kind() != ErrorKind::NotFound
        {
            return Err(format!("remove stale `{}`: {err}", path.display()));
        }
    }
    stage_boot_module(
        layout.session_dir.join("in_container_boot_readiness.py"),
        EMBEDDED_IN_CONTAINER_BOOT_READINESS_PY,
    )?;
    stage_boot_module(
        layout.session_dir.join("in_container_boot.py"),
        EMBEDDED_IN_CONTAINER_BOOT_PY,
    )
}

fn write_boot_file(path: &Path, source: &str) -> Result<(), String> {
    let current = fs::symlink_metadata(path).ok();
    if current.as_ref().is_some_and(|m| !m.is_file()) {
        return Err(format!("invalid boot file `{}`", path.display()));
    }
    if current
        .as_ref()
        .is_none_or(|m| m.len() != source.len() as u64)
        || !fs::read(path).is_ok_and(|bytes| bytes == source.as_bytes())
    {
        fs::write(path, source).map_err(|e| format!("write `{}` failed: {e}", path.display()))?;
    }
    if current.is_none_or(|m| m.mode() & 0o7777 != 0o644) {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644))
            .map_err(|e| format!("chmod `{}` failed: {e}", path.display()))?;
    }
    Ok(())
}

fn stage_boot_module(path: PathBuf, source: &str) -> Result<PathBuf, String> {
    write_boot_file(&path, source)?;
    Ok(path)
}

fn prepare_boot_dirs(
    layout: &DeviceLayout,
    fresh: bool,
    engine: ContainerEngine,
) -> Result<(), String> {
    if fresh && layout.session_dir.exists() {
        for sub in [
            "prefix",
            "config",
            "ui-config",
            "deferred-config",
            "logs",
            "spawn-env.json",
        ] {
            let p = layout.session_dir.join(sub);
            if p.is_dir() {
                remove_dir_tree(&p, engine)?;
            } else {
                drop(fs::remove_file(&p));
            }
        }
    }
    for dir in [&layout.data_dir, &layout.logs_dir, &layout.host_logs_dir] {
        fs::create_dir_all(dir)
            .map_err(|e| format!("create_dir_all `{}` failed: {e}", dir.display()))?;
    }
    Ok(())
}

fn prepare_socket_dir(socket_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(socket_dir)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", socket_dir.display()))?;
    fs::set_permissions(socket_dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("chmod `{}` failed: {e}", socket_dir.display()))?;
    for sock_name in SOCK_FILES {
        drop(fs::remove_file(socket_dir.join(sock_name)));
    }
    Ok(())
}

fn cleanup_partial_daemons(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    udid: &str,
    power_res: &Result<u32, String>,
    gpud_res: &Result<GpudLaunchOutcome, String>,
    serve_res: &Result<u32, String>,
    socket_dir: &Path,
) {
    if let Ok(pid) = *serve_res {
        terminate_pid_if_owned(pid);
    }
    if let Ok(gpud) = gpud_res {
        if let Some(pid) = gpud.dedicated_pid {
            terminate_pid_if_owned(pid);
        } else {
            release_shared_gpud_for_session(&paths.state_dir, &layout.session_dir, udid);
        }
    }
    if let Ok(pid) = *power_res {
        terminate_pid_if_owned(pid);
    }
    clean_session_files(socket_dir, &layout.session_dir, udid);
}

fn is_container_name_conflict_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("already in use") || lower.contains("already exists")
}

fn run_with_image_retry(
    engine: ContainerEngine,
    image_ref: &str,
    env_vars: &BTreeMap<String, String>,
    on_progress: &mut dyn FnMut(&str),
    run: impl Fn() -> Result<process::Output, String>,
) -> Result<process::Output, String> {
    let first = run()?;
    // ensure checks local availability first. Preserve unrelated launch errors,
    // including name conflicts, and never retry a failed second attempt.
    if !first.status.success()
        && ensure_oci_image_present(engine, image_ref, env_vars, on_progress)?
    {
        return run();
    }
    Ok(first)
}

/// Start the container once more when it failed only because the computer has no network.
fn retry_offline(
    first: process::Output,
    prog: &str,
    argv: &[String],
    layout: &DeviceLayout,
    env_vars: &BTreeMap<String, String>,
    on_progress: &mut dyn FnMut(&str),
) -> Result<process::Output, String> {
    let Some(network) = offline_network(argv, &first, slirp4netns_available(env_vars)) else {
        return Ok(first);
    };
    on_progress(network.message);
    launch_detached_container(prog, &network.replace(argv), layout, env_vars)
}

const PASTA_OPTION: &str = "--network=pasta:";

/// Start an isolated simulator without IPv6 when the computer cannot use it. The network
/// that forwards the computer's loopback ports keeps it: servers may listen on `::1` only.
fn match_ipv6_of_computer(network: ContainerNetworkMode, argv: &mut [String]) {
    if network != ContainerNetworkMode::PastaIsolated {
        return;
    }
    let (Ok(routes), Ok(addresses)) = (
        fs::read_to_string("/proc/net/ipv6_route"),
        fs::read_to_string("/proc/net/if_inet6"),
    ) else {
        return;
    };
    if !uses_ipv6(&routes, &addresses) {
        leave_out_ipv6(argv);
    }
}

/// Whether an interface of the computer has both an IPv6 route to other networks and an address to
/// use it with, from the texts of `/proc/net/ipv6_route` and `/proc/net/if_inet6`. Some routers
/// announce a route and never give out an address: only the link-local one is there then.
fn uses_ipv6(routes: &str, addresses: &str) -> bool {
    const GLOBAL_SCOPE: &str = "00";
    addresses.lines().any(|line| {
        let mut fields = line.split_ascii_whitespace().skip(3);
        fields.next() == Some(GLOBAL_SCOPE)
            && fields
                .last()
                .is_some_and(|interface| routes_ipv6(routes, interface))
    })
}

/// Whether the interface has an IPv6 route to other networks. Link-local routes and those of the
/// loopback interface do not count.
fn routes_ipv6(routes: &str, interface: &str) -> bool {
    routes.lines().any(|line| {
        let mut fields = line.split_ascii_whitespace();
        let (Some(to), Some(length)) = (fields.next(), fields.next()) else {
            return false;
        };
        let default_route = length == "00";
        let global = to.starts_with(['2', '3']);
        (default_route || global) && interface != "lo" && fields.next_back() == Some(interface)
    })
}

/// `pasta` gives the container an IPv6 default route even when the computer has none. Apps then
/// believe in a link-local address that reaches nobody: Safari offers it to `WebRTC` connections in
/// place of the IPv4 one. The loopback address `::1` stays.
fn leave_out_ipv6(argv: &mut [String]) {
    if let Some(option) = argv.iter_mut().find(|arg| arg.starts_with(PASTA_OPTION)) {
        option.push_str(",-4");
    }
}

/// The network of a simulator that starts while the computer has none.
struct OfflineNetwork {
    option: &'static str,
    message: &'static str,
}

impl OfflineNetwork {
    fn replace(&self, argv: &[String]) -> Vec<String> {
        argv.iter()
            .map(|arg| {
                if arg.starts_with(PASTA_OPTION) {
                    self.option.to_owned()
                } else {
                    arg.clone()
                }
            })
            .collect()
    }
}

/// `pasta` copies the addresses of the computer into the container. Its older versions refuse to
/// start when there are none. `slirp4netns` has its own addresses, so apps are online again as soon
/// as the computer is.
fn offline_network(
    argv: &[String],
    out: &process::Output,
    has_slirp4netns: bool,
) -> Option<OfflineNetwork> {
    let option = argv.iter().find(|arg| arg.starts_with(PASTA_OPTION))?;
    if out.status.success()
        || !String::from_utf8_lossy(&out.stderr).contains("External interface not usable")
    {
        return None;
    }
    // `pasta:-T,auto` forwards the ports of the computer's loopback address.
    let forwards_loopback = option.contains("-T,auto");
    Some(match (has_slirp4netns, forwards_loopback) {
        (true, false) => OfflineNetwork {
            option: "--network=slirp4netns",
            message: "xsim: this computer has no network. Apps go online when it returns.",
        },
        (true, true) => OfflineNetwork {
            option: "--network=slirp4netns",
            message: "xsim: this computer has no network. Apps go online when it returns, but cannot reach the ports of this computer until you restart the simulator with a network. Or list the ports in XSIM_ALLOW_HOST_PORTS.",
        },
        (false, _) => OfflineNetwork {
            option: "--network=none",
            message: "xsim: this computer has no network. Apps stay offline until you restart the simulator with a network.",
        },
    })
}

fn startup_budget_secs(env: &BTreeMap<String, String>) -> Option<u64> {
    env.get("XSIM_BOOT_TIMEOUT_SECS")
        .or_else(|| env.get("XSIM_BOOTSTATUS_TIMEOUT_SECS"))
        .and_then(|value| value.trim().parse().ok())
        .filter(|&seconds| seconds > 0)
}

// Rootless Podman may need to remap every image layer on the first keep-id run.
fn container_run_timeout(prog: &str, env: &BTreeMap<String, String>) -> Duration {
    const DOCKER_SECS: u64 = 60;
    const PODMAN_MIN_SECS: u64 = 180;
    if prog != "podman" {
        return Duration::from_secs(DOCKER_SECS);
    }
    Duration::from_secs(
        startup_budget_secs(env)
            .unwrap_or_default()
            .max(PODMAN_MIN_SECS),
    )
}

fn gpud_start_timeout(env: &BTreeMap<String, String>) -> Duration {
    const MIN_SECS: u64 = 45;
    const MAX_SECS: u64 = 300;
    Duration::from_secs(
        startup_budget_secs(env)
            .unwrap_or_default()
            .clamp(MIN_SECS, MAX_SECS),
    )
}

// Use the engine-written ID for failed runs. A name conflict alone never
// proves ownership of the other container.
fn launch_detached_container(
    prog: &str,
    argv: &[String],
    layout: &DeviceLayout,
    env: &BTreeMap<String, String>,
) -> Result<process::Output, String> {
    let cidfile = layout
        .host_logs_dir
        .join(format!(".cid-{}", generate_uuid_v4_upper()?));
    let run = argv
        .iter()
        .position(|arg| arg == "run")
        .ok_or("missing run verb")?;
    let (before, after) = argv.split_at(run + 1);
    let mut command = Command::new(prog);
    command
        .args(before)
        .arg("--pull=never")
        .arg("--cidfile")
        .arg(&cidfile)
        .args(after);
    let out = bounded_output(&mut command, container_run_timeout(prog, env));
    if !out.as_ref().is_ok_and(|o| o.status.success())
        && let Ok(cid) = fs::read_to_string(&cidfile)
        && cid.trim().len() == 64
        && cid.trim().bytes().all(|b| b.is_ascii_hexdigit())
    {
        // A timed-out detached run may already have started the guest.
        rollback_container_best_effort(prog, cid.trim(), GUEST_STOP_SECS);
    }
    drop(fs::remove_file(cidfile));
    out
}

#[expect(
    clippy::too_many_arguments,
    reason = "spawns host power/gpud/serve daemons, ensures OCI image, and launches detached container"
)]
fn start_daemons_and_launch_container(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    runtime: &DiscoveredRuntime,
    udid: &str,
    socket_dir: &Path,
    container_name: &str,
    image_ref: &str,
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
    policy: &HostAdmissionPolicy,
    prog: &'static str,
    argv: &[String],
    on_progress: &mut dyn FnMut(&str),
) -> Result<SpawnedDaemons, String> {
    let (p_res, g_res, s_res, run_res) = thread::scope(|s| {
        let p =
            s.spawn(|| start_power_daemon(layout, runtime, socket_dir, container_name, env_vars));
        let g = s.spawn(|| start_gpud_daemon(paths, layout, udid, socket_dir, env_vars, policy));
        let sv = s.spawn(|| {
            let dyld_cache = runtime
                .manifest
                .dyld_cache
                .as_ref()
                .map(|cache| cache.path.as_path());
            start_serve_daemon(
                paths, layout, udid, engine, socket_dir, env_vars, dyld_cache,
            )
        });
        on_progress(&format!(
            "[boot 3/5] Launching container `{container_name}`..."
        ));
        let run_res = run_with_image_retry(engine, image_ref, env_vars, on_progress, || {
            launch_detached_container(prog, argv, layout, env_vars)
        })
        .and_then(|out| retry_offline(out, prog, argv, layout, env_vars, on_progress));
        let p_res = p
            .join()
            .unwrap_or_else(|_| Err("power daemon spawn panicked".to_owned()));
        let s_res = sv
            .join()
            .unwrap_or_else(|_| Err("serve daemon spawn panicked".to_owned()));
        let g_res = g
            .join()
            .unwrap_or_else(|_| Err("gpud daemon spawn panicked".to_owned()));
        (p_res, g_res, s_res, run_res)
    });

    if let (Ok(power_pid), Ok(gpud), Ok(serve_pid), Ok(out)) = (&p_res, &g_res, &s_res, &run_res)
        && out.status.success()
    {
        return Ok(SpawnedDaemons {
            udid: udid.to_owned(),
            state_dir: paths.state_dir.clone(),
            session_dir: layout.session_dir.clone(),
            container_name: container_name.to_owned(),
            power_pid: *power_pid,
            gpud_pid: gpud.dedicated_pid,
            serve_pid: *serve_pid,
            vulkan_uuid: gpud.vulkan_uuid.clone(),
            socket_dir: socket_dir.to_path_buf(),
            engine: engine.as_str().to_owned(),
        });
    }
    if run_res.as_ref().is_ok_and(|out| out.status.success()) {
        // A host daemon failed. Before dispatch PID 1 has no TERM handler.
        // A slow daemon can fail after dispatch, so preserve the normal grace then.
        let grace = daemon_failure_grace(&layout.session_dir);
        rollback_container_best_effort(prog, container_name, grace);
    }
    cleanup_partial_daemons(paths, layout, udid, &p_res, &g_res, &s_res, socket_dir);
    p_res.and(g_res).and(s_res)?;
    let out = run_res?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if is_container_name_conflict_stderr(&stderr) {
        return Err(format!(
            "container name conflict, left existing container untouched: {stderr}"
        ));
    }
    Err(format!("`{prog} run` failed: {stderr}"))
}

fn start_power_daemon(
    layout: &DeviceLayout,
    runtime: &DiscoveredRuntime,
    socket_dir: &Path,
    container_name: &str,
    env_vars: &BTreeMap<String, String>,
) -> Result<u32, String> {
    let power_bin = resolve_power_bridge_bin(env_vars, runtime)?;
    let power_log = layout.host_logs_dir.join("power-bridge.log");
    drop(fs::remove_file(&power_log));
    let owner = short_udid_slug(&container_name.replace("xsim-", ""));
    let power_sock = socket_dir.join("power.sock");
    let mut cmd = Command::new(&power_bin);
    cmd.args([
        "--socket",
        &power_sock.display().to_string(),
        "--log",
        &power_log.display().to_string(),
        "--owner",
        &owner,
    ]);
    let mut child = spawn_isolated_daemon("power", &mut cmd, None)
        .map_err(|e| format!("spawn `{}` failed: {e}", power_bin.display()))?;
    let pid = child.id();
    if let Err(err) = wait_for_daemon_file(
        &mut child,
        &power_sock,
        Duration::from_secs(5),
        "power.sock",
    ) {
        drop(child.kill());
        drop(child.wait());
        return Err(err);
    }
    Ok(pid)
}

fn frame_trace_enabled(env_vars: &BTreeMap<String, String>) -> bool {
    env_vars
        .get("XSIM_FRAME_TRACE")
        .is_some_and(|v| v.trim() == "1")
}

fn env_flag_is_one(env_vars: &BTreeMap<String, String>, key: &str) -> bool {
    env_vars.get(key).is_some_and(|v| v.trim() == "1")
}

fn warn_stderr(msg: &str) {
    drop(std::io::stderr().write_all(format!("xsim: {msg}\n").as_bytes()));
}

/// Pick the validated host timezone: explicit `XSIM_HOST_TZ` override, else auto-detected.
fn host_tz_from_env(env_vars: &BTreeMap<String, String>) -> String {
    if let Some(raw) = env_vars.get("XSIM_HOST_TZ") {
        let zone = raw.trim();
        if is_valid_timezone_name(zone) {
            return zone.to_owned();
        }
        warn_stderr(&format!("ignoring invalid XSIM_HOST_TZ {zone:?}"));
    }
    let (zone, warning) = resolve_host_timezone(env_vars.get("TZ").map(String::as_str));
    if let Some(msg) = warning {
        warn_stderr(&msg);
    }
    zone
}

/// Estimated host RSS outside the container cgroup for each dedicated Lavapipe daemon.
const LAVAPIPE_GPUD_RSS_BYTES: u64 = 768 * 1024 * 1024;

fn admission_for_options(
    options: &ContainerLaunchOptions,
    env_vars: &BTreeMap<String, String>,
) -> Result<u64, String> {
    let backend = CiProfile::from_env(env_vars)?.gpu_backend;
    if backend.eq_ignore_ascii_case("lavapipe") {
        // Charge the full container ceiling so simultaneous boots cannot spend the same RAM.
        let gpud_bin = resolve_host_bin(env_vars, "XSIM_GPUD_BIN", "xsim-gpud");
        let limit = options.resources.memory_bytes;
        if should_use_shared_gpud(backend, &gpud_bin, env_vars) {
            return Ok(limit);
        }
        return limit
            .checked_add(LAVAPIPE_GPUD_RSS_BYTES)
            .ok_or_else(|| "Lavapipe admission memory overflow".to_owned());
    }
    // Reserve the adaptive soft limit by default, or the explicit CI budget in full.
    Ok(container_memory_override(env_vars)?
        .or(options.resources.memory_reservation_bytes)
        .unwrap_or(options.resources.memory_bytes))
}

fn boot_options(
    runtime: &DiscoveredRuntime,
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
    ram: Option<u64>,
    on_progress: &mut dyn FnMut(&str),
) -> Result<ContainerLaunchOptions, String> {
    let manifest = &runtime.manifest;
    let stale = manifest.has_stale_dyld_cache();
    if stale {
        on_progress(STALE_CACHE_HINT);
    }
    let cache_free = stale || manifest.dyld_cache.is_none();
    runtime_options(engine, env_vars, ram, cache_free, manifest.simulator_arch)
}

fn runtime_options(
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
    ram: Option<u64>,
    cache_free: bool,
    guest: AbiGuestArch,
) -> Result<ContainerLaunchOptions, String> {
    let mut opts = ContainerLaunchOptions::for_runtime(engine, ram, cache_free)
        .with_guest(current_host_arch(), guest, ram)
        .with_ci_profile(env_vars)?;
    opts.isolation.network = container_network_mode(engine, env_vars)?;
    let _ = parse_allow_host_ports_env(env_vars)?;
    if let Some(memory) = container_memory_override(env_vars)? {
        opts.resources = opts.resources.with_memory_limit(memory);
    }
    if let Some(millicores) = container_cpus_override(env_vars)? {
        opts.resources = opts.resources.with_cpus_millicores(millicores);
    }
    Ok(opts)
}

fn pasta_available(env_vars: &BTreeMap<String, String>) -> bool {
    network_helper_available("pasta", env_vars)
}

fn slirp4netns_available(env_vars: &BTreeMap<String, String>) -> bool {
    network_helper_available("slirp4netns", env_vars)
}

fn network_helper_available(name: &str, env_vars: &BTreeMap<String, String>) -> bool {
    let path_var = env_vars.get("PATH").map_or("", String::as_str);
    ["/usr/bin", "/usr/libexec/podman", "/usr/local/bin"]
        .into_iter()
        .map(PathBuf::from)
        .chain(std::env::split_paths(path_var))
        .any(|dir| dir.join(name).is_file())
}

fn resolve_container_network_mode(
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
    has_pasta: bool,
) -> Result<(ContainerNetworkMode, Option<&'static str>), String> {
    let raw = env_vars
        .get("XSIM_CONTAINER_NETWORK")
        .map_or("", String::as_str);
    let normalized = raw.trim().to_ascii_lowercase();
    match engine {
        ContainerEngine::Podman => match normalized.as_str() {
            "" | "isolated" | "default" => Ok((
                if has_pasta {
                    ContainerNetworkMode::PastaIsolated
                } else {
                    ContainerNetworkMode::EngineDefault
                },
                None,
            )),
            "host" | "pasta" => {
                if has_pasta {
                    Ok((ContainerNetworkMode::PastaLoopback, None))
                } else {
                    Ok((
                        ContainerNetworkMode::EngineDefault,
                        Some("pasta binary not found; falling back to isolated Podman network"),
                    ))
                }
            }
            "host-raw" => Ok((ContainerNetworkMode::Host, None)),
            _ => Err(format!(
                "invalid XSIM_CONTAINER_NETWORK `{raw}`: expected `isolated`, `host`, `pasta`, or `host-raw`"
            )),
        },
        ContainerEngine::Docker => match normalized.as_str() {
            "" | "isolated" | "default" => Ok((ContainerNetworkMode::EngineDefault, None)),
            "host" | "host-raw" => Ok((ContainerNetworkMode::Host, None)),
            "pasta" => Err(
                "invalid XSIM_CONTAINER_NETWORK `pasta`: pasta loopback is only supported with Podman"
                    .to_owned(),
            ),
            _ => Err(format!(
                "invalid XSIM_CONTAINER_NETWORK `{raw}`: expected `isolated` or `host`"
            )),
        },
    }
}

const MAX_ALLOWED_HOST_PORTS: usize = 64;

fn parse_allow_host_ports_env(env_vars: &BTreeMap<String, String>) -> Result<Vec<u16>, String> {
    let Some(raw) = env_vars.get("XSIM_ALLOW_HOST_PORTS") else {
        return Ok(Vec::new());
    };
    let mut ports = std::collections::BTreeSet::new();
    for token in raw.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        if token.is_empty() {
            continue;
        }
        let port = token.parse::<u16>().map_err(|_| {
            format!("invalid XSIM_ALLOW_HOST_PORTS entry `{token}`: expected integer 1..=65535")
        })?;
        if port == 0 {
            return Err(
                "invalid XSIM_ALLOW_HOST_PORTS entry `0`: expected integer 1..=65535".to_owned(),
            );
        }
        ports.insert(port);
        if ports.len() > MAX_ALLOWED_HOST_PORTS {
            return Err(format!(
                "too many XSIM_ALLOW_HOST_PORTS entries (maximum {MAX_ALLOWED_HOST_PORTS})"
            ));
        }
    }
    Ok(ports.into_iter().collect())
}

fn host_ports_need_socket_bridge(network: ContainerNetworkMode) -> bool {
    matches!(
        network,
        ContainerNetworkMode::PastaIsolated | ContainerNetworkMode::EngineDefault
    )
}

fn container_network_mode(
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
) -> Result<ContainerNetworkMode, String> {
    let (mode, warning) =
        resolve_container_network_mode(engine, env_vars, pasta_available(env_vars))?;
    if let Some(msg) = warning {
        warn_stderr(msg);
    }
    Ok(mode)
}

fn docker_etc_fallback_dir(udid: &str) -> PathBuf {
    PathBuf::from("/dev/shm").join(format!("xsim-etc-{}", short_udid_slug(udid)))
}

fn write_etc_overlay_file(
    etc_dir: &Path,
    name: &str,
    host_path: &Path,
    fallback: &str,
) -> Result<(), String> {
    let contents = fs::read_to_string(host_path).ok().map_or_else(
        || fallback.to_owned(),
        |raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                fallback.to_owned()
            } else if name == "hostname" {
                format!("{trimmed}\n")
            } else {
                raw
            }
        },
    );
    write_boot_file(&etc_dir.join(name), &contents)
}

fn is_loopback_nameserver_line(line: &str) -> bool {
    let mut parts = line.split_whitespace();
    if parts.next() != Some("nameserver") {
        return false;
    }
    let Some(addr) = parts.next() else {
        return false;
    };
    addr.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn filter_non_loopback_resolv_conf(raw: &str) -> Option<String> {
    let mut kept = Vec::new();
    let mut has_nameserver = false;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if is_loopback_nameserver_line(trimmed) {
            continue;
        }
        if trimmed.starts_with("nameserver ") || trimmed.starts_with("nameserver\t") {
            has_nameserver = true;
        }
        kept.push(line);
    }
    if has_nameserver {
        let mut out = kept.join("\n");
        out.push('\n');
        Some(out)
    } else {
        None
    }
}

fn resolve_docker_resolv_conf(isolated_netns: bool) -> String {
    if !isolated_netns {
        return fs::read_to_string("/etc/resolv.conf")
            .ok()
            .filter(|raw| !raw.trim().is_empty())
            .unwrap_or_else(|| "nameserver 1.1.1.1\n".to_owned());
    }
    for candidate in ["/etc/resolv.conf", "/run/systemd/resolve/resolv.conf"] {
        if let Ok(raw) = fs::read_to_string(candidate)
            && let Some(filtered) = filter_non_loopback_resolv_conf(&raw)
        {
            return filtered;
        }
    }
    "nameserver 1.1.1.1\n".to_owned()
}

/// Stage read-only `/etc/{hostname,hosts,resolv.conf}` off `session_dir`'s filesystem
/// so Docker's single-file bind mounts do not share ext4 `st_dev` with guest app bundles.
/// For a user the image does not know, also `passwd` and `group`, wherever they have to go.
fn prepare_docker_etc_overlay(
    socket_dir: &Path,
    session_dir: &Path,
    udid: &str,
    isolation: &ContainerIsolationProfile,
) -> Result<Option<PathBuf>, String> {
    let ContainerUidGid { uid, gid } = isolation.identity;
    let session_dev = fs::metadata(session_dir)
        .ok()
        .or_else(|| session_dir.parent().and_then(|p| fs::metadata(p).ok()))
        .map(|m| m.dev());
    let sock_dev = fs::metadata(socket_dir)
        .ok()
        .or_else(|| socket_dir.parent().and_then(|p| fs::metadata(p).ok()))
        .map(|m| m.dev());
    let shm = Path::new("/dev/shm");
    let etc_dir = if sock_dev.is_some() && sock_dev != session_dev {
        socket_dir.join("etc")
    } else if fs::metadata(shm).ok().map(|m| m.dev()) != session_dev && shm.is_dir() {
        docker_etc_fallback_dir(udid)
    } else if isolation.identity.needs_account() {
        session_dir.join("etc")
    } else {
        return Ok(None);
    };
    fs::create_dir_all(&etc_dir)
        .map_err(|e| format!("create `{}` failed: {e}", etc_dir.display()))?;
    fs::set_permissions(&etc_dir, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod `{}` failed: {e}", etc_dir.display()))?;
    for (name, src, default) in [
        ("hostname", Path::new("/etc/hostname"), "xsim\n"),
        (
            "hosts",
            Path::new("/etc/hosts"),
            "127.0.0.1 localhost\n::1 localhost\n",
        ),
    ] {
        write_etc_overlay_file(&etc_dir, name, src, default)?;
    }
    write_boot_file(
        &etc_dir.join("resolv.conf"),
        &resolve_docker_resolv_conf(isolation.network != ContainerNetworkMode::Host),
    )?;
    if isolation.identity.needs_account() {
        write_boot_file(
            &etc_dir.join("passwd"),
            &format!("root:x:0:0:root:/root:/bin/sh\nxsim:x:{uid}:{gid}:xsim:/home/xsim:/bin/sh\n"),
        )?;
        write_boot_file(
            &etc_dir.join("group"),
            &format!("root:x:0:\nxsim:x:{gid}:\n"),
        )?;
    }
    Ok(Some(etc_dir))
}

/// Prefer the existing explicit units over the unitless byte-count alias.
fn container_memory_override(env_vars: &BTreeMap<String, String>) -> Result<Option<u64>, String> {
    for (key, multiplier) in [
        ("XSIM_CONTAINER_MEMORY_BYTES", 1),
        ("XSIM_CONTAINER_MEMORY_MB", 1024 * 1024),
        ("XSIM_CONTAINER_MEMORY", 1),
    ] {
        let Some(raw) = env_vars.get(key) else {
            continue;
        };
        return raw
            .trim()
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(multiplier))
            .map(Some)
            .ok_or_else(|| format!("invalid {key} `{raw}`"));
    }
    Ok(None)
}

/// Parse a decimal CPU count at millicore precision without rounding.
fn container_cpus_override(env_vars: &BTreeMap<String, String>) -> Result<Option<u32>, String> {
    let Some(raw) = env_vars.get("XSIM_CONTAINER_CPUS") else {
        return Ok(None);
    };
    let invalid = || {
        format!(
            "invalid XSIM_CONTAINER_CPUS `{raw}`: expected 0.100 to 256.000 CPUs with up to 3 decimal places"
        )
    };
    let parse_digits = |digits: &str| {
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        digits.parse::<u32>().map_err(|_| invalid())
    };
    let value = raw.trim();
    let (whole, millis) = if let Some((whole, fraction)) = value.split_once('.') {
        let scale = match fraction.len() {
            1 => 100,
            2 => 10,
            3 => 1,
            _ => return Err(invalid()),
        };
        (whole, parse_digits(fraction)? * scale)
    } else {
        (value, 0)
    };
    parse_digits(whole)?
        .checked_mul(1_000)
        .and_then(|n| n.checked_add(millis))
        .filter(|n| (100..=256_000).contains(n))
        .map(Some)
        .ok_or_else(invalid)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SharedGpudRegistryEntry {
    key: String,
    pid: u32,
    start_ticks: u64,
    control_sock: PathBuf,
    #[serde(default)]
    vulkan_device_uuid: Option<String>,
    backend: String,
    #[serde(default)]
    idle_timeout_secs: u64,
    #[serde(default)]
    launch_fingerprint: String,
    next_scope_id: u64,
    active_scopes: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionGpudBinding {
    shared: bool,
    registry_key: String,
    scope_id: u64,
    control_sock: PathBuf,
    gpud_pid: u32,
    #[serde(default)]
    vulkan_device_uuid: Option<String>,
}

#[derive(Debug, Clone)]
struct GpudLaunchOutcome {
    dedicated_pid: Option<u32>,
    vulkan_uuid: Option<String>,
}

fn normalize_gpu_uuid_hex(raw: &str) -> Result<String, String> {
    let hex: String = raw.trim().chars().filter(|&ch| ch != '-').collect();
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid XSIM_GPU_DEVICE_UUID {raw:?}: expected 32 hex digits"
        ));
    }
    Ok(hex.to_ascii_lowercase())
}

fn requested_gpu_uuid(
    backend: &str,
    env_vars: &BTreeMap<String, String>,
) -> Result<Option<String>, String> {
    if backend.eq_ignore_ascii_case("lavapipe") {
        return Ok(None);
    }
    let Some(raw) = env_vars.get("XSIM_GPU_DEVICE_UUID") else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    normalize_gpu_uuid_hex(raw).map(Some)
}

fn parse_env_u32(env_vars: &BTreeMap<String, String>, key: &str) -> Option<u32> {
    env_vars
        .get(key)
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&n| n > 0)
}

fn parse_env_u64(env_vars: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    env_vars
        .get(key)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
}

fn admission_policy_from_env(
    env_vars: &BTreeMap<String, String>,
    backend: &str,
    host_ram: Option<u64>,
) -> HostAdmissionPolicy {
    let mut policy = HostAdmissionPolicy::default();
    if let Some(v) = parse_env_u32(env_vars, "XSIM_MAX_BOOTED_DEVICES") {
        policy.max_booted_devices = v;
    }
    if let Some(v) = parse_env_u64(env_vars, "XSIM_MAX_HOST_MEMORY_BYTES") {
        policy.max_host_memory_bytes = v;
    }
    if let Some(v) = parse_env_u64(env_vars, "XSIM_MIN_FREE_HOST_MEMORY_BYTES") {
        policy.min_free_host_memory_bytes = v;
    }
    if let Some(v) = parse_env_u32(env_vars, "XSIM_MAX_GPU_SESSIONS") {
        policy.max_gpu_sessions = v;
    }
    if backend.eq_ignore_ascii_case("lavapipe")
        && let Some(total) = host_ram
    {
        let usable = total.saturating_sub(policy.min_free_host_memory_bytes);
        policy.max_host_memory_bytes = policy.max_host_memory_bytes.min(usable);
    }
    policy
}

fn build_simctl_lease_request(
    udid: &str,
    session_id: &str,
    fresh: bool,
    backend: &str,
    vulkan_device_uuid: Option<String>,
    env_vars: &BTreeMap<String, String>,
) -> LeaseRequest {
    let mut req = LeaseRequest::new(udid, session_id, LeaseOwnerKind::Simctl);
    req.reset_policy = if fresh {
        ResetPolicy::Cold
    } else {
        ResetPolicy::Warm
    };
    req.ttl_ms =
        parse_env_u64(env_vars, "XSIM_SIMCTL_LEASE_TTL_MS").unwrap_or(DEFAULT_SIMCTL_LEASE_TTL_MS);
    req.requires_gpu = !backend.eq_ignore_ascii_case("lavapipe");
    req.vulkan_device_uuid = vulkan_device_uuid;
    req
}

fn env_flag_is_truthy(env_vars: &BTreeMap<String, String>, key: &str) -> bool {
    env_vars.get(key).is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn env_flag_is_falsy(env_vars: &BTreeMap<String, String>, key: &str) -> bool {
    env_vars.get(key).is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

fn should_use_shared_gpud(
    backend: &str,
    gpud_bin: &Path,
    env_vars: &BTreeMap<String, String>,
) -> bool {
    if env_flag_is_falsy(env_vars, "XSIM_GPUD_SHARED")
        || env_flag_is_truthy(env_vars, "XSIM_TEST_ISOLATION")
    {
        return false;
    }
    if env_flag_is_truthy(env_vars, "XSIM_GPUD_SHARED") {
        return true;
    }
    if backend.eq_ignore_ascii_case("lavapipe") {
        return false;
    }
    gpud_bin
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("xsim-gpud"))
}

fn gpud_rpc_call(
    sock_path: &Path,
    op: u32,
    arg0: u64,
    flags: u32,
    payload: &[u8],
) -> Result<u64, String> {
    let mut stream = UnixStream::connect(sock_path)
        .map_err(|e| format!("connect `{}` failed: {e}", sock_path.display()))?;
    drop(stream.set_read_timeout(Some(Duration::from_secs(3))));
    drop(stream.set_write_timeout(Some(Duration::from_secs(3))));
    let pay_len = u32::try_from(payload.len())
        .map_err(|_| format!("gpud RPC payload {} too large", payload.len()))?;
    let mut hdr = [0_u8; MVH_REQ_LEN];
    hdr[0..4].copy_from_slice(&MVH_MAGIC.to_le_bytes());
    hdr[4..8].copy_from_slice(&op.to_le_bytes());
    hdr[16..24].copy_from_slice(&arg0.to_le_bytes());
    hdr[40..44].copy_from_slice(&flags.to_le_bytes());
    hdr[44..48].copy_from_slice(&pay_len.to_le_bytes());
    stream
        .write_all(&hdr)
        .and_then(|()| stream.write_all(payload))
        .map_err(|e| format!("write gpud RPC op={op} failed: {e}"))?;
    let mut resp = [0_u8; MVH_RESP_LEN];
    stream
        .read_exact(&mut resp)
        .map_err(|e| format!("read gpud RPC op={op} reply failed: {e}"))?;
    let magic = u32::from_le_bytes([resp[0], resp[1], resp[2], resp[3]]);
    let status = u32::from_le_bytes([resp[4], resp[5], resp[6], resp[7]]);
    let value0 = u64::from_le_bytes([
        resp[8], resp[9], resp[10], resp[11], resp[12], resp[13], resp[14], resp[15],
    ]);
    let resp_len = usize::try_from(u32::from_le_bytes([resp[28], resp[29], resp[30], resp[31]]))
        .unwrap_or(0)
        .min(MVH_MAX_RESP_PAYLOAD);
    let mut resp_pay = vec![0_u8; resp_len];
    if resp_len > 0 {
        drop(stream.read_exact(&mut resp_pay));
    }
    if magic != MVH_MAGIC {
        return Err(format!("invalid gpud RPC magic 0x{magic:08x}"));
    }
    if status != 0 {
        let msg = String::from_utf8_lossy(&resp_pay).trim().to_owned();
        return Err(format!("gpud RPC op={op} failed ({status}): {msg}"));
    }
    Ok(value0)
}

fn parse_gpud_ready_uuid(log_path: &Path) -> Option<String> {
    let text = fs::read_to_string(log_path).ok()?;
    let ready_line = text.lines().find(|l| l.contains("xsim-gpud ready "))?;
    for token in ready_line.split_whitespace() {
        if let Some(raw_uuid) = token.strip_prefix("uuid=")
            && let Ok(norm) = normalize_gpu_uuid_hex(raw_uuid)
        {
            return Some(norm);
        }
    }
    None
}

fn resolve_shared_gpud_control_sock(
    paths: &XsimPaths,
    env_vars: &BTreeMap<String, String>,
    key: &str,
) -> PathBuf {
    let slug = short_udid_slug(&format!("{}/{key}", paths.state_dir.display()));
    let filename = format!("gctl-{slug}.sock");
    if let Some(xdg) = env_vars.get("XDG_RUNTIME_DIR")
        && !xdg.trim().is_empty()
    {
        let cand = PathBuf::from(xdg.trim()).join("xs").join(&filename);
        if cand.as_os_str().len() <= 100 {
            return cand;
        }
    }
    let state_cand = paths.state_dir.join("s").join(&filename);
    if state_cand.as_os_str().len() <= 100 {
        return state_cand;
    }
    PathBuf::from("/tmp").join("xsim-s").join(filename)
}

fn with_gpud_registry_lock<T>(
    state_dir: &Path,
    op: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    let gpud_dir = state_dir.join("fleet").join("gpud");
    fs::create_dir_all(&gpud_dir)
        .map_err(|e| format!("create `{}` failed: {e}", gpud_dir.display()))?;
    let lock_path = state_dir.join("fleet").join("gpud.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("open `{}` failed: {e}", lock_path.display()))?;
    lock_file
        .lock()
        .map_err(|e| format!("flock `{}` failed: {e}", lock_path.display()))?;
    let res = op(&gpud_dir);
    drop(lock_file.unlock());
    res
}

fn gpud_launch_fingerprint(
    gpud_bin: &Path,
    cache_dir: &Path,
    max_clients: u32,
    env_vars: &BTreeMap<String, String>,
) -> String {
    let meta = fs::metadata(gpud_bin).ok();
    let len = meta.as_ref().map_or(0, fs::Metadata::len);
    let mtime = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()));
    let bin = fs::canonicalize(gpud_bin).unwrap_or_else(|_| gpud_bin.to_path_buf());
    let debug = u8::from(debug_logs_enabled(env_vars));
    let clients = max_clients.max(8);
    let secs = mtime.0;
    let nanos = mtime.1;
    format!(
        "{}|{len}|{secs}.{nanos}|{}|{clients}|{debug}",
        bin.display(),
        cache_dir.display(),
    )
}

fn find_live_shared_gpud(
    gpud_dir: &Path,
    backend: &str,
    requested_uuid: Option<&str>,
    idle_secs: u64,
    expected_fingerprint: &str,
) -> Result<Option<SharedGpudRegistryEntry>, String> {
    let entries = fs::read_dir(gpud_dir).map_err(|e| format!("read gpud registry: {e}"))?;
    for ent in entries.flatten() {
        let path = ent.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(entry) = read_json_file::<SharedGpudRegistryEntry>(&path) else {
            continue;
        };
        let uuid_match = match requested_uuid {
            Some(want) => entry.vulkan_device_uuid.as_deref() == Some(want),
            None => entry.backend == backend,
        };
        if read_proc_start_ticks(entry.pid) != Some(entry.start_ticks) {
            drop(fs::remove_file(&path));
            continue;
        }
        if !uuid_match {
            continue;
        }
        // Retire an idle daemon when its timeout, binary, or launch config changed.
        if entry.active_scopes.is_empty()
            && (idle_secs != entry.idle_timeout_secs
                || entry.launch_fingerprint != expected_fingerprint)
        {
            terminate_pid_if_owned(entry.pid);
            if read_proc_start_ticks(entry.pid) == Some(entry.start_ticks) {
                return Err(format!("shared gpud pid {} still running", entry.pid));
            }
            drop(fs::remove_file(&path));
            continue;
        }
        // A busy daemon may briefly miss a ping. Never unlink a live daemon's
        // socket or orphan its other active scopes.
        let ping = || gpud_rpc_call(&entry.control_sock, MVH_OP_PING, 0, 0, &[]);
        if let Err(err) = ping().or_else(|_| {
            thread::sleep(Duration::from_millis(50));
            ping()
        }) {
            // A timeout can close the listener before the cache flush completes.
            if entry.active_scopes.is_empty()
                && wait_for_pid_exit(entry.pid, entry.start_ticks, GPUD_SHUTDOWN_GRACE)
            {
                drop(fs::remove_file(&path));
                continue;
            }
            return Err(format!("shared gpud pid {} unavailable: {err}", entry.pid));
        }
        return Ok(Some(entry));
    }
    Ok(None)
}

#[expect(
    clippy::too_many_arguments,
    reason = "spawns one shared per-UUID xsim-gpud daemon for fleet multiplexing"
)]
fn spawn_shared_gpud_process(
    paths: &XsimPaths,
    gpud_dir: &Path,
    gpud_bin: &Path,
    key: &str,
    backend: &str,
    requested_uuid: Option<&str>,
    max_clients: u32,
    env_vars: &BTreeMap<String, String>,
) -> Result<SharedGpudRegistryEntry, String> {
    let default_cache = paths.state_dir.join("fleet/gpud-cache").join(key);
    let cache_dir = gpud_cache_dir(paths, backend, env_vars, default_cache)?;
    let control_sock = resolve_shared_gpud_control_sock(paths, env_vars, key);
    if let Some(parent) = control_sock.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create `{}` failed: {e}", parent.display()))?;
    }
    drop(fs::remove_file(&control_sock));
    let log_path = gpud_dir.join(format!("{key}.log"));
    drop(fs::remove_file(&log_path));
    let log_file = File::create(&log_path)
        .map_err(|e| format!("create `{}` failed: {e}", log_path.display()))?;
    let mut args = vec![
        "--socket".to_owned(),
        control_sock.display().to_string(),
        "--cache-dir".to_owned(),
        cache_dir.display().to_string(),
        "--backend".to_owned(),
        backend.to_owned(),
        "--max-clients".to_owned(),
        max_clients.max(8).to_string(),
    ];
    let idle_timeout_secs = gpud_idle_secs(env_vars);
    let launch_fingerprint = gpud_launch_fingerprint(gpud_bin, &cache_dir, max_clients, env_vars);
    if idle_timeout_secs > 0 {
        args.extend([
            "--idle-timeout-secs".to_owned(),
            idle_timeout_secs.to_string(),
        ]);
    }
    if let Some(uuid) = requested_uuid {
        args.push("--device-uuid".to_owned());
        args.push(uuid.to_owned());
    }
    if !debug_logs_enabled(env_vars) {
        args.push("--quiet".to_owned());
    }
    let child = spawn_gpud_child(
        gpud_bin,
        &args,
        &log_file,
        backend,
        GpudMode::Shared,
        env_vars,
    )?;
    let pid = ready_gpud_pid(
        child,
        &control_sock,
        &log_path,
        gpud_start_timeout(env_vars),
    )?;
    let start_ticks = read_proc_start_ticks(pid).unwrap_or(0);
    let vulkan_device_uuid = requested_uuid
        .map(str::to_owned)
        .or_else(|| parse_gpud_ready_uuid(&log_path));
    let ready = fs::read_to_string(&log_path).unwrap_or_default();
    let idle_timeout_secs = shared_idle_after_ready(backend, env_vars, &ready);
    Ok(SharedGpudRegistryEntry {
        key: key.to_owned(),
        pid,
        start_ticks,
        control_sock,
        vulkan_device_uuid,
        backend: backend.to_owned(),
        idle_timeout_secs,
        launch_fingerprint,
        next_scope_id: 1,
        active_scopes: BTreeMap::new(),
    })
}

#[derive(Clone, Copy)]
enum GpudMode {
    Dedicated { active: u32 },
    Shared,
}

impl GpudMode {
    fn lavapipe_threads(self, host_cpus: u32) -> u32 {
        match self {
            Self::Dedicated { active: 0 | 1 } => host_cpus.clamp(4, 8),
            Self::Dedicated { active } => (host_cpus / active).clamp(2, 4),
            Self::Shared => (host_cpus.saturating_mul(3) / 4).clamp(4, 8),
        }
    }
}

fn explicit_lp_threads(env_vars: &BTreeMap<String, String>) -> Option<&str> {
    env_vars
        .get("LP_NUM_THREADS")
        .map(String::as_str)
        .filter(|v| !v.trim().is_empty())
}

fn dedicated_gpud_mode(
    supervisor: &FleetSupervisor,
    backend: &str,
    env_vars: &BTreeMap<String, String>,
) -> Result<GpudMode, String> {
    let active =
        if backend.eq_ignore_ascii_case("lavapipe") && explicit_lp_threads(env_vars).is_none() {
            // Admission already holds this boot's lease. Handoff keeps it live through standby.
            let count = supervisor
                .list_leases()?
                .iter()
                .filter(|lease| lease.owner_kind == LeaseOwnerKind::Simctl)
                .count();
            u32::try_from(count).map_err(|e| format!("active device count: {e}"))?
        } else {
            0
        };
    Ok(GpudMode::Dedicated { active })
}

fn configure_gpud_env(
    cmd: &mut Command,
    backend: &str,
    mode: GpudMode,
    host_cpus: u32,
    env_vars: &BTreeMap<String, String>,
) {
    if let Some(value) = explicit_lp_threads(env_vars) {
        cmd.env("LP_NUM_THREADS", value);
    } else if backend.eq_ignore_ascii_case("lavapipe") {
        cmd.env(
            "LP_NUM_THREADS",
            mode.lavapipe_threads(host_cpus).to_string(),
        );
    }
    if let Some(value) = env_vars.get("XSIM_GPUD_KSM") {
        cmd.env("XSIM_GPUD_KSM", value);
    } else {
        cmd.env_remove("XSIM_GPUD_KSM");
    }
    if frame_trace_enabled(env_vars) {
        cmd.env("XSIM_FRAME_TRACE", "1");
    } else {
        cmd.env_remove("XSIM_FRAME_TRACE");
    }
}

fn ready_gpud_pid(
    mut child: Child,
    socket: &Path,
    log: &Path,
    timeout: Duration,
) -> Result<u32, String> {
    let pid = child.id();
    if let Err(err) = wait_for_gpud_ready(&mut child, socket, log, timeout) {
        drop(child.kill());
        drop(child.wait());
        return Err(err);
    }
    Ok(pid)
}

fn spawn_gpud_child(
    gpud_bin: &Path,
    args: &[String],
    stdout_file: &File,
    backend: &str,
    mode: GpudMode,
    env_vars: &BTreeMap<String, String>,
) -> Result<Child, String> {
    let mut cmd = Command::new(gpud_bin);
    cmd.args(args);
    configure_gpud_env(
        &mut cmd,
        backend,
        mode,
        detect_host_cpu_count().unwrap_or(1),
        env_vars,
    );
    spawn_isolated_daemon("gpud", &mut cmd, Some((stdout_file, stdout_file)))
        .map_err(|e| format!("spawn `{}` failed: {e}", gpud_bin.display()))
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinates shared xsim-gpud lookup/spawn and scoped device endpoint binding under gpud.lock"
)]
fn acquire_shared_gpud(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    udid: &str,
    socket_dir: &Path,
    gpud_bin: &Path,
    backend: &str,
    requested_uuid: Option<&str>,
    max_clients: u32,
    env_vars: &BTreeMap<String, String>,
) -> Result<GpudLaunchOutcome, String> {
    with_gpud_registry_lock(&paths.state_dir, |gpud_dir| {
        let mut newly_spawned_pid = None;
        let key =
            requested_uuid.map_or_else(|| format!("default-{backend}"), |u| format!("uuid-{u}"));
        let default_cache = paths.state_dir.join("fleet/gpud-cache").join(&key);
        let cache_dir = gpud_cache_dir(paths, backend, env_vars, default_cache)?;
        let expected_fp = gpud_launch_fingerprint(gpud_bin, &cache_dir, max_clients, env_vars);
        let mut entry = if let Some(live) = find_live_shared_gpud(
            gpud_dir,
            backend,
            requested_uuid,
            gpud_idle_secs(env_vars),
            &expected_fp,
        )? {
            live
        } else {
            let spawned = spawn_shared_gpud_process(
                paths,
                gpud_dir,
                gpud_bin,
                &key,
                backend,
                requested_uuid,
                max_clients,
                env_vars,
            )?;
            newly_spawned_pid = Some(spawned.pid);
            spawned
        };

        let scope_id = entry.active_scopes.get(udid).copied().unwrap_or_else(|| {
            let id = entry.next_scope_id.max(1);
            entry.next_scope_id = id.saturating_add(1);
            id
        });
        if let Err(err) =
            bind_device_endpoint(&mut entry, scope_id, udid, layout, socket_dir, gpud_dir)
        {
            if let Some(pid) = newly_spawned_pid {
                terminate_pid_if_owned(pid);
                drop(fs::remove_file(&entry.control_sock));
                return Err(err);
            }
            if !err.to_ascii_lowercase().contains("device lost") {
                return Err(err);
            }
            entry = replace_poisoned_shared_gpud(
                paths,
                layout,
                udid,
                socket_dir,
                gpud_dir,
                gpud_bin,
                backend,
                requested_uuid,
                max_clients,
                env_vars,
                &entry,
            )?;
        }
        Ok(GpudLaunchOutcome {
            dedicated_pid: None,
            vulkan_uuid: entry.vulkan_device_uuid,
        })
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "replaces a shared xsim-gpud poisoned by Vulkan DeviceLost under gpud.lock"
)]
fn replace_poisoned_shared_gpud(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    udid: &str,
    socket_dir: &Path,
    gpud_dir: &Path,
    gpud_bin: &Path,
    backend: &str,
    requested_uuid: Option<&str>,
    max_clients: u32,
    env_vars: &BTreeMap<String, String>,
    poisoned: &SharedGpudRegistryEntry,
) -> Result<SharedGpudRegistryEntry, String> {
    terminate_pid_if_owned(poisoned.pid);
    drop(fs::remove_file(&poisoned.control_sock));
    drop(fs::remove_file(
        gpud_dir.join(format!("{}.json", poisoned.key)),
    ));
    let key = requested_uuid.map_or_else(|| format!("default-{backend}"), |u| format!("uuid-{u}"));
    let mut replacement = spawn_shared_gpud_process(
        paths,
        gpud_dir,
        gpud_bin,
        &key,
        backend,
        requested_uuid,
        max_clients,
        env_vars,
    )?;
    let next_scope = replacement.next_scope_id.max(1);
    replacement.next_scope_id = next_scope.saturating_add(1);
    if let Err(err) = bind_device_endpoint(
        &mut replacement,
        next_scope,
        udid,
        layout,
        socket_dir,
        gpud_dir,
    ) {
        terminate_pid_if_owned(replacement.pid);
        drop(fs::remove_file(&replacement.control_sock));
        return Err(err);
    }
    Ok(replacement)
}

fn bind_device_endpoint(
    entry: &mut SharedGpudRegistryEntry,
    scope_id: u64,
    udid: &str,
    layout: &DeviceLayout,
    socket_dir: &Path,
    gpud_dir: &Path,
) -> Result<(), String> {
    let payload = format!(
        "{}\n{}\n{}\n",
        socket_dir.join("gpud.sock").display(),
        socket_dir.join("frames.shm").display(),
        socket_dir.join("display.sock").display(),
    );
    let bind = || {
        gpud_rpc_call(
            &entry.control_sock,
            MVH_OP_BIND_DEVICE_ENDPOINT,
            scope_id,
            MVH_FLAG_INLINE_BYTES,
            payload.as_bytes(),
        )
    };
    // Retry a connection failure only. A lost reply could mean the bind already ran.
    bind()
        .or_else(|err| {
            if !err.starts_with("connect ") {
                return Err(err);
            }
            thread::sleep(Duration::from_millis(50));
            bind()
        })
        .map_err(|e| format!("bind shared gpud endpoint for {udid}, scope {scope_id}: {e}"))?;
    entry.active_scopes.insert(udid.to_owned(), scope_id);
    let reg_path = gpud_dir.join(format!("{}.json", entry.key));
    let binding = SessionGpudBinding {
        shared: true,
        registry_key: entry.key.clone(),
        scope_id,
        control_sock: entry.control_sock.clone(),
        gpud_pid: entry.pid,
        vulkan_device_uuid: entry.vulkan_device_uuid.clone(),
    };
    let path = layout.session_dir.join("fleet-gpud.json");
    let persisted =
        write_json_atomic(&path, &binding).and_then(|()| write_json_atomic(&reg_path, entry));
    if persisted.is_err() {
        drop(fs::remove_file(&path));
        drop(gpud_rpc_call(
            &entry.control_sock,
            MVH_OP_UNBIND_DEVICE_ENDPOINT,
            scope_id,
            0,
            &[],
        ));
    }
    persisted
}

// Auto selection happens inside the daemon. Retire a software fallback on
// last unbind unless the operator explicitly requested reuse or an idle timer.
fn shared_idle_after_ready(backend: &str, env: &BTreeMap<String, String>, log: &str) -> u64 {
    let software = log
        .lines()
        .find(|line| line.starts_with("xsim-gpud ready "))
        .is_some_and(|line| {
            line.split_whitespace()
                .any(|field| field == "backend=lavapipe_memfd")
        });
    if backend.eq_ignore_ascii_case("auto")
        && software
        && !env_flag_is_truthy(env, "XSIM_GPUD_SHARED")
        && !env.contains_key("XSIM_GPUD_IDLE_SECS")
    {
        return 0;
    }
    gpud_idle_secs(env)
}

fn gpud_idle_secs(env: &BTreeMap<String, String>) -> u64 {
    const DEFAULT_IDLE_SECS: u64 = 300;
    if env_flag_is_truthy(env, "XSIM_TEST_ISOLATION") {
        return 0;
    }
    env.get("XSIM_GPUD_IDLE_SECS")
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(DEFAULT_IDLE_SECS)
}

fn release_shared_gpud_for_session(state_dir: &Path, session_dir: &Path, udid: &str) {
    let binding_path = session_dir.join("fleet-gpud.json");
    let Ok(binding) = read_json_file::<SessionGpudBinding>(&binding_path) else {
        return;
    };
    drop(fs::remove_file(&binding_path));
    if !binding.shared {
        return;
    }
    drop(with_gpud_registry_lock(state_dir, |gpud_dir| {
        let reg_path = gpud_dir.join(format!("{}.json", binding.registry_key));
        if let Ok(mut entry) = read_json_file::<SharedGpudRegistryEntry>(&reg_path)
            && entry.pid == binding.gpud_pid
            && entry.active_scopes.get(udid) == Some(&binding.scope_id)
        {
            let unbound = gpud_rpc_call(
                &binding.control_sock,
                MVH_OP_UNBIND_DEVICE_ENDPOINT,
                binding.scope_id,
                0,
                &[],
            )
            .is_ok();

            entry.active_scopes.remove(udid);
            if entry.active_scopes.is_empty() && (!unbound || entry.idle_timeout_secs == 0) {
                if read_proc_start_ticks(entry.pid) == Some(entry.start_ticks) {
                    terminate_pid_if_owned(entry.pid);
                }
                drop(fs::remove_file(&entry.control_sock));
                drop(fs::remove_file(&reg_path));
            } else {
                drop(write_json_atomic(&reg_path, &entry));
            }
        }
        Ok(())
    }));
}

fn gpud_cache_dir(
    paths: &XsimPaths,
    backend: &str,
    env_vars: &BTreeMap<String, String>,
    default_cache: PathBuf,
) -> Result<PathBuf, String> {
    // The runtime locks cache updates and atomically publishes checksummed entries.
    let dir = if backend.eq_ignore_ascii_case("lavapipe")
        && !env_flag_is_truthy(env_vars, "XSIM_TEST_ISOLATION")
    {
        paths.state_dir.join("fleet/gpud-cache/lavapipe")
    } else {
        default_cache
    };
    fs::create_dir_all(&dir).map_err(|e| format!("create `{}` failed: {e}", dir.display()))?;
    Ok(dir)
}

fn dedicated_gpud_cache(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    backend: &str,
    env_vars: &BTreeMap<String, String>,
) -> Result<PathBuf, String> {
    let default = if env_flag_is_truthy(env_vars, "XSIM_TEST_ISOLATION") {
        layout.gpud_cache_dir.clone()
    } else {
        paths
            .state_dir
            .join("fleet/gpud-cache")
            .join(format!("default-{backend}"))
    };
    gpud_cache_dir(paths, backend, env_vars, default)
}

fn start_gpud_daemon(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    udid: &str,
    socket_dir: &Path,
    env_vars: &BTreeMap<String, String>,
    policy: &HostAdmissionPolicy,
) -> Result<GpudLaunchOutcome, String> {
    let gpud_bin = resolve_host_bin(env_vars, "XSIM_GPUD_BIN", "xsim-gpud");
    let backend = CiProfile::from_env(env_vars)?.gpu_backend;
    let requested_uuid = requested_gpu_uuid(backend, env_vars)?;
    if should_use_shared_gpud(backend, &gpud_bin, env_vars) {
        return acquire_shared_gpud(
            paths,
            layout,
            udid,
            socket_dir,
            &gpud_bin,
            backend,
            requested_uuid.as_deref(),
            policy.max_booted_devices,
            env_vars,
        );
    }

    let cache_dir = dedicated_gpud_cache(paths, layout, backend, env_vars)?;
    let gpud_log_path = layout.host_logs_dir.join("gpud.log");
    drop(fs::remove_file(&gpud_log_path));
    let gpud_log =
        File::create(&gpud_log_path).map_err(|e| format!("create gpud.log failed: {e}"))?;
    let gpud_sock = socket_dir.join("gpud.sock");
    let mut args = vec![
        "--socket".to_owned(),
        gpud_sock.display().to_string(),
        "--cache-dir".to_owned(),
        cache_dir.display().to_string(),
        "--shm-path".to_owned(),
        socket_dir.join("frames.shm").display().to_string(),
        "--display-socket".to_owned(),
        socket_dir.join("display.sock").display().to_string(),
        "--backend".to_owned(),
        backend.to_owned(),
    ];
    if let Some(uuid) = requested_uuid.as_deref() {
        args.push("--device-uuid".to_owned());
        args.push(uuid.to_owned());
    }
    if !debug_logs_enabled(env_vars) {
        args.push("--quiet".to_owned());
    }
    let supervisor = FleetSupervisor::new(&paths.state_dir, *policy);
    let mode = dedicated_gpud_mode(&supervisor, backend, env_vars)?;
    let child = spawn_gpud_child(&gpud_bin, &args, &gpud_log, backend, mode, env_vars)?;
    let pid = ready_gpud_pid(
        child,
        &gpud_sock,
        &gpud_log_path,
        gpud_start_timeout(env_vars),
    )?;
    let vulkan_uuid = requested_uuid.or_else(|| parse_gpud_ready_uuid(&gpud_log_path));
    Ok(GpudLaunchOutcome {
        dedicated_pid: Some(pid),
        vulkan_uuid,
    })
}

fn resolve_simctl_control_bin() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && exe.file_stem().and_then(|s| s.to_str()) == Some("xsim")
    {
        return exe;
    }
    PathBuf::from("xsim")
}

fn append_serve_options(
    args: &mut Vec<String>,
    dyld_cache: Option<&Path>,
    env_vars: &BTreeMap<String, String>,
) {
    if !debug_logs_enabled(env_vars) {
        args.push("--quiet".to_owned());
    }
    if frame_trace_enabled(env_vars) {
        args.push("--frame-trace".to_owned());
    }
    if let Some(codec) = env_vars
        .get("XSIM_H264_CODEC")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        args.push("--codec".to_owned());
        args.push(codec.to_owned());
    }
    if let Some(dir) = dyld_cache
        && !env_flag_is_falsy(env_vars, "XSIM_DYLD_PREFETCH")
    {
        args.push("--prefetch-dyld-dir".to_owned());
        args.push(dir.display().to_string());
    }
}

// Limit glibc arenas and let large screenshot buffers return to the OS on free.
fn serve_allocator_env(env: &BTreeMap<String, String>) -> [(&'static str, &str); 2] {
    [
        ("MALLOC_ARENA_MAX", "2"),
        ("MALLOC_MMAP_THRESHOLD_", "131072"),
    ]
    .map(|(key, default)| (key, env.get(key).map_or(default, String::as_str)))
}

fn start_serve_daemon(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    udid: &str,
    engine: ContainerEngine,
    socket_dir: &Path,
    env_vars: &BTreeMap<String, String>,
    dyld_cache: Option<&Path>,
) -> Result<u32, String> {
    let serve_bin = resolve_host_bin(env_vars, "XSIM_SERVE_BIN", "xsim-serve");
    let serve_log_path = layout.host_logs_dir.join("serve.log");
    drop(fs::remove_file(&serve_log_path));
    let serve_log =
        File::create(&serve_log_path).map_err(|e| format!("create serve.log failed: {e}"))?;
    let serve_err = serve_log
        .try_clone()
        .map_err(|e| format!("clone serve.log fd failed: {e}"))?;
    let serve_sock = socket_dir.join("serve.sock");
    let simctl_bin = resolve_simctl_control_bin();
    let mut args = vec![
        "--display-socket".to_owned(),
        socket_dir.join("display.sock").display().to_string(),
        "--input-socket".to_owned(),
        socket_dir.join("input.sock").display().to_string(),
        "--a11y-socket".to_owned(),
        socket_dir.join("a11y.sock").display().to_string(),
        "--audio-socket".to_owned(),
        socket_dir.join("audio.sock").display().to_string(),
        "--webinspector-socket".to_owned(),
        socket_dir.join("webinspector.sock").display().to_string(),
        "--mdns-socket".to_owned(),
        socket_dir.join("mdns.sock").display().to_string(),
        "--shm-path".to_owned(),
        socket_dir.join("frames.shm").display().to_string(),
        "--serve-socket".to_owned(),
        serve_sock.display().to_string(),
        "--simctl-bin".to_owned(),
        simctl_bin.display().to_string(),
        "--simctl-udid".to_owned(),
        udid.to_owned(),
        "--simctl-state-dir".to_owned(),
        paths.state_dir.display().to_string(),
        "--simctl-runtimes-dir".to_owned(),
        paths.runtimes_dir.display().to_string(),
        "--simctl-engine".to_owned(),
        engine.as_str().to_owned(),
    ];
    append_serve_options(&mut args, dyld_cache, env_vars);
    let network = container_network_mode(engine, env_vars)?;
    if host_ports_need_socket_bridge(network) {
        for port in parse_allow_host_ports_env(env_vars)? {
            args.push("--allow-host-port".to_owned());
            args.push(port.to_string());
        }
    }
    let mut cmd = Command::new(&serve_bin);
    cmd.args(&args).envs(serve_allocator_env(env_vars));
    let mut child = spawn_isolated_daemon("serve", &mut cmd, Some((&serve_log, &serve_err)))
        .map_err(|e| format!("spawn `{}` failed: {e}", serve_bin.display()))?;
    let pid = child.id();
    if let Err(err) = wait_for_serve_ready(
        &mut child,
        &serve_sock,
        &serve_log_path,
        Duration::from_secs(10),
    ) {
        drop(child.kill());
        drop(child.wait());
        return Err(err);
    }
    Ok(pid)
}

fn insert_run_env_arg(argv: &mut Vec<String>, key: &str, value: &str) -> Result<(), String> {
    let run = argv
        .iter()
        .position(|arg| arg == "run")
        .ok_or_else(|| "container launch argv missing `run` verb".to_owned())?;
    let value = value.trim();
    if !value.is_empty() {
        let at = run + 1;
        argv.splice(at..at, ["-e".to_owned(), format!("{key}={value}")]);
    }
    Ok(())
}

/// The image that `XSIM_OCI_IMAGE` names, or `default`: the pinned image, or the one of a runtime.
#[must_use]
pub fn active_image(env_vars: &BTreeMap<String, String>, default: &str) -> String {
    env_vars
        .get("XSIM_OCI_IMAGE")
        .map(|image| image.trim())
        .filter(|image| !image.is_empty())
        .unwrap_or(default)
        .to_owned()
}

pub(crate) fn resolve_detached_image(
    runtime: &DiscoveredRuntime,
    env_vars: &BTreeMap<String, String>,
) -> String {
    active_image(env_vars, &runtime.manifest.image)
}

#[expect(
    clippy::too_many_arguments,
    reason = "detached OCI boot command construction"
)]
fn build_detached_run_argv_with_options(
    layout: &DeviceLayout,
    runtime: &DiscoveredRuntime,
    udid: &str,
    session_id: &str,
    socket_dir: &Path,
    boot_script: &Path,
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
    mut opts: ContainerLaunchOptions,
) -> Result<(&'static str, Vec<String>), String> {
    let boot_profile = if env_vars
        .get("XSIM_BOOT_PROFILE")
        .is_some_and(|v| v.trim() == "fast")
    {
        "fast".to_owned()
    } else {
        "full".to_owned()
    };
    let mut manifest = runtime.manifest.clone();
    manifest.image = resolve_detached_image(runtime, env_vars);
    let launch = PreparedSessionLaunch {
        engine,
        session_id: session_id.to_owned(),
        udid: udid.to_owned(),
        prepared_dir: runtime.prepared_dir.clone(),
        manifest,
        session_dir: layout.session_dir.clone(),
        socket_dir: socket_dir.to_path_buf(),
        boot_script_host_path: boot_script.to_path_buf(),
        metal_enabled: true,
        debug_logs: debug_logs_enabled(env_vars),
        refresh_centihz: refresh_centihz(env_vars, &runtime.device_type_name),
        boot_profile,
        frame_trace: frame_trace_enabled(env_vars),
        host_tz: Some(host_tz_from_env(env_vars)),
        diagnostics: GuestDiagnostics {
            iosurface_diag: env_flag_is_one(env_vars, "XSIM_IOSURFACE_DIAG"),
            capture_ui_daemon_logs: env_flag_is_one(env_vars, "XSIM_CAPTURE_UI_DAEMON_LOGS"),
        },
    };
    let seccomp_path = write_seccomp_profile(&layout.session_dir)?;
    opts.isolation.seccomp = ContainerSeccompPosture::CustomProfile(seccomp_path);
    if engine == ContainerEngine::Docker {
        opts.etc_overlay_dir =
            prepare_docker_etc_overlay(socket_dir, &layout.session_dir, udid, &opts.isolation)?;
    }
    let (binary, mut argv) = launch
        .to_detached_run_argv_with_options(&opts)
        .map_err(|e| format!("container spec error: {e}"))?;
    match_ipv6_of_computer(opts.isolation.network, &mut argv);
    insert_run_env_arg(&mut argv, "XSIM_HOST_MDNS", "1")?;
    if host_ports_need_socket_bridge(opts.isolation.network) {
        let ports = parse_allow_host_ports_env(env_vars)?;
        if !ports.is_empty() {
            let joined = ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(",");
            insert_run_env_arg(&mut argv, "XSIM_ALLOW_HOST_PORTS", &joined)?;
            // pasta copies the host's LAN address into the container.
            if opts.isolation.network == ContainerNetworkMode::PastaIsolated {
                insert_run_env_arg(&mut argv, "XSIM_HAS_HOST_ADDRESS", "1")?;
            }
        }
    }
    if runtime.device_type_name != runtime.manifest.coresim.device_type_name {
        insert_run_env_arg(
            &mut argv,
            "XSIM_DEVICE_TYPE_NAME",
            &runtime.device_type_name,
        )?;
    }
    if let Some(value) = env_vars.get("XSIM_DEFERRED_TIMEOUT_SECS") {
        insert_run_env_arg(&mut argv, "XSIM_DEFERRED_TIMEOUT_SECS", value)?;
    }
    if env_flag_is_one(env_vars, "XSIM_GUEST_KSM") {
        insert_run_env_arg(&mut argv, "XSIM_GUEST_KSM", "1")?;
    }
    Ok((binary, argv))
}

// Publish from the inspection worker so a blocked health request cannot delay
// other callers' /proc checks. This is also the final record for the boot.
fn record_container_identity(
    paths: &XsimPaths,
    record: &SessionRecord,
) -> Result<SessionRecord, String> {
    let mut updated = record.clone();
    let pid = inspect_container_init_pid(&record.engine, &record.container_name);
    updated.container_pid = pid;
    updated.container_starttime = pid.and_then(read_proc_starttime);
    updated.cgroup_freeze_path = pid.and_then(discover_cgroup_freeze_path);
    save_session_record(paths, &updated)?;
    Ok(updated)
}

fn wait_launched_container_and_record(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    device: &StoredDevice,
    daemons: &SpawnedDaemons,
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
    on_progress: &mut dyn FnMut(&str),
) -> Result<(SessionRecord, BootWatch), String> {
    let timeout_secs = env_vars
        .get("XSIM_BOOT_TIMEOUT_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_BOOT_TIMEOUT_SECS);
    let serve_starttime = read_proc_starttime(daemons.serve_pid);
    let temp_rec = SessionRecord {
        udid: device.udid.clone(),
        engine: engine.as_str().to_owned(),
        container_name: daemons.container_name.clone(),
        gpud_pid: daemons.gpud_pid,
        serve_pid: Some(daemons.serve_pid),
        serve_starttime,
        power_pid: Some(daemons.power_pid),
        container_pid: None,
        container_starttime: None,
        cgroup_freeze_path: None,
        standby: false,
        socket_dir: daemons.socket_dir.clone(),
        session_dir: layout.session_dir.clone(),
    };
    save_session_record(paths, &temp_rec)?;
    on_progress("[boot 4/5] Waiting for guest launchd_sim and first SpringBoard frame...");
    let identity = OnceLock::new();
    thread::scope(|scope| {
        let watch = scope.spawn(|| BootWatch::start(paths, &temp_rec));
        let inspect = scope.spawn(|| {
            let record = record_container_identity(paths, &temp_rec)?;
            identity.get_or_init(|| (record.container_pid, record.container_starttime));
            Ok::<_, String>(record)
        });
        let watch = watch
            .join()
            .map_err(|_| "boot watch startup failed".to_owned())??;
        let ready = wait_for_boot_ready_since_with_progress(
            &temp_rec,
            Instant::now(),
            Duration::from_secs(timeout_secs),
            on_progress,
            || {
                identity
                    .get()
                    .and_then(|&(pid, ticks)| proc_pid_alive(pid, ticks))
            },
        );
        let result = inspect
            .join()
            .map_err(|_| "container inspection failed".to_owned())??;
        ready.map(|()| (result, watch))
    })
}

/// Poll `serve.sock` `/health` until the simulator emits at least one frame and connects Indigo input.
///
/// # Errors
/// Returns an error string if the container exits before ready or timeout expires.
pub fn wait_for_boot_ready(record: &SessionRecord, timeout: Duration) -> Result<(), String> {
    wait_for_boot_ready_since(record, Instant::now(), timeout)
}

/// Share the caller's start time so readiness errors report the full command budget.
pub(crate) fn wait_for_boot_ready_since(
    record: &SessionRecord,
    start: Instant,
    timeout: Duration,
) -> Result<(), String> {
    wait_for_boot_ready_since_with_progress(record, start, timeout, &mut |_| {}, || {
        fast_proc_alive(record)
    })
}

fn wait_for_boot_ready_since_with_progress(
    record: &SessionRecord,
    start: Instant,
    timeout: Duration,
    on_progress: &mut dyn FnMut(&str),
    proc_alive: impl Fn() -> Option<bool>,
) -> Result<(), String> {
    let serve_sock = record.socket_dir.join("serve.sock");
    let phases_path = record.session_dir.join("boot-phases.json");
    let mut reported_phases = 0_u8;
    let mut last_liveness_check = Instant::now();
    loop {
        // A zero timeout requests one probe without retries.
        let budget = if timeout.is_zero() {
            HTTP_TIMEOUT
        } else {
            HTTP_TIMEOUT.min(timeout.saturating_sub(start.elapsed()))
        };
        if !budget.is_zero()
            && let Ok(body) = timed_get(&serve_sock, "/health", budget)
            && let Ok(health) = serde_json::from_slice::<ServeHealth>(&body)
            && health.ok
            && health.frames_received >= 1
            && health.input_connected
        {
            report_guest_boot_phase(&phases_path, &mut reported_phases, on_progress);
            on_progress(&format_boot_timing_summary(&phases_path, start.elapsed()));
            return Ok(());
        }
        let now = Instant::now();
        if now.duration_since(start) >= timeout {
            break;
        }
        if now.duration_since(last_liveness_check) >= Duration::from_secs(1) {
            last_liveness_check = now;
            report_guest_boot_phase(&phases_path, &mut reported_phases, on_progress);
            if fast_serve_alive(record) == Some(false) {
                return Err("xsim-serve exited before simulator readiness".to_owned());
            }
            let alive = proc_alive().or_else(|| {
                inspect_container_running_paused(&record.engine, &record.container_name)
                    .map(|(running, _)| running)
            });
            if alive == Some(false) {
                let tail = read_container_logs_tail(&record.engine, &record.container_name);
                return Err(format!(
                    "container `{}` stopped before simulator readiness: {tail}",
                    record.container_name
                ));
            }
        }
        thread::sleep(Duration::from_millis(10).min(timeout.saturating_sub(start.elapsed())));
    }
    Err(format!(
        "timed out after {}s waiting for simulator readiness",
        timeout
            .as_secs()
            .saturating_add(u64::from(timeout.subsec_nanos() != 0))
    ))
}

fn report_guest_boot_phase(
    phases_path: &Path,
    reported_bitmask: &mut u8,
    on_progress: &mut dyn FnMut(&str),
) {
    let Ok(raw) = fs::read_to_string(phases_path) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return;
    };
    let Some(phases) = val.get("phases_ms").and_then(|v| v.as_object()) else {
        return;
    };
    for (bit, key, label) in [
        (
            1_u8,
            "darlingserver_ready_ms",
            "guest launchd environment initialized",
        ),
        (
            2_u8,
            "register_and_import_ui_ms",
            "SpringBoard UI jobs dispatched",
        ),
        (4_u8, "first_frame_ms", "first guest display frame rendered"),
    ] {
        if (*reported_bitmask & bit) == 0 && phases.contains_key(key) {
            *reported_bitmask |= bit;
            on_progress(&format!("  [guest] {label}"));
        }
    }
}

fn format_boot_timing_summary(phases_path: &Path, wait_elapsed: Duration) -> String {
    let total_s = wait_elapsed.as_secs_f64();
    let Ok(raw) = fs::read_to_string(phases_path) else {
        return format!("  [boot] Phases: first frame in {total_s:.1}s");
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return format!("  [boot] Phases: first frame in {total_s:.1}s");
    };
    let Some(phases) = val.get("phases_ms").and_then(|v| v.as_object()) else {
        return format!("  [boot] Phases: first frame in {total_s:.1}s");
    };
    let mut parts = Vec::new();
    for (label, key) in [
        ("prepare", "prepare_stage_ms"),
        ("services", "host_services_ms"),
        ("first_frame", "first_frame_ms"),
    ] {
        if let Some(ms) = phases.get(key).and_then(serde_json::Value::as_f64) {
            parts.push(format!("{label}={:.1}s", ms / 1000.0));
        }
    }
    if parts.is_empty() {
        format!("  [boot] Phases: first frame in {total_s:.1}s")
    } else {
        format!(
            "  [boot] Phases: first frame in {total_s:.1}s ({})",
            parts.join(", ")
        )
    }
}

/// Freeze a booted simulator container to zero CPU via cgroup v2 `cgroup.freeze` (or engine `pause`).
///
/// # Errors
/// Returns an error string if freezing fails or persisting `session.json` fails.
pub fn standby_device(paths: &XsimPaths, record: &SessionRecord) -> Result<SessionRecord, String> {
    let freeze_path = record
        .cgroup_freeze_path
        .clone()
        .or_else(|| record.container_pid.and_then(discover_cgroup_freeze_path));
    let froze_direct = freeze_path.as_deref().is_some_and(|path| {
        if request_cgroup_freeze(path, true).is_ok() {
            drop(wait_cgroup_frozen(path, true, Duration::from_millis(500)));
            true
        } else {
            false
        }
    });
    if !froze_direct {
        run_engine_pause_op(&record.engine, "pause", &record.container_name)?;
    }
    let updated = SessionRecord {
        cgroup_freeze_path: freeze_path,
        standby: true,
        ..record.clone()
    };
    save_session_record(paths, &updated)?;
    Ok(updated)
}

/// A freeze request alone is insufficient for copying databases. Require
/// the kernel's completion event, or an engine-confirmed pause.
pub(crate) fn confirmed_standby(record: &SessionRecord) -> bool {
    if !record.standby || fast_proc_alive(record) == Some(false) {
        return false;
    }
    if let Some(path) = record.cgroup_freeze_path.as_deref()
        && is_cgroup_frozen(path) == Some(true)
    {
        return fs::read_to_string(path.with_file_name("cgroup.events"))
            .is_ok_and(|text| text.lines().any(|line| line.trim() == "frozen 1"));
    }
    inspect_container_running_paused(&record.engine, &record.container_name) == Some((true, true))
}

/// Keep thaw and shutdown out of the prewarm copy window. Missing directories
/// are normal during cleanup of a partially prepared or abandoned session.
fn thaw_guard(record: &SessionRecord) -> Result<Option<FileLock>, String> {
    let lock = match File::open(&record.session_dir) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("open session dir: {err}")),
    };
    lock.lock_shared()
        .map_err(|err| format!("lock session: {err}"))?;
    Ok(Some(FileLock::from_locked(lock)))
}

/// Resume a standby simulator via direct cgroup v2 thaw without redundant health polling.
///
/// # Errors
/// Returns an error string when cgroup thaw or `session.json` persistence fails.
pub fn resume_device_fast(
    paths: &XsimPaths,
    record: &SessionRecord,
    freeze_path: &Path,
) -> Result<SessionRecord, String> {
    let _guard = thaw_guard(record)?;
    request_cgroup_freeze(freeze_path, false)?;
    let updated = SessionRecord {
        standby: false,
        ..record.clone()
    };
    save_session_record(paths, &updated)?;
    if let Err(err) = wait_cgroup_frozen(freeze_path, false, Duration::from_millis(100)) {
        drop(save_session_record(paths, record));
        return Err(err);
    }
    Ok(updated)
}

/// Resume a standby simulator container instantaneously via cgroup v2 thaw (or engine `unpause`).
///
/// # Errors
/// Returns an error string if thawing fails, `xsim-serve` health check fails, or persisting state fails.
pub fn resume_device(paths: &XsimPaths, record: &SessionRecord) -> Result<SessionRecord, String> {
    let _guard = thaw_guard(record)?;
    let direct_frozen = record
        .cgroup_freeze_path
        .as_deref()
        .and_then(is_cgroup_frozen)
        == Some(true);
    let mut need_engine_unpause = !direct_frozen;
    if let Some(path) = record
        .cgroup_freeze_path
        .as_deref()
        .filter(|_| direct_frozen)
        && write_cgroup_freeze(path, false).is_err()
    {
        need_engine_unpause = true;
    }
    if need_engine_unpause
        && inspect_container_running_paused(&record.engine, &record.container_name)
            .is_some_and(|(_, paused)| paused)
    {
        run_engine_pause_op(&record.engine, "unpause", &record.container_name)?;
    }
    wait_for_resume_health(
        &record.socket_dir.join("serve.sock"),
        Duration::from_secs(2),
    )?;
    let updated = SessionRecord {
        standby: false,
        ..record.clone()
    };
    save_session_record(paths, &updated)?;
    Ok(updated)
}

fn wait_for_resume_health(serve_sock: &Path, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(health) = probe_serve_health(serve_sock)
            && health.ok
            && health.input_connected
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out after {}ms waiting for resumed simulator health on `{}`",
                timeout.as_millis(),
                serve_sock.display()
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn thaw_before_shutdown(record: &SessionRecord) {
    if let Some(path) = record.cgroup_freeze_path.as_deref()
        && is_cgroup_frozen(path) == Some(true)
    {
        drop(write_cgroup_freeze(path, false));
    }
    if record.standby
        || inspect_container_running_paused(&record.engine, &record.container_name)
            .is_some_and(|(_, paused)| paused)
    {
        run_status_best_effort(
            Command::new(&record.engine).args(["unpause", &record.container_name]),
        );
    }
}

fn read_container_logs_tail(engine: &str, container_name: &str) -> String {
    let Ok(out) = bounded_output(
        Command::new(engine).args(["logs", "--tail", "30", container_name]),
        ENGINE_TIMEOUT,
    ) else {
        return "<unavailable>".to_owned();
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.trim().to_owned()
}

/// Shut down an active simulator session container and host daemons cleanly.
///
/// # Errors
/// Returns an error if the original container is still alive or state cleanup fails.
pub fn shutdown_device(paths: &XsimPaths, record: &SessionRecord) -> Result<(), String> {
    let _guard = thaw_guard(record)?;
    // A dead init leaves only engine metadata. Incomplete identities still
    // need the normal thaw and stop before closing the framebuffer socket.
    if fast_proc_alive(record) != Some(false) {
        thaw_before_shutdown(record);
        run_status_best_effort(Command::new(&record.engine).args([
            "stop",
            "-t",
            GUEST_STOP_SECS,
            &record.container_name,
        ]));
    }
    remove_container_best_effort(&record.engine, &record.container_name);
    // Podman can report Running=false while init is still waiting on writeback.
    // Confirm the engine still associates that PID with this container before
    // retaining the session. A missing container still permits stale cleanup.
    if fast_proc_alive(record) == Some(true)
        && checked_container_init_pid(&record.engine, &record.container_name)?
            == record.container_pid
    {
        return Err(format!(
            "Container {} is still stopping. Retry shutdown after it exits.",
            record.container_name
        ));
    }

    let serve_sock = record.socket_dir.join("serve.sock");
    if serve_sock.exists() {
        shutdown_http_best_effort(&serve_sock);
    }

    let serve_pid = record
        .serve_pid
        .filter(|_| fast_serve_alive(record) != Some(false));
    for pid in [serve_pid, record.gpud_pid, record.power_pid]
        .into_iter()
        .flatten()
    {
        terminate_pid_if_owned(pid);
    }
    release_shared_gpud_for_session(&paths.state_dir, &record.session_dir, &record.udid);
    clean_session_files(&record.socket_dir, &record.session_dir, &record.udid);
    let supervisor = FleetSupervisor::new(&paths.state_dir, HostAdmissionPolicy::default());
    let release = supervisor.release_session_lease(&record.udid, LeaseOwnerKind::Simctl);
    let session_json = device_layout(paths, &record.udid).session_json;
    if session_json.is_file() {
        fs::remove_file(&session_json)
            .map_err(|e| format!("remove `{}` failed: {e}", session_json.display()))?;
    }
    release.map(drop)
}

fn clean_session_files(socket_dir: &Path, session_dir: &Path, udid: &str) {
    for sock_name in SOCK_FILES {
        drop(fs::remove_file(socket_dir.join(sock_name)));
    }
    drop(fs::remove_dir_all(socket_dir.join("etc")));
    drop(fs::remove_dir_all(docker_etc_fallback_dir(udid)));
    drop(fs::remove_dir(socket_dir));
    drop(fs::remove_file(session_dir.join("spawn-env.json")));
}

/// Extract child environment overrides prefixed with `SIMCTL_CHILD_`.
#[must_use]
pub fn extract_simctl_child_env(env_vars: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in env_vars {
        if let Some(child_key) = k.strip_prefix("SIMCTL_CHILD_")
            && !child_key.is_empty()
        {
            out.insert(child_key.to_owned(), v.clone());
        }
    }
    out
}

/// Exit code of `bootstrap-runtime-launch` when its `SIGALRM` watchdog fires.
pub const BOOTSTRAP_LAUNCH_TIMEOUT_EXIT: i32 = 124;

/// Env key read by `bootstrap-runtime-launch` for its watchdog (`10..=900` seconds, `0` for no limit).
pub const BOOTSTRAP_LAUNCH_TIMEOUT_ENV: &str = "XSIM_BOOTSTRAP_LAUNCH_TIMEOUT_SECS";

/// Env key read by `xsim-appctl install` for each `MIInstallerClient` wait (`10..=900` seconds).
pub const APPCTL_INSTALL_TIMEOUT_ENV: &str = "XSIM_APPCTL_INSTALL_TIMEOUT_SECS";

/// Watchdog seconds for `simctl install`: large bundles take minutes in guest `installd`.
pub const INSTALL_LAUNCH_TIMEOUT_SECS: u32 = 600;

/// Per-attempt `MIInstallerClient` wait seconds for `simctl install`.
pub const INSTALL_APPCTL_WAIT_SECS: u32 = 300;

/// Child environment applied to the `install` appctl spawn.
#[must_use]
pub fn install_child_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            BOOTSTRAP_LAUNCH_TIMEOUT_ENV.to_owned(),
            INSTALL_LAUNCH_TIMEOUT_SECS.to_string(),
        ),
        (
            APPCTL_INSTALL_TIMEOUT_ENV.to_owned(),
            INSTALL_APPCTL_WAIT_SECS.to_string(),
        ),
    ])
}

/// Spawn `binary [args...]` inside `launchd_sim` forwarding `child_env` variables.
///
/// # Errors
/// Returns an error string when `spawn-env.json` is missing or OCI `exec` cannot run.
pub fn spawn_in_device_with_env(
    record: &SessionRecord,
    binary: &str,
    args: &[String],
    child_env: &BTreeMap<String, String>,
) -> Result<(i32, String, String), String> {
    let spawn_env_path = record.session_dir.join("spawn-env.json");
    let spawn_text = fs::read_to_string(&spawn_env_path)
        .map_err(|e| format!("read `{}` failed: {e}", spawn_env_path.display()))?;
    let spawn_env: SpawnEnv = serde_json::from_str(&spawn_text)
        .map_err(|e| format!("parse `{}` failed: {e}", spawn_env_path.display()))?;
    let engine = ContainerEngine::parse_name(&record.engine)
        .map_err(|e| format!("invalid engine in session.json: {e}"))?;

    let nonce = format!("{}-{}", process::id(), now_nanos());
    let logs_host = record.session_dir.join("logs");
    let out_name = format!("spawn-{nonce}.stdout.log");
    let err_name = format!("spawn-{nonce}.stderr.log");
    let out_host = logs_host.join(&out_name);
    let err_host = logs_host.join(&err_name);
    let out_darwin = format!("{}/{out_name}", spawn_env.logs_darwin);
    let err_darwin = format!("{}/{err_name}", spawn_env.logs_darwin);

    let (prog, cmd_tokens) = build_exec_spawn_argv_with_env(
        engine,
        &record.container_name,
        &spawn_env,
        &out_darwin,
        &err_darwin,
        binary,
        args,
        child_env,
    );
    let res = bounded_output(Command::new(prog).args(&cmd_tokens), EXEC_TIMEOUT)
        .map_err(|e| format!("`{prog} exec` failed: {e}"));
    let child_stdout = read_lossy(&out_host);
    let child_stderr = read_lossy(&err_host);
    drop(fs::remove_file(&out_host));
    drop(fs::remove_file(&err_host));

    let output = res?;
    let exit_code = output.status.code().unwrap_or(1);
    let diag = String::from_utf8_lossy(&output.stdout).into_owned();
    let exec_stderr = String::from_utf8_lossy(&output.stderr);
    let mut child_stderr = merge_launcher_diag(exit_code, &diag, &child_stderr);
    if let Some(record) = crash_record(&record.session_dir.join("dserver.log"), &diag) {
        if !child_stderr.is_empty() && !child_stderr.ends_with('\n') {
            child_stderr.push('\n');
        }
        child_stderr.push_str(&record);
        child_stderr.push('\n');
    }
    record_spawn_fault_if_any(
        &logs_host,
        binary,
        exit_code,
        &diag,
        &exec_stderr,
        &child_stderr,
    );
    Ok((exit_code, child_stdout, child_stderr))
}

/// Where the program crashed, as Darling's server recorded it, when `diag` says that a signal ended it.
fn crash_record(server_log: &Path, diag: &str) -> Option<String> {
    crate::spawn::ending_signal(diag)?;
    let (_, pid) = diag.rsplit_once(" actual_child_pid=")?;
    let pid: u32 = pid.split_whitespace().next()?.parse().ok()?;
    let mut log = File::open(server_log).ok()?;
    let from = log
        .metadata()
        .ok()?
        .len()
        .saturating_sub(CRASH_RECORD_LOG_TAIL);
    log.seek(SeekFrom::Start(from)).ok()?;
    let mut tail = Vec::new();
    log.take(CRASH_RECORD_LOG_TAIL)
        .read_to_end(&mut tail)
        .ok()?;
    let program = format!("({pid}) tid=");
    String::from_utf8_lossy(&tail)
        .lines()
        .rfind(|line| line.contains("XSIM_FATAL_SIGNAL pid=") && line.contains(&program))
        .map(str::to_owned)
}

/// How much of the end of the server's log is searched for the record of a crash that just happened.
const CRASH_RECORD_LOG_TAIL: u64 = 1024 * 1024;

fn read_lossy(path: &Path) -> String {
    fs::read(path).map_or_else(
        |_| String::new(),
        |bytes| String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn is_signal_fault(exit_code: i32, diag: &str, exec_stderr: &str, child_stderr: &str) -> bool {
    if exit_code >= 128 {
        return true;
    }
    [
        "signal=",
        "SIGABRT",
        "SIGSEGV",
        "SIGBUS",
        "SIGILL",
        "XSIM_SIGEXC_FAULT",
    ]
    .iter()
    .any(|needle| {
        diag.contains(needle) || exec_stderr.contains(needle) || child_stderr.contains(needle)
    })
}

pub(crate) fn record_spawn_fault_if_any(
    logs_host: &Path,
    binary: &str,
    exit_code: i32,
    diag: &str,
    exec_stderr: &str,
    child_stderr: &str,
) {
    if !is_signal_fault(exit_code, diag, exec_stderr, child_stderr) {
        return;
    }
    let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs_host.join("spawn-faults.log"))
    else {
        return;
    };
    let tail_err: String = child_stderr.trim().chars().take(512).collect();
    let tail_diag: String = diag.trim().chars().take(256).collect();
    let tail_exec: String = exec_stderr.trim().chars().take(256).collect();
    drop(writeln!(
        file,
        "binary={binary} exit={exit_code} diag={tail_diag:?} exec_stderr={tail_exec:?} stderr={tail_err:?}"
    ));
}

/// Combine the launcher's own diagnostic with the child's stderr.
///
/// Exit `124` (watchdog) always appends the launcher diagnostic so the timeout cause is never
/// lost behind child output; exit `78` only substitutes it when the child wrote nothing.
#[must_use]
pub fn merge_launcher_diag(exit_code: i32, launcher_stdout: &str, child_stderr: &str) -> String {
    let diag = launcher_stdout.trim();
    if exit_code == BOOTSTRAP_LAUNCH_TIMEOUT_EXIT {
        if child_stderr.is_empty() {
            return format!("{diag}\n");
        }
        let sep = if child_stderr.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        return format!("{child_stderr}{sep}{diag}\n");
    }
    if exit_code == 78 && child_stderr.is_empty() {
        return format!("{diag}\n");
    }
    child_stderr.to_owned()
}

/// Relative path inside device data staging offline `simctl install` bundles for boot registration.
pub const PENDING_OFFLINE_INSTALLS_REL: &str = "Library/Caches/xsim-pending-installs";

/// Install a `.app` bundle directory into `<device_data>/Containers/Bundle/Application/<UUID>/`.
///
/// # Errors
/// Returns an error string when `app_path` is not a valid `.app` bundle or file copy fails.
pub fn install_app(
    device_data_dir: &Path,
    app_path: &Path,
    engine: ContainerEngine,
) -> Result<String, String> {
    install_prepared_app(
        device_data_dir,
        &PreparedInstallApp::borrowed(app_path),
        engine,
    )
}

pub(crate) fn install_prepared_app(
    device_data_dir: &Path,
    prepared: &PreparedInstallApp,
    engine: ContainerEngine,
) -> Result<String, String> {
    let app_path = prepared.app_path();
    if app_path.extension().and_then(|s| s.to_str()) != Some("app") || !app_path.is_dir() {
        return Err(format!(
            "invalid .app bundle path: `{}`",
            app_path.display()
        ));
    }
    let (bundle_id, _exec) = read_bundle_plist(app_path)?;
    let bundle_root = device_data_dir
        .join("Containers")
        .join("Bundle")
        .join("Application");
    crate::safe_path::reject_symlink_ancestors(device_data_dir, &bundle_root)?;
    remove_user_bundle(device_data_dir, &bundle_root, &bundle_id, engine)?;

    let app_name = app_path
        .file_name()
        .ok_or_else(|| "app_path missing directory name".to_owned())?;
    let container_uuid = generate_uuid_v4_upper()?;
    let uuid_dir = bundle_root.join(container_uuid);
    let dest = uuid_dir.join(app_name);
    if let Err(err) = install_bundle_on_host(
        device_data_dir,
        &bundle_root,
        &PreparedInstallApp::borrowed(app_path),
        &dest,
    ) {
        if engine == ContainerEngine::Podman {
            podman_install_bundle(device_data_dir, app_path, &uuid_dir)?;
        } else {
            return Err(err);
        }
    }
    stage_pending_offline_install(device_data_dir, &bundle_id, prepared, app_name, engine)?;
    Ok(bundle_id)
}

fn stage_pending_offline_install(
    device_data_dir: &Path,
    bundle_id: &str,
    prepared: &PreparedInstallApp,
    app_name: &std::ffi::OsStr,
    engine: ContainerEngine,
) -> Result<(), String> {
    let pending_dir = device_data_dir
        .join(PENDING_OFFLINE_INSTALLS_REL)
        .join(bundle_id);
    crate::safe_path::reject_symlink_ancestors(device_data_dir, &pending_dir)?;
    if pending_dir.symlink_metadata().is_ok() {
        remove_dir_tree(&pending_dir, engine)?;
    }
    let pending_dest = pending_dir.join(app_name);
    if let Err(err) = install_bundle_on_host(device_data_dir, &pending_dir, prepared, &pending_dest)
    {
        if engine == ContainerEngine::Podman {
            podman_install_bundle(device_data_dir, prepared.app_path(), &pending_dir)?;
        } else {
            return Err(err);
        }
    }
    Ok(())
}

fn install_bundle_on_host(
    confined_root: &Path,
    bundle_root: &Path,
    prepared: &PreparedInstallApp,
    dest: &Path,
) -> Result<(), String> {
    let app_path = prepared.app_path();
    crate::safe_path::create_dir_all_confined(confined_root, bundle_root)?;
    if let Some(parent) = dest.parent() {
        crate::safe_path::create_dir_all_confined(confined_root, parent)?;
        crate::safe_path::reject_symlink_ancestors(confined_root, dest)?;
        if prepared.try_move_to(dest) || reflink_copy_bundle(app_path, parent) {
            return Ok(());
        }
    }
    // Partial reflink output must not leak into the plain-copy fallback.
    crate::safe_path::reject_symlink_ancestors(confined_root, dest)?;
    drop(fs::remove_dir_all(dest));
    crate::template::copy_dir_recursive(app_path, dest)
}

/// Copy-on-write clone `app_path` into `dest_parent` (`cp --reflink=auto` degrades to a
/// normal copy when the filesystem lacks reflink support; never hardlinks, so the guest
/// installer cannot mutate the user's source bundle).
fn reflink_copy_bundle(app_path: &Path, dest_parent: &Path) -> bool {
    bounded_output(
        Command::new("cp")
            .args(["-R", "--reflink=auto", "--preserve=mode,timestamps"])
            .arg(app_path)
            .arg(dest_parent),
        STAGE_TIMEOUT,
    )
    .is_ok_and(|out| out.status.success())
}

fn podman_install_bundle(
    device_data_dir: &Path,
    app_path: &Path,
    uuid_dir: &Path,
) -> Result<(), String> {
    crate::safe_path::reject_symlink_ancestors(device_data_dir, uuid_dir)?;
    let containers_dir = device_data_dir.join("Containers");
    crate::safe_path::reject_symlink_ancestors(device_data_dir, &containers_dir)?;
    let out = bounded_output(
        Command::new("podman")
            .args([
                "unshare",
                "sh",
                "-c",
                "mkdir -p \"$2\" && cp -a \"$1\" \"$2/\" && chown -Rh 0:0 \"$3\"",
                "_",
            ])
            .arg(app_path)
            .arg(uuid_dir)
            .arg(&containers_dir),
        STAGE_TIMEOUT,
    )
    .map_err(|e| format!("podman unshare install failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "podman unshare install into `{}` failed: {stderr}",
            uuid_dir.display()
        ));
    }
    Ok(())
}

/// Ensure a directory exists inside device data, falling back to `podman unshare` for subuid parents.
///
/// # Errors
/// Returns an error string when directory creation fails on both host and `podman unshare`.
pub fn ensure_device_dir(dir: &Path, engine: ContainerEngine) -> Result<(), String> {
    match fs::create_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(err) if engine == ContainerEngine::Podman => {
            let out = bounded_output(
                Command::new("podman")
                    .args([
                        "unshare",
                        "sh",
                        "-c",
                        "mkdir -p \"$1\" && chown 0:0 \"$1\"",
                        "_",
                    ])
                    .arg(dir),
                STAGE_TIMEOUT,
            )
            .map_err(|e| format!("podman unshare mkdir `{}` failed: {e}", dir.display()))?;
            if out.status.success() {
                Ok(())
            } else {
                Err(format!(
                    "create app data dir `{}` failed: {err} ({})",
                    dir.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        }
        Err(err) => Err(format!(
            "create app data dir `{}` failed: {err}",
            dir.display()
        )),
    }
}

/// Copy `<app_path>` into `<device_data>/tmp/xsim-install-<nonce>/` and return `(host_stage_dir, darwin_app_path)`.
///
/// # Errors
/// Returns an error string when `app_path` is invalid or staging fails on host and `podman unshare`.
pub fn stage_bundle_for_appctl(
    device_data_dir: &Path,
    app_path: &Path,
    engine: ContainerEngine,
) -> Result<(PathBuf, String), String> {
    stage_prepared_bundle_for_appctl(
        device_data_dir,
        &PreparedInstallApp::borrowed(app_path),
        engine,
    )
}

pub(crate) fn stage_prepared_bundle_for_appctl(
    device_data_dir: &Path,
    prepared: &PreparedInstallApp,
    engine: ContainerEngine,
) -> Result<(PathBuf, String), String> {
    let app_path = prepared.app_path();
    if app_path.extension().and_then(|s| s.to_str()) != Some("app") || !app_path.is_dir() {
        return Err(format!(
            "invalid .app bundle path: `{}`",
            app_path.display()
        ));
    }
    let app_name = app_path
        .file_name()
        .ok_or_else(|| "app_path missing directory name".to_owned())?;
    let nonce = format!("xsim-install-{}", now_nanos());
    let stage_dir = device_data_dir.join("tmp").join(&nonce);
    crate::safe_path::reject_symlink_ancestors(device_data_dir, &stage_dir)?;
    let staged_host = stage_dir.join(app_name);
    if let Err(err) = install_bundle_on_host(device_data_dir, &stage_dir, prepared, &staged_host) {
        if engine == ContainerEngine::Podman {
            crate::safe_path::reject_symlink_ancestors(device_data_dir, &stage_dir)?;
            podman_stage_tmp_bundle(app_path, &stage_dir)?;
        } else {
            return Err(err);
        }
    } else {
        normalize_stage_permissions(&stage_dir);
    }
    let darwin_path = format!(
        "/Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp/{nonce}/{}",
        app_name.to_string_lossy()
    );
    Ok((stage_dir, darwin_path))
}

fn normalize_stage_permissions(stage_dir: &Path) {
    drop(fs::set_permissions(
        stage_dir,
        fs::Permissions::from_mode(0o777),
    ));
    let mut stack = vec![stage_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                drop(fs::set_permissions(
                    &path,
                    fs::Permissions::from_mode(0o777),
                ));
                stack.push(path);
            } else {
                let mode = if meta.permissions().mode() & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                };
                drop(fs::set_permissions(&path, fs::Permissions::from_mode(mode)));
            }
        }
    }
}

fn podman_stage_tmp_bundle(app_path: &Path, stage_dir: &Path) -> Result<(), String> {
    let out = bounded_output(Command::new("podman")
        .args([
            "unshare",
            "sh",
            "-c",
            "mkdir -p \"$2\" && cp -a --reflink=auto \"$1\" \"$2/\" && chmod -R a+rX \"$2\" && chown -Rh 0:0 \"$2\"",
            "_",
        ])
        .arg(app_path)
        .arg(stage_dir), STAGE_TIMEOUT)
        .map_err(|e| format!("podman unshare stage `{}` failed: {e}", app_path.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "podman unshare stage into `{}` failed: {stderr}",
            stage_dir.display()
        ));
    }
    Ok(())
}

/// Remove a user-installed application bundle by `CFBundleIdentifier`.
///
/// # Errors
/// Returns an error string when the app is a system app, absent, or removal fails.
pub fn uninstall_app(
    runtime: Option<&DiscoveredRuntime>,
    device_data_dir: &Path,
    bundle_id: &str,
    engine: ContainerEngine,
) -> Result<(), String> {
    let bundle_root = device_data_dir
        .join("Containers")
        .join("Bundle")
        .join("Application");
    if remove_user_bundle(device_data_dir, &bundle_root, bundle_id, engine)? {
        let app_data = device_data_dir
            .join("Containers")
            .join("Data")
            .join("Application")
            .join(bundle_id);
        if crate::safe_path::ensure_confined_dir_exists(device_data_dir, &app_data)? {
            drop(remove_dir_tree(&app_data, engine));
        }
        let pending_dir = device_data_dir
            .join(PENDING_OFFLINE_INSTALLS_REL)
            .join(bundle_id);
        if crate::safe_path::ensure_confined_dir_exists(device_data_dir, &pending_dir)? {
            drop(remove_dir_tree(&pending_dir, engine));
        }
        return Ok(());
    }
    if let Some(rt) = runtime {
        let sys_apps = rt.manifest.runtime_root.join("Applications");
        if crate::store::find_app_bundle(Some(rt), device_data_dir, bundle_id).is_ok()
            && sys_apps.is_dir()
        {
            return Err(format!("cannot uninstall system application `{bundle_id}`"));
        }
    }
    Err(format!(
        "application `{bundle_id}` is not installed on simulator"
    ))
}

fn remove_user_bundle(
    device_data_dir: &Path,
    bundle_root: &Path,
    target_bundle_id: &str,
    engine: ContainerEngine,
) -> Result<bool, String> {
    if !crate::safe_path::ensure_confined_dir_exists(device_data_dir, bundle_root)? {
        return Ok(false);
    }
    let mut removed = false;
    let entries = fs::read_dir(bundle_root)
        .map_err(|e| format!("read_dir `{}` failed: {e}", bundle_root.display()))?;
    for entry in entries.flatten() {
        let uuid_dir = entry.path();
        if !uuid_dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        if dir_contains_bundle(&uuid_dir, target_bundle_id) {
            remove_dir_tree(&uuid_dir, engine)?;
            removed = true;
        }
    }
    Ok(removed)
}

fn dir_contains_bundle(uuid_dir: &Path, target_bundle_id: &str) -> bool {
    let Ok(items) = fs::read_dir(uuid_dir) else {
        return false;
    };
    for item in items.flatten() {
        let path = item.path();
        if path.extension().and_then(|s| s.to_str()) == Some("app")
            && path.is_dir()
            && let Ok((bid, _)) = read_bundle_plist(&path)
            && bid == target_bundle_id
        {
            return true;
        }
    }
    false
}

fn wait_for_daemon_file(
    child: &mut Child,
    path: &Path,
    timeout: Duration,
    label: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("`{label}` daemon exited early ({status})"));
        }
        if path.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err(format!(
        "timed out waiting for `{label}` at `{}`",
        path.display()
    ))
}

fn wait_for_gpud_ready(
    child: &mut Child,
    sock_path: &Path,
    log_path: &Path,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            let tail = read_log_tail(log_path, 1000);
            return Err(format!("`xsim-gpud` exited early ({status}): {tail}"));
        }
        if sock_path.exists()
            && fs::read_to_string(log_path).is_ok_and(|text| text.contains("xsim-gpud ready "))
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(5));
    }
    let tail = read_log_tail(log_path, 1000);
    Err(format!(
        "timed out waiting for `xsim-gpud` ready on `{}`: {tail}",
        sock_path.display()
    ))
}

fn wait_for_serve_ready(
    child: &mut Child,
    sock_path: &Path,
    log_path: &Path,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            let tail = read_log_tail(log_path, 1000);
            return Err(format!("`xsim-serve` exited early ({status}): {tail}"));
        }
        if sock_path.exists()
            && let Ok(body) = timed_get(
                sock_path,
                "/health",
                HTTP_TIMEOUT.min(deadline.saturating_duration_since(Instant::now())),
            )
            && serde_json::from_slice::<ServeHealth>(&body).is_ok_and(|health| health.ok)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(5));
    }
    let tail = read_log_tail(log_path, 1000);
    Err(format!(
        "timed out waiting for `xsim-serve` /health on `{}`: {tail}",
        sock_path.display()
    ))
}

fn read_log_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let start = text.len().saturating_sub(max_bytes);
    let safe_start = (start..=text.len())
        .find(|&idx| text.is_char_boundary(idx))
        .unwrap_or(text.len());
    text.get(safe_start..).unwrap_or("").trim().to_owned()
}

fn terminate_pid_if_owned(pid: u32) {
    if pid == process::id() {
        return;
    }
    let Some(start) = read_proc_starttime(pid) else {
        return;
    };
    let proc_cmd = PathBuf::from(format!("/proc/{pid}/cmdline"));
    let Ok(raw) = fs::read(&proc_cmd) else {
        return;
    };
    let argv0 = raw.split(|&b| b == 0).next().unwrap_or(&[]);
    let exe_str = String::from_utf8_lossy(argv0);
    let exe_name = Path::new(exe_str.as_ref())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if !(exe_name.starts_with("xsim-") || exe_name == "iokit-power-bridge") {
        return;
    }
    run_status_best_effort(Command::new("kill").args(["-TERM", &pid.to_string()]));
    // Let gpud quiesce Vulkan for up to five seconds and flush pipeline caches.
    let grace = if exe_name.starts_with("xsim-gpud") {
        GPUD_SHUTDOWN_GRACE
    } else {
        Duration::from_secs(1)
    };
    if !wait_for_pid_exit(pid, start, grace) {
        run_status_best_effort(Command::new("kill").args(["-KILL", &pid.to_string()]));
    }
}

fn wait_for_pid_exit(pid: u32, start: u64, grace: Duration) -> bool {
    const POLL: Duration = Duration::from_millis(20);
    let started = Instant::now();
    while started.elapsed() < grace {
        if read_proc_starttime(pid) != Some(start) {
            return true;
        }
        thread::sleep(POLL);
    }
    read_proc_starttime(pid) != Some(start)
}

fn shutdown_http_best_effort(serve_sock: &Path) {
    let socket = serve_sock.to_owned();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    thread::spawn(move || {
        drop(tx.send(unix_http_post(&socket, "/shutdown", &[])));
    });
    drop(rx.recv_timeout(Duration::from_secs(1)));
}

pub(crate) fn bounded_output(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<process::Output, String> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    xsim_runtime::supervisor::monitored_output(cmd, timeout, || {
        Err(format!("{program} timed out after {timeout:?}"))
    })
}

fn daemon_failure_grace(session_dir: &Path) -> &'static str {
    // prepare_boot_script clears this marker. The guest publishes it before
    // installing its stop handlers. On a lookup error, err on the side of grace.
    match session_dir.join("boot-phases.json").try_exists() {
        Ok(false) => "0",
        _ => GUEST_STOP_SECS,
    }
}

fn rollback_container_best_effort(engine: &str, name: &str, grace: &str) {
    // Older Podman versions accept -t only on stop. Keep Docker's immediate
    // removal and always attempt rm even if stop fails or times out.
    if engine == "podman" {
        run_status_best_effort(Command::new(engine).args(["stop", "-t", grace, name]));
    }
    remove_container_best_effort(engine, name);
}

fn remove_container_best_effort(engine: &str, name: &str) {
    drop(bounded_output(
        Command::new(engine).args(["rm", "-f", name]),
        ENGINE_RM_TIMEOUT,
    ));
}

fn run_status_best_effort(cmd: &mut Command) {
    drop(bounded_output(cmd, ENGINE_TIMEOUT));
}

pub(crate) fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::make_executable;

    #[test]
    fn snapshot_clients_outwait_the_server_accessibility_start() {
        assert!(A11Y_SNAPSHOT_TIMEOUT >= xsim_serve::a11y::SNAPSHOT_TIMEOUT);
        assert!(A11Y_SNAPSHOT_TIMEOUT > HTTP_TIMEOUT);
    }

    #[test]
    fn only_tree_removal_prunes_empty_inaccessible_directories() -> std::io::Result<()> {
        let root = PathBuf::from(format!("/tmp/xsim-cleanup-{}", now_nanos()));
        let work = root.join("session/prefix.workdir/work");
        let keep = root.join("data");
        let link = root.join("link");
        fs::create_dir_all(&work)?;
        fs::create_dir(&keep)?;
        fs::write(keep.join("file"), "preserve")?;
        std::os::unix::fs::symlink(&keep, &link)?;
        fs::set_permissions(&work, fs::Permissions::from_mode(0o000))?;
        make_dirs_writable_recursive(&root);
        assert!(work.is_dir());
        fs::set_permissions(&work, fs::Permissions::from_mode(0o000))?;
        fs::set_permissions(&keep, fs::Permissions::from_mode(0o000))?;
        prepare_cleanup_dirs(&root, true);
        let pruned = !work.exists();
        assert!(link.is_symlink());
        assert_eq!(fs::read_to_string(keep.join("file"))?, "preserve");
        fs::remove_dir_all(&root)?;
        assert!(pruned);
        Ok(())
    }

    #[test]
    fn timed_get_rejects_a_trickling_reply_beyond_the_deadline() -> std::io::Result<()> {
        use std::os::unix::net::UnixListener;
        let socket = PathBuf::from(format!("/tmp/xsim-slow-{}", now_nanos()));
        let listener = UnixListener::bind(&socket)?;
        let trickle = || -> std::io::Result<()> {
            let (mut peer, _) = listener.accept()?;
            let mut request = [0; 1024];
            if peer.read(&mut request)? > 0 {
                for byte in b"HTTP/1.1 200 OK\r\n\r\nhello" {
                    peer.write_all(&[*byte])?;
                    thread::sleep(Duration::from_millis(10));
                }
            }
            Ok(())
        };
        let response = thread::scope(|scope| {
            scope.spawn(trickle);
            timed_get(&socket, "/health", Duration::from_millis(60))
        });
        assert!(response.is_err());
        fs::remove_file(socket)
    }

    #[test]
    fn shared_idle_policy_respects_test_isolation_and_explicit_zero() {
        let mut env = BTreeMap::new();
        assert_eq!(gpud_idle_secs(&env), 300);
        for (value, expected) in [("0", 0), (" 11 ", 11), ("bad", 300)] {
            env.insert("XSIM_GPUD_IDLE_SECS".into(), value.into());
            assert_eq!(gpud_idle_secs(&env), expected);
        }
        env.insert("XSIM_TEST_ISOLATION".into(), "1".into());
        assert_eq!(gpud_idle_secs(&env), 0);
    }

    #[test]
    fn systemd_failure_falls_back_once_without_probing() -> std::io::Result<()> {
        let root = PathBuf::from(format!("/tmp/xsim-no-bus-{}", now_nanos()));
        fs::create_dir(&root)?;
        let script = root.join("systemd-run");
        fs::write(&script, "#!/bin/sh\necho \"$@\" >> log\nexit 1\n")?;
        make_executable(&script)?;
        let mut cmd = Command::new("/bin/sh");
        cmd.env("PATH", &root)
            .current_dir(&root)
            .args(["-c", "echo ran >> log"]);
        assert!(
            spawn_isolated_daemon("test", &mut cmd, None)?
                .wait()?
                .success()
        );
        let log = fs::read_to_string(root.join("log"))?;
        assert_eq!(log.lines().count(), 2);
        assert!(log.contains("--scope") && !log.contains("probe") && log.ends_with("ran\n"));
        fs::remove_dir_all(root)
    }

    #[test]
    fn cold_start_budgets_respect_boot_precedence_and_bounds() {
        for (boot, status, podman, gpud) in [
            (None, None, 180, 45),
            (None, Some("240"), 240, 240),
            (Some(" 600 "), Some("240"), 600, 300),
            (Some("90"), Some("240"), 180, 90),
            (Some("0"), Some("240"), 180, 45),
            (Some("bad"), Some("240"), 180, 45),
            (None, Some("0"), 180, 45),
            (None, Some("bad"), 180, 45),
            (Some("1"), None, 180, 45),
        ] {
            let mut env = BTreeMap::new();
            if let Some(value) = boot {
                env.insert("XSIM_BOOT_TIMEOUT_SECS".into(), value.into());
            }
            if let Some(value) = status {
                env.insert("XSIM_BOOTSTATUS_TIMEOUT_SECS".into(), value.into());
            }
            assert_eq!(
                container_run_timeout("podman", &env),
                Duration::from_secs(podman)
            );
            assert_eq!(
                container_run_timeout("docker", &env),
                Duration::from_secs(60)
            );
            assert_eq!(gpud_start_timeout(&env), Duration::from_secs(gpud));
        }
    }

    #[test]
    fn launch_checks_image_only_after_failure_and_retries_only_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from(format!("/tmp/xsim-run-{}", now_nanos()));
        let (paths, _, _) = make_synthetic_boot_inputs(&root, "DEV");
        let layout = device_layout(&paths, "DEV");
        fs::create_dir_all(&layout.host_logs_dir)?;
        let env = BTreeMap::from([("PATH".into(), root.display().to_string())]);
        for engine in [ContainerEngine::Podman, ContainerEngine::Docker] {
            let prog = root.join(engine.as_str());
            let log = root.join("ops");
            let cached = root.join("cached");
            fs::write(
                &prog,
                format!(
                    r#"#!/bin/sh
echo "$1" >> '{log}'
case "$1" in
run) [ "$2" = --pull=never ] && [ -e '{cached}' ] && [ "$6" != fail ];;
image) [ -e '{cached}' ];;
pull) echo layer >&2; : > '{cached}';;
esac
"#,
                    log = log.display(),
                    cached = cached.display()
                ),
            )?;
            make_executable(&prog)?;
            for (image, success, calls) in [
                ("missing", true, "run\nimage\npull\nrun\n"),
                ("cached", true, "run\n"),
                ("fail", false, "run\nimage\n"),
                ("fail", false, "run\nimage\npull\nrun\n"),
            ] {
                if calls.contains("pull") && cached.exists() {
                    fs::remove_file(&cached)?;
                }
                fs::write(&log, "")?;
                let argv = ["run", "-d", image].map(String::from);
                let mut progress = Vec::new();
                let output = run_with_image_retry(
                    engine,
                    image,
                    &env,
                    &mut |s| progress.push(s.to_owned()),
                    || launch_detached_container(&prog.to_string_lossy(), &argv, &layout, &env),
                )?;
                assert_eq!(output.status.success(), success);
                assert_eq!(fs::read_to_string(&log)?, calls);
                if calls.contains("pull") {
                    assert_eq!(
                        progress,
                        [
                            format!(
                                "Pulling xsim runtime image {image} via {}...",
                                engine.as_str()
                            ),
                            "layer".into()
                        ]
                    );
                } else {
                    assert_eq!(progress, Vec::<String>::new());
                }
            }
            fs::remove_file(cached)?;
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn starts_with_another_network_when_the_computer_has_none()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from(format!("/tmp/xsim-offline-{}", now_nanos()));
        let (paths, _, _) = make_synthetic_boot_inputs(&root, "DEV");
        let layout = device_layout(&paths, "DEV");
        fs::create_dir_all(&layout.host_logs_dir)?;
        let env = BTreeMap::new();
        let (prog, log) = (root.join("podman"), root.join("networks"));
        fs::write(
            &prog,
            format!(
                r#"#!/bin/sh
for a; do case "$a" in --network=*) echo "$a" >> '{log}';; esac; done
case "$*" in
*pasta*broken*) echo 'Error: pasta failed with exit code 1: Invalid port' >&2; exit 125;;
*pasta*) printf 'Error: pasta failed with exit code 1:\nExternal interface not usable\n' >&2; exit 125;;
esac
"#,
                log = log.display()
            ),
        )?;
        make_executable(&prog)?;
        let prog = prog.to_string_lossy();
        let start = |network: &str, image: &str| -> Result<_, Box<dyn std::error::Error>> {
            fs::write(&log, "")?;
            let argv = ["run", network, image].map(String::from);
            let first = launch_detached_container(&prog, &argv, &layout, &env)?;
            let mut progress = Vec::new();
            let mut on_progress = |text: &str| progress.push(text.to_owned());
            let out = retry_offline(first, &prog, &argv, &layout, &env, &mut on_progress)?;
            let networks = fs::read_to_string(&log)?.lines().count();
            Ok((out.status.success(), networks, progress.len()))
        };
        assert_eq!(start("--network=pasta:-T,none", "image")?, (true, 2, 1));
        assert_eq!(start("--network=pasta:-T,none", "broken")?, (false, 1, 0));
        assert_eq!(start("--network=host", "image")?, (true, 1, 0));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn ipv6_is_left_out_without_a_route_and_an_address() {
        let line = |to: &str, length: &str, interface: &str| {
            let none = "0".repeat(32);
            format!("{to:0<32} {length} {none} 00 {none} 00000400 1 0 00000003 {interface}\n")
        };
        let local = [
            line("fe80", "40", "wlo1"),
            line("ff", "08", "wlo1"),
            line("", "00", "lo"),
            line("20010db8", "80", "lo"),
        ]
        .concat();
        let address = |start: &str, scope: &str, interface: &str| {
            format!("{start:0<32} 03 40 {scope} 80 {interface:>8}\n")
        };
        let link_local = address("fe80", "20", "wlo1") + &address("", "10", "lo");
        let global = link_local.clone() + &address("20010db8", "00", "wlo1");
        for routes in ["", "damaged\n\n00", &local] {
            assert!(!uses_ipv6(routes, &global));
        }
        for (to, length) in [("", "00"), ("2", "03"), ("20010db8", "40")] {
            let routes = local.clone() + &line(to, length, "wlo1");
            assert!(uses_ipv6(&routes, &global));
            // The router announced a route but gave out no address, or another interface has one.
            for addresses in ["", "damaged\n\n00", &link_local] {
                assert!(!uses_ipv6(&routes, addresses));
            }
            let bridge = link_local.clone() + &address("fd00", "00", "docker0");
            assert!(!uses_ipv6(&routes, &bridge));
        }

        let mut argv = ["run", "--network=pasta:-T,none", "image"].map(String::from);
        leave_out_ipv6(&mut argv);
        assert_eq!(argv, ["run", "--network=pasta:-T,none,-4", "image"]);
        let mut other = ["run", "--network=slirp4netns", "image"].map(String::from);
        leave_out_ipv6(&mut other);
        assert_eq!(other, ["run", "--network=slirp4netns", "image"]);
    }

    #[test]
    fn offline_network_depends_on_the_helper_and_the_forwarded_ports()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::process::ExitStatusExt as _;
        let failed = |stderr: &str| process::Output {
            status: process::ExitStatus::from_raw(0x7d00),
            stdout: Vec::new(),
            stderr: stderr.into(),
        };
        let argv = |ports: &str| ["run", ports, "--user", "image"].map(String::from).to_vec();
        let isolated = argv("--network=pasta:-T,none,-U,none");
        let forwarded = argv("--network=pasta:-T,auto,-t,none");
        let offline = failed("External interface not usable");
        for (argv, helper, option, hint) in [
            (&isolated, true, "--network=slirp4netns", false),
            (&forwarded, true, "--network=slirp4netns", true),
            (&isolated, false, "--network=none", false),
        ] {
            let network = offline_network(argv, &offline, helper).ok_or("no other network")?;
            assert_eq!(network.replace(argv), ["run", option, "--user", "image"]);
            assert_eq!(network.message.contains("XSIM_ALLOW_HOST_PORTS"), hint);
        }
        assert!(offline_network(&isolated, &failed("name in use"), true).is_none());
        let mut started = failed("External interface not usable");
        started.status = process::ExitStatus::from_raw(0);
        assert!(offline_network(&isolated, &started, true).is_none());
        Ok(())
    }

    #[test]
    fn serve_options_forward_only_nonempty_codec_overrides() {
        for raw in [None, Some("  "), Some(" openh264 ")] {
            let mut env = BTreeMap::new();
            if let Some(value) = raw {
                env.insert("XSIM_H264_CODEC".into(), value.to_owned());
            }
            let mut args = Vec::new();
            append_serve_options(&mut args, None, &env);
            if raw == Some(" openh264 ") {
                assert!(args.windows(2).any(|w| w == ["--codec", "openh264"]));
            } else {
                assert!(!args.iter().any(|arg| arg == "--codec"));
            }
        }
    }

    #[test]
    fn run_env_follows_the_verb_and_rejects_missing_run() {
        let key = "XSIM_DEFERRED_TIMEOUT_SECS";
        let mut argv = ["--debug", "run", "--detach", "image"]
            .map(String::from)
            .to_vec();
        insert_run_env_arg(&mut argv, key, "  ").unwrap();
        assert_eq!(argv, ["--debug", "run", "--detach", "image"]);
        insert_run_env_arg(&mut argv, key, " 45.5 ").unwrap();
        assert_eq!(
            argv,
            [
                "--debug",
                "run",
                "-e",
                "XSIM_DEFERRED_TIMEOUT_SECS=45.5",
                "--detach",
                "image"
            ]
        );
        let mut invalid = vec!["--debug".to_owned(), "inspect".to_owned()];
        assert_eq!(
            insert_run_env_arg(&mut invalid, key, "3").unwrap_err(),
            "container launch argv missing `run` verb"
        );
        assert_eq!(invalid, ["--debug", "inspect"]);
    }

    #[test]
    fn serve_options_forward_dyld_cache_unless_disabled() {
        let dir = Path::new("/runtime/dyld cache");
        let mut env = BTreeMap::new();
        let mut args = Vec::new();
        append_serve_options(&mut args, Some(dir), &env);
        assert!(args.ends_with(&["--prefetch-dyld-dir".to_owned(), dir.display().to_string()]));

        args.clear();
        append_serve_options(&mut args, None, &env);
        assert!(!args.iter().any(|arg| arg == "--prefetch-dyld-dir"));
        let without_cache = args;
        for raw in ["0", "false", "OFF", " no "] {
            env.insert("XSIM_DYLD_PREFETCH".to_owned(), raw.to_owned());
            let mut disabled = Vec::new();
            append_serve_options(&mut disabled, Some(dir), &env);
            assert_eq!(disabled, without_cache);
        }
    }

    #[test]
    fn merge_launcher_diag_cases() {
        assert_eq!(merge_launcher_diag(124, "timed out", ""), "timed out\n");
        assert_eq!(
            merge_launcher_diag(124, "timed out", "try=1 err\n"),
            "try=1 err\ntimed out\n"
        );
        assert_eq!(merge_launcher_diag(124, "timed out", "x"), "x\ntimed out\n");
        assert_eq!(merge_launcher_diag(78, "diag", ""), "diag\n");
        assert_eq!(merge_launcher_diag(78, "diag", "child"), "child");
        assert_eq!(merge_launcher_diag(0, "diag", "child"), "child");
    }

    #[test]
    fn install_child_env_timeouts_are_in_range_and_ordered() {
        let env = install_child_env();
        let watchdog: u32 = env[BOOTSTRAP_LAUNCH_TIMEOUT_ENV].parse().unwrap_or(0);
        let wait: u32 = env[APPCTL_INSTALL_TIMEOUT_ENV].parse().unwrap_or(0);
        assert!((10..=900).contains(&watchdog));
        assert!((10..=900).contains(&wait));
        assert!(
            watchdog > 120,
            "install watchdog must exceed the old 120s alarm"
        );
        assert!(wait <= watchdog);
        assert_eq!(BOOTSTRAP_LAUNCH_TIMEOUT_EXIT, 124);
    }

    #[test]
    fn stage_bundle_copies_contents_and_leaves_source_intact() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-stage-{}", now_nanos()));
        let app = root.join("src/My.app");
        assert!(fs::create_dir_all(app.join("Frameworks")).is_ok());
        assert!(fs::write(app.join("Info.plist"), b"plist").is_ok());
        assert!(fs::write(app.join("Frameworks/lib.bin"), b"binary").is_ok());
        let data = root.join("data");
        let staged = stage_bundle_for_appctl(&data, &app, ContainerEngine::Docker);
        let (stage_dir, darwin) = staged.unwrap_or_default();
        assert!(darwin.ends_with("/My.app"));
        assert_eq!(
            fs::read(stage_dir.join("My.app/Frameworks/lib.bin")).unwrap_or_default(),
            b"binary"
        );
        assert_eq!(
            fs::read(app.join("Info.plist")).unwrap_or_default(),
            b"plist"
        );
        drop(fs::remove_dir_all(&root));
    }

    #[test]
    fn stage_bundle_rejects_non_app_paths() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-stage-bad-{}", now_nanos()));
        assert!(fs::create_dir_all(root.join("NotAnApp")).is_ok());
        let res = stage_bundle_for_appctl(&root, &root.join("NotAnApp"), ContainerEngine::Docker);
        assert!(res.is_err());
        drop(fs::remove_dir_all(&root));
    }

    #[test]
    fn serve_allocator_defaults_preserve_individual_overrides() {
        let mut env = BTreeMap::new();
        let arenas = "MALLOC_ARENA_MAX";
        let threshold = "MALLOC_MMAP_THRESHOLD_";
        assert_eq!(
            serve_allocator_env(&env),
            [(arenas, "2"), (threshold, "131072")]
        );
        env.insert(arenas.to_owned(), "4".to_owned());
        assert_eq!(
            serve_allocator_env(&env),
            [(arenas, "4"), (threshold, "131072")]
        );
        env.insert(threshold.to_owned(), "65536".to_owned());
        assert_eq!(
            serve_allocator_env(&env),
            [(arenas, "4"), (threshold, "65536")]
        );
    }

    #[test]
    fn container_removal_has_more_time_than_inspection_and_less_than_staging() {
        assert!(ENGINE_TIMEOUT < ENGINE_RM_TIMEOUT);
        assert!(ENGINE_RM_TIMEOUT < STAGE_TIMEOUT);
    }

    #[test]
    fn reaper_attempts_all_claimed_directories_after_removal_errors() -> std::io::Result<()> {
        let root = PathBuf::from(format!("/tmp/xsim-reap-{}", now_nanos()));
        fs::create_dir_all(root.join(".deleted-one"))?;
        fs::create_dir(root.join(".deleted-two"))?;
        let registry = File::open(&root)?;
        registry.lock()?;
        let registry = FileLock::from_locked(registry);
        let warnings = reap_abandoned_dirs(&root, ".deleted-", registry, |_| Err("blocked".into()));
        assert_eq!(warnings.matches("warning:").count(), 2);
        assert!(warnings.contains(".deleted-one failed: blocked"));
        assert!(warnings.contains(".deleted-two failed: blocked"));
        fs::remove_dir_all(root)
    }

    #[test]
    fn remove_dir_tree_removes_nested_dirs_and_allows_missing_paths() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-rmtree-{}", now_nanos()));
        let nested = root.join("a/b/c");
        assert!(fs::create_dir_all(&nested).is_ok());
        assert!(fs::write(nested.join("log.txt"), b"hello world").is_ok());

        assert_eq!(remove_dir_tree(&root, ContainerEngine::Podman), Ok(()));
        assert!(!root.exists());
        assert_eq!(remove_dir_tree(&root, ContainerEngine::Podman), Ok(()));
    }

    #[test]
    fn extracts_simctl_child_env_prefix() {
        let vars = BTreeMap::from([
            ("HOME".to_owned(), "/home/dev".to_owned()),
            ("SIMCTL_CHILD_".to_owned(), "ignored".to_owned()),
            (
                "SIMCTL_CHILD_DYLD_FRAMEWORK_PATH".to_owned(),
                "/tmp/fw".to_owned(),
            ),
            ("SIMCTL_CHILD_FOO".to_owned(), "bar".to_owned()),
        ]);
        let child = extract_simctl_child_env(&vars);
        assert_eq!(child.len(), 2);
        assert_eq!(
            child.get("DYLD_FRAMEWORK_PATH").map(String::as_str),
            Some("/tmp/fw")
        );
        assert_eq!(child.get("FOO").map(String::as_str), Some("bar"));
    }

    #[test]
    fn parses_proc_stat_starttime_and_cgroup_v2_rel_path() {
        let stat = "4210 (my (proc) 1) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654321 0";
        assert_eq!(parse_proc_stat_starttime(stat), Some(987_654_321));
        let zombie = "4210 (dead) Z 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 987654321 0";
        assert_eq!(parse_proc_stat_starttime(zombie), None);
        assert!(read_proc_starttime(process::id()).is_some());

        let cgroup_ok = "1:name=systemd:/user.slice\n0::/user.slice/user-1000.slice/libpod-123.scope/container\n";
        assert_eq!(
            parse_cgroup_v2_rel_path(cgroup_ok),
            Some("user.slice/user-1000.slice/libpod-123.scope/container")
        );
        assert_eq!(parse_cgroup_v2_rel_path("0::/\n"), None);
    }

    #[test]
    fn detects_stale_container_name_conflict_truthfully() {
        assert!(is_container_name_conflict_stderr(
            "Error: creating container storage: the container name \"xsim-simctl-1\" is already in use by abc"
        ));
        assert!(is_container_name_conflict_stderr(
            "Error response from daemon: Conflict. The container name already exists."
        ));
        assert!(!is_container_name_conflict_stderr(""));
        assert!(!is_container_name_conflict_stderr(
            "Error: image localhost/xsim-runtime:missing not known"
        ));
    }

    #[test]
    fn a_phone_without_promotion_refreshes_at_60_hz() {
        let mut env = BTreeMap::new();
        for (name, expected) in [
            ("iPhone 17e", 6000),
            ("iPhone 16", 6000),
            ("iPhone SE (3rd generation)", 6000),
            ("iPhone 17", 12000),
            ("iPhone 16 Pro Max", 12000),
            ("iPad Pro 13-inch", 12000),
        ] {
            assert_eq!(refresh_centihz(&env, name), expected, "{name}");
        }
        env.insert("XSIM_REFRESH_CENTIHZ".to_owned(), "12000".to_owned());
        assert_eq!(refresh_centihz(&env, "iPhone 17e"), 12000);
    }

    #[test]
    fn resolves_refresh_centihz_with_bounds_and_fallback() {
        let mut env = BTreeMap::new();
        assert_eq!(refresh_centihz(&env, "iPhone 17 Pro"), 12000);
        env.insert("XSIM_REFRESH_CENTIHZ".to_owned(), "6000".to_owned());
        assert_eq!(refresh_centihz(&env, "iPhone 17 Pro"), 6000);
        env.insert("XSIM_REFRESH_CENTIHZ".to_owned(), "900".to_owned());
        assert_eq!(refresh_centihz(&env, "iPhone 17 Pro"), 12000);
        env.insert("XSIM_REFRESH_CENTIHZ".to_owned(), "12001".to_owned());
        assert_eq!(refresh_centihz(&env, "iPhone 17 Pro"), 12000);
        env.insert("XSIM_REFRESH_CENTIHZ".to_owned(), "invalid".to_owned());
        assert_eq!(refresh_centihz(&env, "iPhone 17 Pro"), 12000);
    }

    fn proc_pgrp(pid: u32) -> u32 {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let rest = stat.rsplit_once(')').unwrap().1;
        rest.split_whitespace().nth(2).unwrap().parse().unwrap()
    }

    #[test]
    fn supervisor_group_kill_spares_isolated_daemon() {
        let mut leader = Command::new("sh")
            .args(["-c", "sleep 30"])
            .process_group(0)
            .spawn()
            .unwrap();
        let group = leader.id();
        let mut daemon =
            spawn_isolated_daemon("test", Command::new("sleep").arg("30"), None).unwrap();
        let daemon_pid = daemon.id();
        assert_eq!(proc_pgrp(daemon_pid), daemon_pid);
        assert_ne!(proc_pgrp(daemon_pid), proc_pgrp(process::id()));
        let status = Command::new("kill")
            .args(["-TERM", "--", &format!("-{group}")])
            .status()
            .unwrap();
        assert!(status.success());
        let leader_status = leader.wait().unwrap();
        assert!(!leader_status.success());
        assert!(daemon.try_wait().unwrap().is_none());
        let stat = fs::read_to_string(format!("/proc/{daemon_pid}/stat")).unwrap();
        assert!(
            !stat
                .rsplit_once(')')
                .unwrap()
                .1
                .trim_start()
                .starts_with('Z')
        );
        drop(daemon.kill());
        drop(daemon.wait());
    }

    #[test]
    fn spawn_isolated_daemon_wraps_systemd_run_and_falls_back_when_bus_absent() {
        let root = PathBuf::from(format!("/tmp/xsim-sd-{}", now_nanos()));
        let bin = root.join("bin");
        let log_file = root.join("systemd-run.args");
        fs::create_dir_all(&bin).unwrap();
        let script = format!(
            "#!/bin/sh\necho \"$@\" >> \"{}\"\nwhile [ \"$#\" -gt 0 ]; do\n  if [ \"$1\" = \"--\" ]; then shift; break; fi\n  shift\ndone\nexec \"$@\"\n",
            log_file.display()
        );
        let sd_bin = bin.join("systemd-run");
        fs::write(&sd_bin, script).unwrap();
        make_executable(&sd_bin).unwrap();
        let true_bin = bin.join("true");
        fs::write(&true_bin, "#!/bin/sh\nexit 0\n").unwrap();
        make_executable(&true_bin).unwrap();

        let mut ok_cmd = Command::new("/bin/sh");
        ok_cmd.args(["-c", "echo wrapped-ok"]).env("PATH", &bin);
        let child = spawn_isolated_daemon("daemon", &mut ok_cmd, None).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let logged = fs::read_to_string(&log_file).unwrap();
        assert!(
            logged.contains("--user --scope --quiet --unit=xsim-simctl-daemon-"),
            "{logged}"
        );

        // Without systemd-run on PATH (or healthy user bus), falls back cleanly to process_group(0).
        let mut fallback_cmd = Command::new("/bin/sh");
        fallback_cmd.args(["-c", "exit 0"]).env("PATH", "");
        let mut fallback = spawn_isolated_daemon("daemon", &mut fallback_cmd, None).unwrap();
        assert_eq!(proc_pgrp(fallback.id()), fallback.id());
        assert!(fallback.wait().unwrap().success());
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn cgroup_freeze_helper_writes_and_observes_events_file() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-cg-{}", now_nanos()));
        fs::create_dir_all(&root).unwrap();
        let freeze = root.join("cgroup.freeze");
        let events = root.join("cgroup.events");
        fs::write(&freeze, "0\n").unwrap();
        fs::write(&events, "populated 1\nfrozen 1\n").unwrap();
        assert_eq!(is_cgroup_frozen(&freeze), Some(false));
        assert_eq!(write_cgroup_freeze(&freeze, true), Ok(()));
        assert_eq!(fs::read_to_string(&freeze).unwrap(), "1\n");
        assert_eq!(is_cgroup_frozen(&freeze), Some(true));

        fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
        assert_eq!(write_cgroup_freeze(&freeze, false), Ok(()));
        assert_eq!(fs::read_to_string(&freeze).unwrap(), "0\n");
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn resume_device_fast_waits_for_cgroup_events_thaw() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-fast-{}", now_nanos()));
        let paths = XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: root.join("runtimes"),
            state_dir: root.join("state"),
        };
        fs::create_dir_all(&root).unwrap();
        let freeze = root.join("cgroup.freeze");
        let events = root.join("cgroup.events");
        fs::write(&freeze, "1\n").unwrap();
        fs::write(&events, "populated 1\nfrozen 1\n").unwrap();

        let rec = SessionRecord {
            udid: "11111111-2222-4333-8444-555555555555".to_owned(),
            engine: "podman".to_owned(),
            container_name: "xsim-fast-test".to_owned(),
            gpud_pid: None,
            serve_pid: None,
            serve_starttime: None,
            power_pid: None,
            container_pid: None,
            container_starttime: None,
            cgroup_freeze_path: Some(freeze.clone()),
            standby: true,
            socket_dir: root.join("sock"),
            session_dir: root.join("session"),
        };

        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            drop(fs::write(&events, "populated 1\nfrozen 0\n"));
        });
        let resumed = resume_device_fast(&paths, &rec, &freeze);
        assert!(handle.join().is_ok());
        assert!(resumed.is_ok(), "unexpected error: {resumed:?}");
        assert!(!resumed.unwrap().standby);
        assert_eq!(fs::read_to_string(&freeze).unwrap(), "0\n");
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn resume_device_fast_reverts_session_record_when_thaw_times_out() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-fast-fail-{}", now_nanos()));
        let paths = XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: root.join("runtimes"),
            state_dir: root.join("state"),
        };
        fs::create_dir_all(&root).unwrap();
        let freeze = root.join("cgroup.freeze");
        let events = root.join("cgroup.events");
        fs::write(&freeze, "1\n").unwrap();
        fs::write(&events, "populated 1\nfrozen 1\n").unwrap();

        let rec = SessionRecord {
            udid: "11111111-2222-4333-8444-555555555556".to_owned(),
            engine: "podman".to_owned(),
            container_name: "xsim-fast-fail-test".to_owned(),
            gpud_pid: None,
            serve_pid: None,
            serve_starttime: None,
            power_pid: None,
            container_pid: None,
            container_starttime: None,
            cgroup_freeze_path: Some(freeze.clone()),
            standby: true,
            socket_dir: root.join("sock"),
            session_dir: root.join("session"),
        };
        save_session_record(&paths, &rec).unwrap();

        let err = resume_device_fast(&paths, &rec, &freeze).unwrap_err();
        assert!(err.contains("timed out"), "unexpected error: {err}");
        let loaded = crate::store::load_session_record(&paths, &rec.udid)
            .unwrap()
            .unwrap();
        assert!(loaded.standby, "standby flag should revert when thaw fails");
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn lavapipe_defaults_to_60_hz_and_preserves_bounded_refresh_overrides() {
        for (key, value) in [
            ("XSIM_GPU_BACKEND", "lavapipe"),
            ("XSIM_CI_PROFILE", "lavapipe-1x"),
            ("XSIM_CI_PROFILE", "lavapipe-2x"),
        ] {
            let mut env = BTreeMap::from([("XSIM_GPU_BACKEND".into(), "hardware".into())]);
            assert_eq!(refresh_centihz(&env, "iPhone 17 Pro"), 12000);
            env.insert(key.into(), value.into());
            assert_eq!(refresh_centihz(&env, "iPhone 17 Pro"), 6000);
            for (raw, expected) in [
                ("3000", 3000),
                (" 7500 ", 7500),
                ("12000", 12000),
                ("2999", 6000),
                ("12001", 6000),
                ("bad", 6000),
            ] {
                env.insert("XSIM_REFRESH_CENTIHZ".into(), raw.into());
                assert_eq!(refresh_centihz(&env, "iPhone 17 Pro"), expected);
            }
        }
    }

    #[test]
    fn lavapipe_thread_budget_reserves_cpu_for_other_devices() {
        for (cpus, active, expected) in [
            (1, 0, 4),
            (8, 0, 8),
            (2, 1, 4),
            (6, 1, 6),
            (12, 1, 8),
            (12, 2, 4),
            (1, 8, 2),
            (12, 4, 3),
            (64, 8, 4),
        ] {
            let mode = GpudMode::Dedicated { active };
            assert_eq!(mode.lavapipe_threads(cpus), expected);
        }
        for (cpus, expected) in [(1, 4), (7, 5), (9, 6), (12, 8), (64, 8)] {
            assert_eq!(GpudMode::Shared.lavapipe_threads(cpus), expected);
        }
    }

    #[test]
    fn gpud_environment_forwards_ksm_and_preserves_explicit_thread_counts() {
        let settings = |backend, mode, env: &BTreeMap<String, String>| {
            let mut cmd = Command::new("xsim-gpud");
            configure_gpud_env(&mut cmd, backend, mode, 12, env);
            cmd.get_envs()
                .filter_map(|(key, value)| {
                    Some((key.to_str()?.to_owned(), value?.to_str()?.to_owned()))
                })
                .collect::<BTreeMap<_, _>>()
        };
        for (mode, threads) in [
            (GpudMode::Dedicated { active: 4 }, "3"),
            (GpudMode::Dedicated { active: 1 }, "8"),
            (GpudMode::Shared, "8"),
        ] {
            let mut env = BTreeMap::new();
            let hw = settings("hardware", mode, &env);
            assert!(!hw.contains_key("LP_NUM_THREADS"));
            assert!(!hw.contains_key("XSIM_GPUD_KSM"));
            assert_eq!(settings("lavapipe", mode, &env)["LP_NUM_THREADS"], threads);
            env.insert("XSIM_GPUD_KSM".into(), "yes".into());
            for (raw, expected) in [("", threads), ("  ", threads), ("13", "13"), ("0", "0")] {
                env.insert("LP_NUM_THREADS".into(), raw.into());
                let actual = settings("lavapipe", mode, &env);
                assert_eq!(actual["LP_NUM_THREADS"], expected);
                assert_eq!(actual["XSIM_GPUD_KSM"], "yes");
            }
            env.insert("XSIM_GPUD_KSM".into(), "off".into());
            assert_eq!(settings("hardware", mode, &env)["XSIM_GPUD_KSM"], "off");
        }
    }

    #[test]
    fn dedicated_and_shared_daemons_reuse_fleet_cache_unless_isolated()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = PathBuf::from(format!("/tmp/xsim-gpud-cache-{}", now_nanos()));
        let (paths, _, _) = make_synthetic_boot_inputs(&root, "D1");
        let env = BTreeMap::from([("XSIM_GPUD_SHARED".into(), "1".into())]);
        let fleet = paths.state_dir.join("fleet/gpud-cache");
        let shared = gpud_cache_dir(&paths, "lavapipe", &env, fleet.join("default-lavapipe"))?;
        assert_eq!(shared, fleet.join("lavapipe"));
        assert!(!fleet.join("default-lavapipe").exists());
        assert_eq!(
            gpud_cache_dir(&paths, "hardware", &env, fleet.join("uuid-abc"))?,
            fleet.join("uuid-abc")
        );
        let env = BTreeMap::new();
        let isolated = BTreeMap::from([("XSIM_TEST_ISOLATION".into(), "on".into())]);
        for udid in ["D1", "D2"] {
            let layout = device_layout(&paths, udid);
            let cache = |backend, env| dedicated_gpud_cache(&paths, &layout, backend, env);
            assert_eq!(cache("lavapipe", &env)?, shared);
            assert!(shared.is_dir());
            assert!(!layout.gpud_cache_dir.exists());
            assert_eq!(cache("hardware", &env)?, fleet.join("default-hardware"));
            assert_eq!(cache("hardware", &isolated)?, layout.gpud_cache_dir);
            assert!(layout.gpud_cache_dir.is_dir());
            assert_eq!(cache("lavapipe", &isolated)?, layout.gpud_cache_dir);
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn auto_lavapipe_releases_last_scope_unless_sharing_is_explicit() {
        let mut env = BTreeMap::new();
        let software = "xsim-gpud ready device=cpu backend=lavapipe_memfd uuid=123";
        let hardware = "xsim-gpud ready device=gpu backend=hardware uuid=abc";
        assert_eq!(shared_idle_after_ready("auto", &env, software), 0);
        assert_eq!(shared_idle_after_ready("auto", &env, hardware), 300);
        assert_eq!(shared_idle_after_ready("hardware", &env, software), 300);
        assert_eq!(shared_idle_after_ready("auto", &env, ""), 300);
        env.insert("XSIM_GPUD_SHARED".into(), "1".into());
        assert_eq!(shared_idle_after_ready("auto", &env, software), 300);
        env.clear();
        env.insert("XSIM_GPUD_IDLE_SECS".into(), "45".into());
        assert_eq!(shared_idle_after_ready("auto", &env, software), 45);
    }

    #[test]
    fn lavapipe_sharing_requires_opt_in_and_respects_test_isolation() {
        let gpud = Path::new("xsim-gpud");
        for (value, enabled) in [
            ("1", true),
            ("YES", true),
            (" true ", true),
            ("on", true),
            ("0", false),
            ("off", false),
            ("unknown", false),
            ("", false),
        ] {
            let mut env = BTreeMap::from([("XSIM_GPUD_SHARED".into(), value.into())]);
            assert_eq!(should_use_shared_gpud("lavapipe", gpud, &env), enabled);
            env.insert("XSIM_TEST_ISOLATION".into(), "1".into());
            assert!(!should_use_shared_gpud("lavapipe", gpud, &env));
        }
    }

    #[test]
    fn gpud_multiplex_selection_uuid_validation_and_admission_policy() {
        let gpud = Path::new("/usr/local/bin/xsim-gpud");
        let stub = Path::new("/bin/true");
        let empty = BTreeMap::new();
        assert!(should_use_shared_gpud("auto", gpud, &empty));
        assert!(should_use_shared_gpud("hardware", gpud, &empty));
        assert!(!should_use_shared_gpud("lavapipe", gpud, &empty));
        assert!(!should_use_shared_gpud("auto", stub, &empty));

        let shared_off = BTreeMap::from([("XSIM_GPUD_SHARED".to_owned(), "0".to_owned())]);
        assert!(!should_use_shared_gpud("hardware", gpud, &shared_off));
        let test_iso = BTreeMap::from([("XSIM_TEST_ISOLATION".to_owned(), "1".to_owned())]);
        assert!(!should_use_shared_gpud("hardware", gpud, &test_iso));
        let force_stub = BTreeMap::from([("XSIM_GPUD_SHARED".to_owned(), "1".to_owned())]);
        assert!(should_use_shared_gpud("auto", stub, &force_stub));

        let uuid_env = BTreeMap::from([(
            "XSIM_GPU_DEVICE_UUID".to_owned(),
            "11112222-3333-4444-5555-666677778888".to_owned(),
        )]);
        assert_eq!(
            requested_gpu_uuid("hardware", &uuid_env)
                .unwrap()
                .as_deref(),
            Some("11112222333344445555666677778888")
        );
        assert_eq!(requested_gpu_uuid("lavapipe", &uuid_env).unwrap(), None);
        let bad_uuid = BTreeMap::from([("XSIM_GPU_DEVICE_UUID".to_owned(), "bad".to_owned())]);
        assert!(requested_gpu_uuid("hardware", &bad_uuid).is_err());

        let policy_env = BTreeMap::from([
            ("XSIM_MAX_BOOTED_DEVICES".to_owned(), "4".to_owned()),
            ("XSIM_MAX_GPU_SESSIONS".to_owned(), "2".to_owned()),
        ]);
        let policy = admission_policy_from_env(&policy_env, "hardware", None);
        assert_eq!((policy.max_booted_devices, policy.max_gpu_sessions), (4, 2));
        let sw_req = build_simctl_lease_request("D1", "s1", false, "lavapipe", None, &empty);
        assert!(!sw_req.requires_gpu);
    }

    fn container_options(
        engine: ContainerEngine,
        env: &BTreeMap<String, String>,
    ) -> Result<ContainerLaunchOptions, String> {
        runtime_options(
            engine,
            env,
            detect_host_total_memory_bytes(),
            false,
            AbiGuestArch::X86_64,
        )
    }

    fn admission_memory(
        engine: ContainerEngine,
        env: &BTreeMap<String, String>,
    ) -> Result<u64, String> {
        admission_for_options(&container_options(engine, env)?, env)
    }

    #[test]
    fn cache_free_desktop_admission_and_overrides() -> Result<(), String> {
        const GIB: u64 = 1 << 30;
        let ram = Some(116 * GIB / 10);
        for engine in [ContainerEngine::Podman, ContainerEngine::Docker] {
            let mut env = BTreeMap::new();
            let opts = runtime_options(engine, &env, ram, true, AbiGuestArch::X86_64)?;
            assert_eq!(opts.resources.memory_bytes, 8 * GIB);
            let charge = admission_for_options(&opts, &env)?;
            assert_eq!(charge, 6 * GIB);
            let policy = admission_policy_from_env(&env, "auto", ram);
            assert!(charge + policy.min_free_host_memory_bytes <= 9 * GIB);
            env.insert("XSIM_CI_PROFILE".into(), "lavapipe-1x".into());
            let ci = runtime_options(engine, &env, ram, true, AbiGuestArch::X86_64)?;
            assert_eq!(ci.resources.memory_bytes, 6 * GIB);
            assert_eq!(ci.resources.memory_swap_bytes, Some(6 * GIB));
            assert_eq!(
                admission_for_options(&ci, &env)?,
                6 * GIB + LAVAPIPE_GPUD_RSS_BYTES
            );
            env.clear();
            env.insert("XSIM_CONTAINER_MEMORY_MB".into(), "5120".into());
            let custom = runtime_options(engine, &env, ram, true, AbiGuestArch::X86_64)?;
            assert_eq!(custom.resources.memory_bytes, 5 * GIB);
            assert_eq!(custom.resources.memory_swap_bytes, Some(5 * GIB));
            assert_eq!(admission_for_options(&custom, &env)?, 5 * GIB);
        }
        Ok(())
    }

    #[test]
    fn explicit_memory_limits_win_over_the_translated_guest_ceiling() -> Result<(), String> {
        const GIB: u64 = 1 << 30;
        let engine = ContainerEngine::Podman;
        let options = |env: &BTreeMap<String, String>| {
            runtime_options(engine, env, Some(32 * GIB), false, AbiGuestArch::Arm64)
        };
        let mut env = BTreeMap::new();
        let default = options(&env)?;
        let translated = current_host_arch() == AbiHostArch::X86_64;
        let (limit, charge) = if translated { (12, 8) } else { (8, 6) };
        assert_eq!(default.resources.memory_bytes, limit * GIB);
        assert_eq!(admission_for_options(&default, &env)?, charge * GIB);
        env.insert("XSIM_CONTAINER_MEMORY_MB".into(), "5120".into());
        assert_eq!(options(&env)?.resources.memory_bytes, 5 * GIB);
        env.clear();
        env.insert("XSIM_CI_PROFILE".into(), "lavapipe-1x".into());
        assert_eq!(options(&env)?.resources.memory_bytes, 6 * GIB);
        Ok(())
    }

    #[test]
    fn dense_ci_profiles_are_explicit_and_paths_use_the_whole_udid() {
        let mut env = BTreeMap::from([
            ("XSIM_CONTAINER_MEMORY_MB".to_owned(), "2048".to_owned()),
            ("XSIM_CONTAINER_CPUS".to_owned(), "1.5".to_owned()),
            ("XSIM_GPU_BACKEND".to_owned(), "auto".to_owned()),
            ("XSIM_CI_PROFILE".to_owned(), "lavapipe-1x".to_owned()),
        ]);
        let opts = container_options(ContainerEngine::Podman, &env).unwrap();
        assert_eq!(opts.resources.memory_bytes, 2 << 30);
        assert_eq!(opts.resources.cpus_millicores, 1500);
        assert_eq!(
            admission_memory(ContainerEngine::Podman, &env),
            Ok((2 << 30) + LAVAPIPE_GPUD_RSS_BYTES)
        );
        assert_eq!(opts.display_scale, Some(1));
        env.insert("XSIM_DISPLAY_SCALE".into(), "3".into());
        assert_eq!(
            CiProfile::from_env(&env).unwrap(),
            CiProfile {
                gpu_backend: "lavapipe",
                display_scale: Some(3)
            }
        );
        env.insert("XSIM_CI_PROFILE".into(), "default".into());
        assert_eq!(CiProfile::from_env(&env).unwrap().gpu_backend, "auto");
        env.insert("XSIM_DISPLAY_SCALE".into(), "4".into());
        assert!(
            CiProfile::from_env(&env)
                .unwrap_err()
                .contains("XSIM_DISPLAY_SCALE")
        );
        env.insert("XSIM_CI_PROFILE".into(), "bad".into());
        assert!(
            CiProfile::from_env(&env)
                .unwrap_err()
                .contains("XSIM_CI_PROFILE")
        );
        let names: std::collections::BTreeSet<_> = (0..4)
            .map(|i| short_udid_slug(&format!("AAAAAAAA-BBBB-CCCC-{i}")))
            .collect();
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn dense_container_overrides_are_independent_and_admission_includes_dedicated_rss() {
        const GIB: u64 = 1 << 30;
        let engine = ContainerEngine::Docker;
        let mut env = BTreeMap::from([("XSIM_CI_PROFILE".into(), "lavapipe-2x".into())]);
        let base = ContainerLaunchOptions::for_engine(engine).resources;
        let limit = base.memory_bytes.min(6 * GIB);
        let opts = container_options(engine, &env).unwrap();
        assert_eq!(opts.resources.memory_bytes, limit);
        assert_eq!(
            opts.resources.cpus_millicores,
            base.cpus_millicores.min(8_000)
        );
        assert_eq!(admission_memory(engine, &env), Ok(limit + (768 << 20)));
        env.insert("XSIM_CONTAINER_CPUS".into(), "9.5".into());
        let cpu = container_options(engine, &env).unwrap().resources;
        assert_eq!(cpu.cpus_millicores, 9500);
        assert_eq!(cpu.memory_bytes, limit);
        env.remove("XSIM_CONTAINER_CPUS");
        env.insert("XSIM_CONTAINER_MEMORY".into(), (5 * GIB).to_string());
        let memory = container_options(engine, &env).unwrap().resources;
        assert_eq!(memory.cpus_millicores, base.cpus_millicores.min(8_000));
        assert_eq!(memory.memory_bytes, 5 * GIB);
        assert_eq!(memory.memory_reservation_bytes, Some(5 * GIB / 4 * 3));
        assert_eq!(memory.memory_swap_bytes, Some(5 * GIB));
        env.insert("XSIM_GPUD_SHARED".into(), "1".into());
        assert_eq!(admission_memory(engine, &env), Ok(5 * GIB));
        env.insert("XSIM_TEST_ISOLATION".into(), "yes".into());
        assert_eq!(admission_memory(engine, &env), Ok(5 * GIB + (768 << 20)));
        env.insert("XSIM_CONTAINER_MEMORY_MB".into(), "1024".into());
        assert_eq!(container_memory_override(&env), Ok(Some(GIB)));
        env.insert("XSIM_CONTAINER_MEMORY_BYTES".into(), u64::MAX.to_string());
        assert!(
            admission_memory(engine, &env)
                .unwrap_err()
                .contains("overflow")
        );
        env.clear();
        env.insert("XSIM_GPU_BACKEND".into(), "hardware".into());
        assert_eq!(
            admission_memory(engine, &env).unwrap(),
            base.memory_reservation_bytes.unwrap()
        );
    }

    #[test]
    fn lavapipe_1x_admission_charges_the_ceiling_and_only_dedicated_rss() {
        let engine = ContainerEngine::Podman;
        let mut env = BTreeMap::from([("XSIM_CI_PROFILE".into(), "lavapipe-1x".into())]);
        let limit = ContainerLaunchOptions::for_engine(engine)
            .resources
            .memory_bytes
            .min(6 << 30);
        assert_eq!(admission_memory(engine, &env), Ok(limit + (768 << 20)));
        env.insert("XSIM_GPUD_SHARED".into(), "1".into());
        assert_eq!(admission_memory(engine, &env), Ok(limit));
    }

    #[test]
    fn lavapipe_fleet_on_24_gib_preserves_headroom_during_concurrent_admission() {
        const RAM: u64 = 24 << 30;
        let root = PathBuf::from(format!("/tmp/xsim-lavapipe-fleet-{}", now_nanos()));
        let mut env = BTreeMap::from([
            ("XSIM_CI_PROFILE".into(), "lavapipe-1x".into()),
            (
                "XSIM_MAX_HOST_MEMORY_BYTES".into(),
                (32_u64 << 30).to_string(),
            ),
            // Pin a ceiling, so that the result does not depend on the RAM of the test runner.
            ("XSIM_CONTAINER_MEMORY_MB".into(), "4096".into()),
            ("XSIM_GPUD_SHARED".into(), "1".into()),
        ]);
        assert_eq!(admission_memory(ContainerEngine::Podman, &env), Ok(4 << 30));
        env.remove("XSIM_GPUD_SHARED");
        let policy = admission_policy_from_env(&env, "lavapipe", Some(RAM));
        assert_eq!(policy.max_host_memory_bytes, 22 << 30);
        let supervisor = FleetSupervisor::new(&root, policy).with_meminfo_override(
            xsim_runtime::jetsam::MemInfoSnapshot {
                total_bytes: RAM,
                available_bytes: RAM,
                swap_total_bytes: 0,
                swap_free_bytes: 0,
            },
        );
        let charge = admission_memory(ContainerEngine::Podman, &env).unwrap();
        assert_eq!(charge, (4 << 30) + (768 << 20));
        let mut held = Vec::new();
        for i in 0..5 {
            let mut request =
                build_simctl_lease_request(&format!("D{i}"), "ci", false, "lavapipe", None, &env);
            request.requested_memory_bytes = charge;
            let lease = supervisor.acquire_lease(&request);
            if i == 4 {
                assert!(lease.unwrap_err().contains("fleet memory cap"));
            } else {
                held.push(lease.unwrap());
                let mode = dedicated_gpud_mode(&supervisor, "lavapipe", &env).unwrap();
                let expected = match i {
                    0 => 8,
                    1 | 2 => 4,
                    _ => 3,
                };
                assert_eq!(mode.lavapipe_threads(12), expected);
            }
        }
        drop(held);
        fs::remove_dir_all(root).unwrap();
    }

    // These fixtures stop before launching a container. Keep real admission
    // checks without reserving a full simulator on a busy developer host.
    fn synthetic_boot_env() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("XSIM_GPU_BACKEND".into(), "lavapipe".into()),
            ("XSIM_CONTAINER_MEMORY_MB".into(), "256".into()),
            (
                "XSIM_MIN_FREE_HOST_MEMORY_BYTES".into(),
                (256_u64 << 20).to_string(),
            ),
        ])
    }

    fn make_synthetic_boot_inputs(
        root: &Path,
        udid: &str,
    ) -> (XsimPaths, DiscoveredRuntime, StoredDevice) {
        let paths = XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: root.join("runtimes"),
            state_dir: root.join("state"),
        };
        let rt_root = root.join("rt");
        let prep = root.join("prep");
        let overlay = root.join("ovl");
        let coresim = root.join("cs");
        for dir in [&rt_root, &prep, &overlay, &coresim] {
            fs::create_dir_all(dir).unwrap();
        }
        let catalog = prep.join("catalog");
        fs::create_dir_all(&catalog).unwrap();
        for name in ["server.v2.tsv", "entitlements.bin"] {
            let path = catalog.join(name);
            fs::write(&path, b"fixture").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
        }
        let runtime = DiscoveredRuntime {
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            runtime_name: "iOS 26.5".to_owned(),
            version: "26.5".to_owned(),
            build_version: "23F1".to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17".to_owned(),
            device_type_name: "iPhone 17".to_owned(),
            product_family: "iPhone".to_owned(),
            prepared_dir: prep,
            manifest: xsim_runtime::PreparedRuntimeManifest {
                schema: "xsim.prepared-runtime.v1".to_owned(),
                engine: "podman".to_owned(),
                image: "localhost/xsim-runtime:test".to_owned(),
                runtime_root: rt_root,
                runtime_version: "26.5".to_owned(),
                runtime_build: "23F1".to_owned(),
                simulator_arch: AbiGuestArch::X86_64,
                launchd_sim_sha256: None,
                ro_hash_index_sha256: None,
                coresim: xsim_runtime::CoreSimMeta {
                    coresim_root: coresim,
                    coresimulator_version: None,
                    device_type_name: "iPhone 17".to_owned(),
                    model_identifier: None,
                },
                dyld_cache: None,
                catalog: xsim_runtime::CatalogMeta {
                    catalog_sha256: "0".repeat(64),
                    entitlements_sha256: "0".repeat(64),
                },
                overlay: xsim_runtime::OverlayMeta {
                    overlay_dir: overlay,
                },
                bridges: None,
            },
        };
        let device = StoredDevice {
            udid: udid.to_owned(),
            name: "iPhone Test".to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17".to_owned(),
            runtime_identifier: runtime.runtime_identifier.clone(),
            created_at_epoch_s: 1_700_000_000,
            last_booted_at: None,
        };
        crate::store::update_device_set(&paths, |set| {
            set.devices.push(device.clone());
            Ok(())
        })
        .unwrap();
        (paths, runtime, device)
    }

    #[test]
    fn boot_refuses_only_the_pinned_image_of_another_architecture() -> Result<(), String> {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-arch-{}", now_nanos()));
        let udid = "22222222-3333-4444-8555-666666666668";
        let (_, runtime, _) = make_synthetic_boot_inputs(&root, udid);
        let pin = OciImagePin::parse_toml(PINNED_OCI_TOML).map_err(|e| e.to_string())?;
        let pinned = pin.pinned_ref();
        for host in [AbiHostArch::X86_64, AbiHostArch::Aarch64] {
            let own = check_pinned_platform(&pin, host).is_ok();
            let res = check_boot_host(&runtime, &pinned, host);
            // The machine that runs this test is also checked, and it may be one that cannot translate x86_64.
            if current_host_arch() == AbiHostArch::X86_64 {
                assert_eq!(res.is_ok(), own, "{res:?}");
            }
            if let Err(err) = check_boot_host(&runtime, "localhost/own-image:dev", host) {
                assert!(!err.contains("runtime image"), "{err}");
            }
        }
        fs::remove_dir_all(root).map_err(|e| e.to_string())
    }

    #[test]
    fn invalid_prepared_catalog_stops_boot_before_staging() -> Result<(), String> {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-catalog-{}", now_nanos()));
        let udid = "22222222-3333-4444-8555-666666666667";
        let (paths, runtime, device) = make_synthetic_boot_inputs(&root, udid);
        let ctx = crate::execute::SimctlContext {
            paths: paths.clone(),
            engine: ContainerEngine::Docker,
            env_vars: BTreeMap::new(),
            stdin_bytes: None,
        };
        let catalog = runtime.prepared_dir.join("catalog");
        for name in ["server.v2.tsv", "entitlements.bin"] {
            let path = catalog.join(name);
            for mode in [0o644, 0o464, 0o446] {
                fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
                let err = crate::preset::boot(&ctx, &runtime, &device, false).unwrap_err();
                assert!(err.contains(name) && err.contains("read-only"), "{err}");
                assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, mode);
            }
            fs::remove_file(&path).unwrap();
            let err = crate::preset::boot(&ctx, &runtime, &device, false).unwrap_err();
            assert!(err.contains(name), "{err}");
            let target = catalog.join("target");
            fs::write(&target, b"fixture").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o444)).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(check_boot_catalog(&runtime.prepared_dir).is_err());
            fs::remove_file(&path).unwrap();
            fs::remove_file(target).unwrap();
            fs::write(&path, b"fixture").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
        }
        assert!(!device_layout(&paths, udid).session_dir.exists());
        fs::remove_dir_all(root).map_err(|e| e.to_string())
    }

    #[test]
    fn boot_device_enforces_supervisor_leases_and_rolls_back_on_error() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-sup-{}", now_nanos()));
        let udid = "22222222-3333-4444-8555-666666666666";
        let (paths, runtime, device) = make_synthetic_boot_inputs(&root, udid);
        let sup = FleetSupervisor::new(&paths.state_dir, HostAdmissionPolicy::default());
        let held = sup
            .acquire_lease(&LeaseRequest::new(
                udid,
                "xctest-hold",
                LeaseOwnerKind::Xctest,
            ))
            .unwrap();
        let env = synthetic_boot_env();
        let ctx = crate::execute::SimctlContext {
            paths: paths.clone(),
            engine: ContainerEngine::Podman,
            env_vars: env,
            stdin_bytes: None,
        };
        let denied = crate::preset::boot(&ctx, &runtime, &device, false).unwrap_err();
        assert!(
            denied.contains("already") || denied.contains("leased"),
            "{denied}"
        );
        drop(held);

        // Missing power bridge triggers daemon failure: lease must roll back cleanly.
        let fail_err = crate::preset::boot(&ctx, &runtime, &device, false).unwrap_err();
        assert!(fail_err.contains("iokit-power-bridge"), "{fail_err}");
        assert_eq!(sup.list_leases().unwrap().len(), 0);
        assert!(!resolve_socket_dir(&paths, &ctx.env_vars, udid).exists());

        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn only_early_podman_daemon_failure_skips_the_stop_grace() -> std::io::Result<()> {
        let root = PathBuf::from(format!("/tmp/xsim-rm-{}", now_nanos()));
        fs::create_dir_all(&root)?;
        assert_eq!(daemon_failure_grace(&root), "0");
        fs::write(root.join("boot-phases.json"), "{}")?;
        assert_eq!(daemon_failure_grace(&root), "3");
        fs::remove_dir_all(root)
    }

    #[test]
    fn shutdown_retains_lease_until_recorded_init_exits() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-shutdown-{}", now_nanos()));
        let udid = "22222222-3333-4444-8555-666666666668";
        let (paths, _, _) = make_synthetic_boot_inputs(&root, udid);
        let sup = FleetSupervisor::new(&paths.state_dir, HostAdmissionPolicy::default());
        let lease = sup
            .acquire_lease(&LeaseRequest::new(
                udid,
                "simctl-test",
                LeaseOwnerKind::Simctl,
            ))
            .unwrap();
        let pid = process::id();
        let ticks = read_proc_start_ticks(pid).unwrap();
        sup.handoff_lease_to_process(lease, pid, ticks, None)
            .unwrap();
        assert_eq!(sup.list_leases().unwrap().len(), 1);
        let layout = device_layout(&paths, udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        // The engine still reports this process as init after stop and rm fail.
        let engine = root.join("engine");
        let script = format!("#!/bin/sh\n[ \"$1\" = inspect ] || exit 1\necho {pid}\n");
        fs::write(&engine, script).unwrap();
        make_executable(&engine).unwrap();
        let mut rec = SessionRecord {
            udid: udid.to_owned(),
            engine: engine.display().to_string(),
            container_name: "xsim-nonexistent-test".to_owned(),
            gpud_pid: None,
            serve_pid: None,
            serve_starttime: None,
            power_pid: None,
            container_pid: Some(pid),
            container_starttime: Some(ticks),
            cgroup_freeze_path: None,
            standby: false,
            socket_dir: root.join("sock"),
            session_dir: layout.session_dir,
        };
        // A failed engine stop can leave init waiting on disk writeback.
        save_session_record(&paths, &rec).unwrap();
        let spawn = rec.session_dir.join("spawn-env.json");
        fs::write(&spawn, b"{}").unwrap();
        let err = shutdown_device(&paths, &rec).unwrap_err();
        assert!(err.contains("still stopping"), "{err}");
        assert!(layout.session_json.exists() && spawn.exists());
        assert_eq!(sup.list_leases().unwrap().len(), 1);

        // A reused PID is not the original container.
        fs::write(&engine, "#!/bin/sh\necho \"$@\" >> \"$0.calls\"\nexit 1\n").unwrap();
        rec.container_starttime = Some(ticks.saturating_add(1));
        assert!(shutdown_device(&paths, &rec).is_ok());
        assert_eq!(
            fs::read_to_string(root.join("engine.calls")).unwrap(),
            "rm -f xsim-nonexistent-test\n"
        );
        assert!(!layout.session_json.exists() && !spawn.exists());
        assert_eq!(sup.list_leases().unwrap().len(), 0);
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn boot_inspection_publishes_identity_before_readiness_and_watch_can_reap_it() {
        let root = PathBuf::from(format!("/tmp/xsim-boot-identity-{}", now_nanos()));
        let udid = "22222222-3333-4444-8555-666666666669";
        let (paths, _, _) = make_synthetic_boot_inputs(&root, udid);
        let layout = device_layout(&paths, udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        let engine = root.join("engine");
        let pid = process::id();
        let ticks = read_proc_starttime(pid).unwrap();
        fs::write(&engine, format!("#!/bin/sh\necho {pid}\n")).unwrap();
        make_executable(&engine).unwrap();
        let pending = SessionRecord {
            udid: udid.to_owned(),
            engine: engine.display().to_string(),
            container_name: "booting".to_owned(),
            gpud_pid: None,
            serve_pid: Some(pid),
            serve_starttime: Some(ticks),
            power_pid: None,
            container_pid: None,
            container_starttime: None,
            cgroup_freeze_path: None,
            standby: false,
            socket_dir: root.join("sock"),
            session_dir: layout.session_dir,
        };
        save_session_record(&paths, &pending).unwrap();
        let published = record_container_identity(&paths, &pending).unwrap();
        fs::remove_file(&engine).unwrap();
        let saved = crate::store::load_session_record(&paths, udid)
            .unwrap()
            .unwrap();
        assert_eq!(saved, published);
        assert_eq!(saved.container_pid, Some(pid));
        assert_eq!(saved.container_starttime, Some(ticks));
        assert_eq!(inspect_session_state(&saved), SessionState::Booted);
        // The engine confirms that the container is gone before the record goes.
        let gone = "#!/bin/sh\necho \"Error: no such object: $4\" >&2\nexit 1\n";
        fs::write(&engine, gone).unwrap();
        make_executable(&engine).unwrap();
        watch_boot(&paths, udid, pid, ticks, std::io::empty()).unwrap();
        assert!(!layout.session_json.exists());
        fs::remove_dir_all(root).unwrap();
    }

    fn handle_mock_gpud_conn(
        conn: &mut UnixStream,
        events: &std::sync::Mutex<Vec<(u32, u64, String)>>,
    ) {
        let mut hdr = [0_u8; MVH_REQ_LEN];
        if conn.read_exact(&mut hdr).is_err() {
            return;
        }
        let op = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
        let arg0 = u64::from_le_bytes([
            hdr[16], hdr[17], hdr[18], hdr[19], hdr[20], hdr[21], hdr[22], hdr[23],
        ]);
        let plen =
            usize::try_from(u32::from_le_bytes([hdr[44], hdr[45], hdr[46], hdr[47]])).unwrap_or(0);
        let mut pay = vec![0_u8; plen];
        if plen > 0 {
            drop(conn.read_exact(&mut pay));
        }
        events
            .lock()
            .unwrap()
            .push((op, arg0, String::from_utf8_lossy(&pay).into_owned()));
        let mut resp = [0_u8; MVH_RESP_LEN];
        resp[0..4].copy_from_slice(&MVH_MAGIC.to_le_bytes());
        resp[8..16].copy_from_slice(&arg0.to_le_bytes());
        drop(conn.write_all(&resp));
    }

    fn spawn_mock_gpud_rpc_loop(
        sock_path: &Path,
        events: std::sync::Arc<std::sync::Mutex<Vec<(u32, u64, String)>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> thread::JoinHandle<()> {
        use std::os::unix::net::UnixListener;
        let listener = UnixListener::bind(sock_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut conn, _)) => handle_mock_gpud_conn(&mut conn, &events),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        })
    }

    fn acquire_test_shared_gpud(
        paths: &XsimPaths,
        udid: &str,
        sock_dir: &Path,
        gpu_uuid: &str,
    ) -> (DeviceLayout, GpudLaunchOutcome) {
        let layout = device_layout(paths, udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        let out = acquire_shared_gpud(
            paths,
            &layout,
            udid,
            sock_dir,
            Path::new("xsim-gpud"),
            "hardware",
            Some(gpu_uuid),
            8,
            &BTreeMap::new(),
        )
        .unwrap();
        (layout, out)
    }

    fn exercise_concurrent_scopes(
        paths: &XsimPaths,
        uuid: &str,
        gpud_dir: &Path,
        key: &str,
        events: &std::sync::Mutex<Vec<(u32, u64, String)>>,
    ) {
        let devices = ["DEV-1", "DEV-2", "DEV-3", "DEV-4"];
        let launched = thread::scope(|scope| {
            let jobs = devices.map(|udid| {
                scope.spawn(move || {
                    let socket = resolve_socket_dir(paths, &BTreeMap::new(), udid);
                    acquire_test_shared_gpud(paths, udid, &socket, uuid)
                })
            });
            jobs.into_iter()
                .map(|job| job.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mid: SharedGpudRegistryEntry =
            read_json_file(&gpud_dir.join(format!("{key}.json"))).unwrap();
        assert_eq!(mid.active_scopes.len(), 4);
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.0 == MVH_OP_BIND_DEVICE_ENDPOINT)
                .map(|e| &e.2)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            4
        );
        for (udid, (layout, out)) in devices.iter().zip(launched) {
            assert_eq!(out.dedicated_pid, None);
            assert_eq!(out.vulkan_uuid.as_deref(), Some(uuid));
            release_shared_gpud_for_session(&paths.state_dir, &layout.session_dir, udid);
        }
    }

    fn verify_warm_reuse(
        paths: &XsimPaths,
        uuid: &str,
        registry: &Path,
        pid: u32,
    ) -> Result<(), String> {
        let idle: SharedGpudRegistryEntry = read_json_file(registry)?;
        assert_eq!(idle.pid, pid);
        assert_eq!(idle.active_scopes, BTreeMap::new());
        let device_id = "DEV-5";
        let socket = resolve_socket_dir(paths, &BTreeMap::new(), device_id);
        let (layout, _) = acquire_test_shared_gpud(paths, device_id, &socket, uuid);
        let mut reused: SharedGpudRegistryEntry = read_json_file(registry)?;
        assert_eq!(reused.pid, pid);
        assert_eq!(reused.active_scopes.get(device_id), Some(&5));
        // A daemon launched without an idle timeout must be retired immediately.
        reused.idle_timeout_secs = 0;
        write_json_atomic(registry, &reused)?;
        release_shared_gpud_for_session(&paths.state_dir, &layout.session_dir, device_id);
        assert!(!registry.exists());
        Ok(())
    }

    #[test]
    fn shared_gpud_registry_multiplexes_four_devices_and_retires_per_scope_cleanly() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};
        let root = PathBuf::from(format!("/tmp/xsim-simctl-mux-{}", now_nanos()));
        let paths = XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: root.join("runtimes"),
            state_dir: root.join("state"),
        };
        let gpud_dir = paths.state_dir.join("fleet").join("gpud");
        fs::create_dir_all(&gpud_dir).unwrap();
        let ctrl_sock = root.join("ctrl.sock");
        let events = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let srv = spawn_mock_gpud_rpc_loop(&ctrl_sock, Arc::clone(&events), Arc::clone(&stop));

        let mut dummy_daemon = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let uuid = "aaaa1111bbbb2222cccc3333dddd4444";
        let key = format!("uuid-{uuid}");
        let pid = dummy_daemon.id();
        let default_cache = paths.state_dir.join("fleet/gpud-cache").join(&key);
        let reg_entry = SharedGpudRegistryEntry {
            key: key.clone(),
            pid,
            start_ticks: read_proc_start_ticks(pid).unwrap(),
            control_sock: ctrl_sock,
            vulkan_device_uuid: Some(uuid.to_owned()),
            backend: "hardware".to_owned(),
            idle_timeout_secs: 300,
            launch_fingerprint: gpud_launch_fingerprint(
                Path::new("xsim-gpud"),
                &default_cache,
                8,
                &BTreeMap::new(),
            ),
            next_scope_id: 1,
            active_scopes: BTreeMap::new(),
        };
        write_json_atomic(&gpud_dir.join(format!("{key}.json")), &reg_entry).unwrap();

        exercise_concurrent_scopes(&paths, uuid, &gpud_dir, &key, &events);
        assert_eq!(
            verify_warm_reuse(&paths, uuid, &gpud_dir.join(format!("{key}.json")), pid),
            Ok(())
        );
        drop(dummy_daemon.kill());
        drop(dummy_daemon.wait());
        stop.store(true, Ordering::Release);
        srv.join().unwrap();

        let ops: Vec<(u32, u64)> = events
            .lock()
            .unwrap()
            .iter()
            .map(|(o, a, _)| (*o, *a))
            .collect();
        assert!(ops.contains(&(MVH_OP_BIND_DEVICE_ENDPOINT, 1)));
        assert!(ops.contains(&(MVH_OP_BIND_DEVICE_ENDPOINT, 2)));
        assert!(ops.contains(&(MVH_OP_UNBIND_DEVICE_ENDPOINT, 1)));
        assert!(ops.contains(&(MVH_OP_UNBIND_DEVICE_ENDPOINT, 2)));
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn build_detached_run_argv_attaches_hardened_seccomp_profile_for_podman() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-sec-{}", now_nanos()));
        let udid = "33333333-4444-4555-8666-777777777777";
        let (paths, runtime, _device) = make_synthetic_boot_inputs(&root, udid);
        let layout = device_layout(&paths, udid);
        let boot_script = layout.session_dir.join("in_container_boot.py");
        let sock_dir = root.join("sock");
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::create_dir_all(&sock_dir).unwrap();
        fs::write(&boot_script, "#!/usr/bin/env python3\n").unwrap();
        let env = BTreeMap::new();

        let (prog, argv) = build_detached_run_argv_with_options(
            &layout,
            &runtime,
            udid,
            "sim-test",
            &sock_dir,
            &boot_script,
            ContainerEngine::Podman,
            &env,
            container_options(ContainerEngine::Podman, &env).unwrap(),
        )
        .unwrap();
        assert_eq!(prog, "podman");
        let seccomp_path = layout.session_dir.join("xsim-seccomp.json");
        assert!(seccomp_path.is_file());
        let expected_opt = format!("seccomp={}", seccomp_path.display());
        assert!(
            argv.windows(2)
                .any(|w| w == ["--security-opt", expected_opt.as_str()])
        );
        assert!(argv.contains(&"--userns=keep-id:uid=1000,gid=1000".to_owned()));
        assert!(argv.windows(2).any(|w| w == ["--cap-drop", "ALL"]));
        assert!(argv.windows(2).any(|w| w == ["--cap-add", "SYS_CHROOT"]));
        assert!(!argv.iter().any(|a| a.contains("unconfined")));
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn build_detached_run_argv_attaches_hardened_seccomp_and_caps_for_docker() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-docker-sec-{}", now_nanos()));
        let udid = "33333333-4444-4555-8666-777777777778";
        let (paths, runtime, _device) = make_synthetic_boot_inputs(&root, udid);
        let layout = device_layout(&paths, udid);
        let boot_script = layout.session_dir.join("in_container_boot.py");
        let sock_dir = root.join("sock");
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::create_dir_all(&sock_dir).unwrap();
        fs::write(&boot_script, "#!/usr/bin/env python3\n").unwrap();
        let env = BTreeMap::new();

        let (prog, argv) = build_detached_run_argv_with_options(
            &layout,
            &runtime,
            udid,
            "sim-test-docker",
            &sock_dir,
            &boot_script,
            ContainerEngine::Docker,
            &env,
            container_options(ContainerEngine::Docker, &env).unwrap(),
        )
        .unwrap();
        assert_eq!(prog, "docker");
        let seccomp_path = layout.session_dir.join("xsim-seccomp.json");
        assert!(seccomp_path.is_file());
        let expected_opt = format!("seccomp={}", seccomp_path.display());
        assert!(
            argv.windows(2)
                .any(|w| w == ["--security-opt", expected_opt.as_str()])
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["--security-opt", "apparmor=unconfined"])
        );
        assert!(argv.windows(2).any(|w| w == ["--cap-drop", "ALL"]));
        assert!(argv.windows(2).any(|w| w == ["--cap-add", "SYS_ADMIN"]));
        assert!(!argv.windows(2).any(|w| w == ["--user", "0:0"]));
        assert!(!argv.iter().any(|a| a == "seccomp=unconfined"));
        assert!(!argv.contains(&"--network=host".to_owned()));
        if fs::metadata("/dev/shm").ok().map(|m| m.dev())
            != fs::metadata(&layout.session_dir).ok().map(|m| m.dev())
        {
            let expected_etc = docker_etc_fallback_dir(udid);
            assert!(expected_etc.join("hostname").is_file());
            for name in ["hostname", "hosts", "resolv.conf"] {
                assert!(argv.contains(&format!(
                    "{}:/etc/{name}:ro",
                    expected_etc.join(name).display()
                )));
            }
            drop(fs::remove_dir_all(expected_etc));
        }
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn boot_files_keep_unchanged_content_and_repair_changes() -> Result<(), String> {
        let root = PathBuf::from(format!("/tmp/xsim-skip-writes-{}", now_nanos()));
        let profile = write_seccomp_profile(&root)?;
        let etc = root.join("hostname");
        let write = || write_etc_overlay_file(&root, "hostname", &root.join("missing"), "default");
        write()?;
        let inode = fs::metadata(&profile).unwrap().ino();
        let time = fs::metadata(&etc).unwrap().modified().unwrap();
        write_seccomp_profile(&root)?;
        write()?;
        assert_eq!(fs::metadata(&profile).unwrap().ino(), inode);
        assert_eq!(fs::metadata(&etc).unwrap().modified().unwrap(), time);
        fs::write(&profile, "stale").unwrap();
        fs::write(&etc, "stale").unwrap();
        write_seccomp_profile(&root)?;
        write()?;
        assert_ne!(fs::metadata(&profile).unwrap().ino(), inode);
        assert_eq!(fs::read_to_string(etc).unwrap(), "default");
        fs::remove_dir_all(root).unwrap();
        Ok(())
    }

    #[test]
    fn boot_preparation_stages_both_embedded_python_files() {
        let root = PathBuf::from(format!("/tmp/xsim-boot-scripts-{}", now_nanos()));
        let (paths, _, _) = make_synthetic_boot_inputs(&root, "D");
        let layout = device_layout(&paths, "D");
        let script = prepare_boot_script(&layout, false, ContainerEngine::Docker).unwrap();
        assert_eq!(script, layout.session_dir.join("in_container_boot.py"));
        let before = fs::metadata(&script).unwrap().modified().unwrap();
        prepare_boot_script(&layout, false, ContainerEngine::Docker).unwrap();
        assert_eq!(before, fs::metadata(&script).unwrap().modified().unwrap());
        for (path, contents) in [
            (script, EMBEDDED_IN_CONTAINER_BOOT_PY),
            (
                layout.session_dir.join("in_container_boot_readiness.py"),
                EMBEDDED_IN_CONTAINER_BOOT_READINESS_PY,
            ),
        ] {
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn boot_preparation_clears_stale_readiness_and_reports_removal_errors() -> Result<(), String> {
        let root = PathBuf::from(format!("/tmp/xsim-boot-prep-{}", now_nanos()));
        let (paths, _, _) = make_synthetic_boot_inputs(&root, "D");
        let layout = device_layout(&paths, "D");
        let prepare = |fresh| prepare_boot_script(&layout, fresh, ContainerEngine::Docker);
        prepare(false)?;
        for name in ["home-ready", "boot-phases.json", "fleet-gpud.json"] {
            let path = layout.session_dir.join(name);
            fs::write(&path, "stale").map_err(|e| e.to_string())?;
            prepare(false)?;
            assert!(!path.exists());
            fs::create_dir(&path).map_err(|e| e.to_string())?;
            assert!(prepare(true).is_err_and(|err| err.contains(name)));
            fs::remove_dir(path).map_err(|e| e.to_string())?;
        }
        fs::remove_dir_all(root).map_err(|e| e.to_string())
    }

    #[test]
    fn build_detached_run_argv_wires_tz_memory_and_diag_env() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-tz-{}", now_nanos()));
        let udid = "44444444-5555-4666-8777-888888888888";
        let (paths, runtime, _device) = make_synthetic_boot_inputs(&root, udid);
        let layout = device_layout(&paths, udid);
        let boot_script = layout.session_dir.join("in_container_boot.py");
        let sock_dir = root.join("sock");
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::create_dir_all(&sock_dir).unwrap();
        fs::write(&boot_script, "#!/usr/bin/env python3\n").unwrap();
        let mut env = BTreeMap::new();
        env.insert("XSIM_HOST_TZ".to_owned(), "Asia/Tokyo".to_owned());
        env.insert("XSIM_DEFERRED_TIMEOUT_SECS".into(), "45.5".into());
        env.insert("XSIM_CONTAINER_MEMORY_MB".to_owned(), "3072".to_owned());
        env.insert("XSIM_CI_PROFILE".to_owned(), "lavapipe-2x".to_owned());
        env.insert("XSIM_IOSURFACE_DIAG".to_owned(), "1".to_owned());
        env.insert("XSIM_CAPTURE_UI_DAEMON_LOGS".to_owned(), "1".to_owned());
        let build = |env: &BTreeMap<String, String>| {
            build_detached_run_argv_with_options(
                &layout,
                &runtime,
                udid,
                "sim-test",
                &sock_dir,
                &boot_script,
                ContainerEngine::Docker,
                env,
                container_options(ContainerEngine::Docker, env)?,
            )
        };
        let (_, argv) = build(&env).unwrap();
        for kv in [
            "XSIM_HOST_TZ=Asia/Tokyo",
            "XSIM_HOST_MDNS=1",
            "XSIM_DEFERRED_TIMEOUT_SECS=45.5",
            "XSIM_DISPLAY_SCALE=2",
            "XSIM_IOSURFACE_DIAG=1",
            "XSIM_CAPTURE_UI_DAEMON_LOGS=1",
        ] {
            assert!(argv.windows(2).any(|w| w == ["-e", kv]), "{kv}");
        }
        let mem = 3072_u64 * 1024 * 1024;
        assert!(
            argv.windows(2)
                .any(|w| w == ["--memory", &format!("{mem}b")])
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["--memory-swap", &format!("{mem}b")])
        );
        let res = format!("{}b", mem / 4 * 3);
        assert!(argv.windows(2).any(|w| w == ["--memory-reservation", &res]));
        env.insert("XSIM_CONTAINER_MEMORY_BYTES".to_owned(), "1024".to_owned());
        assert!(build(&env).unwrap_err().contains("below minimum"));
        env.insert("XSIM_CONTAINER_MEMORY_BYTES".to_owned(), "lots".to_owned());
        assert!(
            build(&env)
                .unwrap_err()
                .contains("XSIM_CONTAINER_MEMORY_BYTES")
        );
        drop(fs::remove_dir_all(docker_etc_fallback_dir(udid)));
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn detached_run_forwards_guest_ksm_only_when_requested() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-ksm-{}", now_nanos()));
        let udid = "44444444-5555-4666-8777-888888888890";
        let (paths, runtime, _) = make_synthetic_boot_inputs(&root, udid);
        let layout = device_layout(&paths, udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        for raw in [None, Some("0"), Some("1")] {
            let mut env = BTreeMap::from([("XSIM_HOST_TZ".to_owned(), "UTC".to_owned())]);
            if let Some(value) = raw {
                env.insert("XSIM_GUEST_KSM".into(), value.into());
            }
            let (_, argv) = build_detached_run_argv_with_options(
                &layout,
                &runtime,
                udid,
                "sim-test",
                &root.join("sock"),
                &layout.session_dir.join("in_container_boot.py"),
                ContainerEngine::Podman,
                &env,
                container_options(ContainerEngine::Podman, &env).unwrap(),
            )
            .unwrap();
            if raw == Some("1") {
                assert!(argv.windows(2).any(|w| w == ["-e", "XSIM_GUEST_KSM=1"]));
            } else {
                assert!(!argv.iter().any(|arg| arg.starts_with("XSIM_GUEST_KSM=")));
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detached_run_emits_cpu_overrides_in_millicores() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-cpus-{}", now_nanos()));
        let udid = "44444444-5555-4666-8777-888888888889";
        let (paths, runtime, _device) = make_synthetic_boot_inputs(&root, udid);
        let layout = device_layout(&paths, udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        let build = |raw: &str| {
            let env = BTreeMap::from([
                ("XSIM_CONTAINER_CPUS".to_owned(), raw.to_owned()),
                ("XSIM_HOST_TZ".to_owned(), "UTC".to_owned()),
            ]);
            build_detached_run_argv_with_options(
                &layout,
                &runtime,
                udid,
                "sim-test",
                &root.join("sock"),
                &layout.session_dir.join("in_container_boot.py"),
                ContainerEngine::Docker,
                &env,
                container_options(ContainerEngine::Docker, &env)?,
            )
        };
        for (raw, expected) in [
            ("10", "10.000"),
            ("4.5", "4.500"),
            ("0.25", "0.250"),
            ("0.100", "0.100"),
            (" 1.001 ", "1.001"),
            ("256", "256.000"),
        ] {
            let (_, argv) = build(raw).unwrap();
            assert!(argv.windows(2).any(|w| w == ["--cpus", expected]), "{raw}");
        }
        assert!(build("0.099").unwrap_err().contains("XSIM_CONTAINER_CPUS"));
        drop(fs::remove_dir_all(docker_etc_fallback_dir(udid)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn container_network_mode_parses_default_isolated_and_rejects_bad_values() {
        assert_eq!(
            resolve_container_network_mode(ContainerEngine::Podman, &BTreeMap::new(), true),
            Ok((ContainerNetworkMode::PastaIsolated, None))
        );
        assert_eq!(
            resolve_container_network_mode(ContainerEngine::Podman, &BTreeMap::new(), false),
            Ok((ContainerNetworkMode::EngineDefault, None))
        );
        let host_fallback = resolve_container_network_mode(
            ContainerEngine::Podman,
            &BTreeMap::from([("XSIM_CONTAINER_NETWORK".to_owned(), "host".to_owned())]),
            false,
        )
        .unwrap();
        assert_eq!(host_fallback.0, ContainerNetworkMode::EngineDefault);
        assert!(host_fallback.1.is_some());
        for (raw, expected) in [
            ("", ContainerNetworkMode::PastaIsolated),
            ("isolated", ContainerNetworkMode::PastaIsolated),
            ("default", ContainerNetworkMode::PastaIsolated),
            ("host", ContainerNetworkMode::PastaLoopback),
            (" HOST ", ContainerNetworkMode::PastaLoopback),
            ("pasta", ContainerNetworkMode::PastaLoopback),
            ("host-raw", ContainerNetworkMode::Host),
        ] {
            let env = BTreeMap::from([("XSIM_CONTAINER_NETWORK".to_owned(), raw.to_owned())]);
            assert_eq!(
                resolve_container_network_mode(ContainerEngine::Podman, &env, true),
                Ok((expected, None)),
                "{raw}"
            );
        }
        let bad_podman =
            BTreeMap::from([("XSIM_CONTAINER_NETWORK".to_owned(), "bridge".to_owned())]);
        assert!(
            resolve_container_network_mode(ContainerEngine::Podman, &bad_podman, true)
                .unwrap_err()
                .contains("XSIM_CONTAINER_NETWORK")
        );

        assert_eq!(
            resolve_container_network_mode(ContainerEngine::Docker, &BTreeMap::new(), true),
            Ok((ContainerNetworkMode::EngineDefault, None))
        );
        for (raw, expected) in [
            ("", ContainerNetworkMode::EngineDefault),
            ("isolated", ContainerNetworkMode::EngineDefault),
            ("default", ContainerNetworkMode::EngineDefault),
            ("host", ContainerNetworkMode::Host),
            (" HOST ", ContainerNetworkMode::Host),
            ("host-raw", ContainerNetworkMode::Host),
        ] {
            let env = BTreeMap::from([("XSIM_CONTAINER_NETWORK".to_owned(), raw.to_owned())]);
            assert_eq!(
                resolve_container_network_mode(ContainerEngine::Docker, &env, true),
                Ok((expected, None)),
                "docker {raw}"
            );
        }
        for bad in ["pasta", "bridge"] {
            let env = BTreeMap::from([("XSIM_CONTAINER_NETWORK".to_owned(), bad.to_owned())]);
            assert!(
                resolve_container_network_mode(ContainerEngine::Docker, &env, true)
                    .unwrap_err()
                    .contains("XSIM_CONTAINER_NETWORK"),
                "docker {bad}"
            );
        }
    }

    #[test]
    fn filter_non_loopback_resolv_conf_skips_host_loopback_stubs() {
        assert_eq!(
            filter_non_loopback_resolv_conf("nameserver 127.0.0.53\nsearch example.test\n"),
            None
        );
        assert_eq!(
            filter_non_loopback_resolv_conf(
                "nameserver 127.0.0.53\nnameserver 192.168.10.1\nsearch example.test\n"
            ),
            Some("nameserver 192.168.10.1\nsearch example.test\n".to_owned())
        );
    }

    #[test]
    fn prepare_docker_etc_overlay_writes_ro_bind_files_and_leaves_podman_alone() {
        let root = PathBuf::from(format!("/tmp/xsim-simctl-etc-{}", now_nanos()));
        let udid = "55555555-6666-4777-8888-999999999999";
        let (paths, runtime, _device) = make_synthetic_boot_inputs(&root, udid);
        let layout = device_layout(&paths, udid);
        let boot_script = layout.session_dir.join("in_container_boot.py");
        let sock_dir = root.join("sock");
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::create_dir_all(&sock_dir).unwrap();
        fs::write(&boot_script, "#!/usr/bin/env python3\n").unwrap();

        let isolated_env =
            BTreeMap::from([("XSIM_CONTAINER_NETWORK".to_owned(), "isolated".to_owned())]);
        let (_, podman_argv) = build_detached_run_argv_with_options(
            &layout,
            &runtime,
            udid,
            "sim-pod-etc",
            &sock_dir,
            &boot_script,
            ContainerEngine::Podman,
            &isolated_env,
            container_options(ContainerEngine::Podman, &isolated_env).unwrap(),
        )
        .unwrap();
        assert!(!podman_argv.iter().any(|arg| arg == "--network=host"));
        assert!(!podman_argv.iter().any(|arg| arg.contains("-T,auto")));
        assert!(
            !podman_argv
                .iter()
                .any(|arg| arg.contains(":/etc/hostname:ro"))
        );

        for uid in [1000, 1001] {
            let isolation = ContainerIsolationProfile::for_engine_with_uid(
                ContainerEngine::Docker,
                ContainerUidGid { uid, gid: 1000 },
            );
            let etc_dir =
                prepare_docker_etc_overlay(&sock_dir, &layout.session_dir, udid, &isolation)
                    .unwrap();
            let Some(etc_dir) = etc_dir else {
                assert_eq!(uid, 1000, "a user the image does not know needs an account");
                continue;
            };
            let passwd = fs::read_to_string(etc_dir.join("passwd")).unwrap_or_default();
            assert_eq!(
                passwd.contains("\nxsim:x:1001:1000:"),
                uid == 1001,
                "{passwd}"
            );
            for name in ["hostname", "hosts", "resolv.conf"] {
                let path = etc_dir.join(name);
                assert!(path.is_file(), "{}", path.display());
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o644
                );
            }
            drop(fs::remove_dir_all(&etc_dir));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cpu_override_rejects_invalid_or_out_of_range_counts() {
        assert_eq!(container_cpus_override(&BTreeMap::new()), Ok(None));
        for raw in [
            "",
            " ",
            "lots",
            "1e2",
            "-1",
            "+2",
            "4.",
            "1.2.3",
            "0.1234",
            "0",
            "0.099",
            "256.001",
            "257",
            "4294967.296",
            "4294968",
            "4294967296",
        ] {
            let env = BTreeMap::from([("XSIM_CONTAINER_CPUS".to_owned(), raw.to_owned())]);
            let error = container_cpus_override(&env).unwrap_err();
            assert!(error.contains("XSIM_CONTAINER_CPUS"), "{raw}");
        }
    }

    #[test]
    fn invalid_host_tz_override_is_never_forwarded() {
        let mut env = BTreeMap::new();
        env.insert("XSIM_HOST_TZ".to_owned(), "../../etc/passwd".to_owned());
        let zone = host_tz_from_env(&env);
        assert!(is_valid_timezone_name(&zone));
        assert_ne!(zone, "../../etc/passwd");
    }

    #[test]
    fn offline_install_stages_and_uninstall_clears_pending_boot_bundle() {
        let root = PathBuf::from(format!("/tmp/xsim-offline-pending-{}", now_nanos()));
        let data_dir = root.join("data");
        let app_dir = root.join("Sample.app");
        fs::create_dir_all(&app_dir).unwrap();
        let plist_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.stackflip.offline.sample</string>
<key>CFBundleExecutable</key><string>Sample</string>
</dict></plist>"#;
        fs::write(app_dir.join("Info.plist"), plist_xml).unwrap();
        fs::write(app_dir.join("Sample"), b"bin").unwrap();

        let bid = install_app(&data_dir, &app_dir, ContainerEngine::Podman).unwrap();
        assert_eq!(bid, "dev.stackflip.offline.sample");
        let pending = data_dir
            .join(PENDING_OFFLINE_INSTALLS_REL)
            .join(&bid)
            .join("Sample.app");
        assert!(pending.join("Info.plist").is_file());

        uninstall_app(None, &data_dir, &bid, ContainerEngine::Podman).unwrap();
        assert!(!pending.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stage_bundle_normalizes_restrictive_permissions_and_records_spawn_faults() {
        let root = PathBuf::from(format!("/tmp/xsim-stage-perm-{}", now_nanos()));
        let data_dir = root.join("data");
        let app_dir = root.join("Locked.app");
        let logs_dir = root.join("logs");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&logs_dir).unwrap();
        fs::write(app_dir.join("Info.plist"), b"<plist/>").unwrap();
        fs::write(app_dir.join("Locked"), b"bin").unwrap();
        fs::set_permissions(
            app_dir.join("Info.plist"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        fs::set_permissions(app_dir.join("Locked"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&app_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let (stage_dir, _) =
            stage_bundle_for_appctl(&data_dir, &app_dir, ContainerEngine::Docker).unwrap();
        let staged_app = stage_dir.join("Locked.app");
        assert_eq!(
            fs::metadata(&stage_dir).unwrap().permissions().mode() & 0o777,
            0o777
        );
        assert_eq!(
            fs::metadata(staged_app.join("Info.plist"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(staged_app.join("Locked"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        record_spawn_fault_if_any(&logs_dir, "/tmp/test", 134, "signal=6", "", "aborted");
        record_spawn_fault_if_any(
            &logs_dir,
            "/tmp/sigexc",
            0,
            "",
            "XSIM_SIGEXC_FAULT pid=21324 sig=6",
            "",
        );
        let fault = fs::read_to_string(logs_dir.join("spawn-faults.log")).unwrap();
        assert!(fault.contains("exit=134"));
        assert!(fault.contains("signal=6"));
        assert!(fault.contains("XSIM_SIGEXC_FAULT pid=21324 sig=6"));

        fs::set_permissions(&app_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn crash_record_is_the_last_one_of_the_program_that_a_signal_ended() {
        let log = PathBuf::from(format!("/tmp/xsim-crash-record-{}.log", now_nanos()));
        let ended = |status: i32| {
            format!(
                "launch_sim_spawn result=0 actual_child_pid=5586\nlaunch_sim_waitpid result=0 actual_child_pid=5586 wait_status={status}\n"
            )
        };
        assert_eq!(crash_record(&log, &ended(11)), None);
        fs::write(
            &log,
            "XSIM_FATAL_SIGNAL pid=90(5586) tid=90(5586) bsd=5 map=old\n\
             XSIM_FATAL_SIGNAL pid=91(5586) tid=92(5587) bsd=11 map=mldr+0x10\n\
             XSIM_FATAL_SIGNAL pid=93(6000) tid=93(5586) bsd=11 map=other\n\
             Unimplemented syscall (5586) tid=1\n",
        )
        .unwrap();
        assert_eq!(
            crash_record(&log, &ended(11)).as_deref(),
            Some("XSIM_FATAL_SIGNAL pid=91(5586) tid=92(5587) bsd=11 map=mldr+0x10")
        );
        for quiet in [
            ended(0),
            ended(256),
            String::new(),
            "wait_status=11".to_owned(),
        ] {
            assert_eq!(crash_record(&log, &quiet), None, "{quiet}");
        }
        fs::remove_file(&log).unwrap();
    }

    #[test]
    fn deleted_device_cannot_be_recreated_by_a_stale_boot_selection() {
        let root = PathBuf::from(format!("/tmp/xsim-boot-delete-{}", now_nanos()));
        let (paths, rt, dev) = make_synthetic_boot_inputs(&root, "DELETED");
        let ctx = crate::execute::SimctlContext {
            paths,
            engine: ContainerEngine::Docker,
            env_vars: BTreeMap::new(),
            stdin_bytes: None,
        };
        let cmd = crate::SimctlCommand::Delete {
            target: crate::DeleteTarget::All,
        };
        assert_eq!(crate::execute::execute_simctl(&cmd, &ctx).exit_code, 0);
        let err = crate::preset::boot(&ctx, &rt, &dev, false).unwrap_err();
        assert!(err.contains("deleted"), "{err}");
        assert!(!device_layout(&ctx.paths, &dev.udid).device_dir.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn preset_boot_validates_timezone_and_releases_guard_on_error() {
        let root = PathBuf::from(format!("/tmp/xsim-boot-lock-{}", now_nanos()));
        let udid = "22222222-3333-4444-8555-777777777777";
        let (paths, runtime, device) = make_synthetic_boot_inputs(&root, udid);
        let mut ctx = crate::execute::SimctlContext {
            paths: paths.clone(),
            engine: ContainerEngine::Podman,
            env_vars: synthetic_boot_env(),
            stdin_bytes: None,
        };
        let layout = device_layout(&paths, udid);
        fs::create_dir_all(&layout.device_dir).unwrap();
        let path = layout.device_dir.join(crate::preset::CONFIG);
        for (cfg, expected) in [
            ("{", "parse preset"),
            (r#"{"timezone":"../etc/passwd"}"#, "invalid preset timezone"),
        ] {
            fs::write(&path, cfg).unwrap();
            let err = crate::preset::boot(&ctx, &runtime, &device, false).unwrap_err();
            assert!(err.contains(expected), "{err}");
            File::open(&layout.device_dir).unwrap().lock().unwrap();
        }
        ctx.env_vars.insert("XSIM_HOST_TZ".into(), "UTC".into());
        let err = crate::preset::boot(&ctx, &runtime, &device, false).unwrap_err();
        assert!(err.contains("iokit-power-bridge"), "{err}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn bounded_commands_reap_hung_subprocesses_and_keep_output() {
        let start = Instant::now();
        let err = bounded_output(
            Command::new("sh").args(["-c", "echo marker; sleep 30 & wait"]),
            Duration::from_millis(250),
        )
        .unwrap_err();
        assert!(err.contains("timed out") && err.contains("marker"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn fallback_copy_keeps_relative_and_dangling_symlinks() {
        let root = PathBuf::from(format!("/tmp/xsim-copy-{}", now_nanos()));
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("Versions/A")).unwrap();
        for (name, target) in [("Current", "Versions/A"), ("Missing", "Versions/B")] {
            std::os::unix::fs::symlink(target, src.join(name)).unwrap();
        }
        crate::template::copy_dir_recursive(&src, &dst).unwrap();
        assert_eq!(
            fs::read_link(dst.join("Current")).unwrap(),
            Path::new("Versions/A")
        );
        assert_eq!(
            fs::read_link(dst.join("Missing")).unwrap(),
            Path::new("Versions/B")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn format_boot_timing_summary_handles_phases_and_missing_file() {
        let root = PathBuf::from(format!("/tmp/xsim-boot-timing-{}", now_nanos()));
        fs::create_dir_all(&root).unwrap();
        let phases = root.join("boot-phases.json");
        let missing = format_boot_timing_summary(&phases, Duration::from_millis(12_340));
        assert_eq!(missing, "  [boot] Phases: first frame in 12.3s");

        fs::write(
            &phases,
            r#"{"phases_ms":{"prepare_stage_ms":850.0,"host_services_ms":1120.0,"first_frame_ms":9400.0}}"#,
        )
        .unwrap();
        let full = format_boot_timing_summary(&phases, Duration::from_millis(9_800));
        assert_eq!(
            full,
            "  [boot] Phases: first frame in 9.8s (prepare=0.8s, services=1.1s, first_frame=9.4s)"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn install_stage_and_uninstall_refuse_symlinked_device_directories() {
        let root = PathBuf::from(format!("/tmp/xsim-symlink-guard-{}", now_nanos()));
        let data_dir = root.join("data");
        let outside = root.join("outside");
        let app_dir = root.join("Demo.app");
        fs::create_dir_all(data_dir.join("Containers/Bundle")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(
            app_dir.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.stackflip.demo</string>
<key>CFBundleExecutable</key><string>Demo</string>
</dict></plist>"#,
        )
        .unwrap();

        std::os::unix::fs::symlink(&outside, data_dir.join("Containers/Bundle/Application"))
            .unwrap();
        std::os::unix::fs::symlink(&outside, data_dir.join("tmp")).unwrap();

        let install_err = install_app(&data_dir, &app_dir, ContainerEngine::Docker).unwrap_err();
        assert!(install_err.contains("symlink"), "{install_err}");
        let stage_err =
            stage_bundle_for_appctl(&data_dir, &app_dir, ContainerEngine::Docker).unwrap_err();
        assert!(stage_err.contains("symlink"), "{stage_err}");
        let uninstall_err = uninstall_app(
            None,
            &data_dir,
            "dev.stackflip.demo",
            ContainerEngine::Docker,
        )
        .unwrap_err();
        assert!(uninstall_err.contains("symlink"), "{uninstall_err}");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn allow_host_ports_env_validates_and_bridges_only_isolated_networks() {
        assert_eq!(
            parse_allow_host_ports_env(&BTreeMap::from([(
                "XSIM_ALLOW_HOST_PORTS".to_owned(),
                "8081, 3000 8081".to_owned()
            )])),
            Ok(vec![3000, 8081])
        );
        for bad in ["0", "70000", "metro"] {
            let env = BTreeMap::from([("XSIM_ALLOW_HOST_PORTS".to_owned(), bad.to_owned())]);
            assert!(parse_allow_host_ports_env(&env).is_err(), "{bad}");
        }
        assert!(host_ports_need_socket_bridge(
            ContainerNetworkMode::PastaIsolated
        ));
        assert!(host_ports_need_socket_bridge(
            ContainerNetworkMode::EngineDefault
        ));
        assert!(!host_ports_need_socket_bridge(
            ContainerNetworkMode::PastaLoopback
        ));
        assert!(!host_ports_need_socket_bridge(ContainerNetworkMode::Host));
    }

    #[test]
    fn container_gets_allowed_ports_only_on_isolated_networks() {
        let root = PathBuf::from(format!("/tmp/xsim-allow-ports-{}", now_nanos()));
        let udid = "66666666-7777-4888-9999-aaaaaaaaaaaa";
        let (paths, runtime, _device) = make_synthetic_boot_inputs(&root, udid);
        let layout = device_layout(&paths, udid);
        let boot_script = layout.session_dir.join("in_container_boot.py");
        let sock_dir = root.join("sock");
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::create_dir_all(&sock_dir).unwrap();
        fs::write(&boot_script, "#!/usr/bin/env python3\n").unwrap();

        let build = |env: &BTreeMap<String, String>, network: Option<ContainerNetworkMode>| {
            let mut options = container_options(ContainerEngine::Docker, env).unwrap();
            if let Some(network) = network {
                options.isolation.network = network;
            }
            build_detached_run_argv_with_options(
                &layout,
                &runtime,
                udid,
                "sim-ports",
                &sock_dir,
                &boot_script,
                ContainerEngine::Docker,
                env,
                options,
            )
            .unwrap()
            .1
        };
        let ports = BTreeMap::from([("XSIM_ALLOW_HOST_PORTS".to_owned(), "8081,3000".to_owned())]);
        let pasta_argv = build(&ports, Some(ContainerNetworkMode::PastaIsolated));
        assert!(pasta_argv.contains(&"XSIM_HAS_HOST_ADDRESS=1".to_owned()));
        let iso_argv = build(&ports, None);
        assert!(
            iso_argv
                .windows(2)
                .any(|w| w == ["-e", "XSIM_ALLOW_HOST_PORTS=3000,8081"])
        );
        assert!(!iso_argv.contains(&"--network=host".to_owned()));
        assert!(!iso_argv.contains(&"XSIM_HAS_HOST_ADDRESS=1".to_owned()));

        let host_argv = build(
            &BTreeMap::from([
                ("XSIM_CONTAINER_NETWORK".to_owned(), "host".to_owned()),
                ("XSIM_ALLOW_HOST_PORTS".to_owned(), "8081".to_owned()),
            ]),
            None,
        );
        assert!(host_argv.contains(&"--network=host".to_owned()));
        assert!(
            !host_argv
                .iter()
                .any(|a| a.starts_with("XSIM_ALLOW_HOST_PORTS="))
        );
        drop(fs::remove_dir_all(docker_etc_fallback_dir(udid)));
        fs::remove_dir_all(root).unwrap();
    }
}
