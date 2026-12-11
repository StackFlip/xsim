//! Live container/daemon session lifecycle (`boot`, `shutdown`, `bootstatus`, `screenshot`, `spawn`, `launch`, `install`).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use xsim_core::env::XsimPaths;
use xsim_core::oci_pin::OciImagePin;
use xsim_runtime::{
    CONTAINER_SESSION_MOUNT, ContainerEngine, DiscoveredRuntime, EMBEDDED_IN_CONTAINER_BOOT_PY,
    PreparedSessionLaunch, SpawnEnv, build_exec_spawn_argv_with_env,
};

use crate::store::{
    AppBundleInfo, DeviceLayout, SessionRecord, StoredDevice, device_layout,
    generate_uuid_v4_upper, read_bundle_plist, save_session_record,
};

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_BOOT_TIMEOUT_SECS: u64 = 180;
const PNG_MAGIC: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const MAX_HTTP_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const PINNED_OCI_TOML: &str = include_str!("../../../pins/oci.toml");
const DEFAULT_LOCAL_OCI_TAG: &str = "localhost/xsim-runtime:wave6.28";
const SOCK_FILES: [&str; 8] = [
    "display.sock",
    "input.sock",
    "audio.sock",
    "frames.shm",
    "gpud.sock",
    "power.sock",
    "serve.sock",
    "mdns.sock",
];

/// Health JSON subset returned by `GET /health` on `serve.sock`.
#[derive(Debug, Clone, Deserialize)]
pub struct ServeHealth {
    pub ok: bool,
    pub frames_received: u64,
    pub input_connected: bool,
}

/// Send HTTP `GET` over an `AF_UNIX` socket and return `(status_code, body)`.
///
/// # Errors
/// Returns an error string on socket I/O errors or malformed HTTP responses.
pub fn unix_http_get(sock_path: &Path, path: &str) -> Result<(u16, Vec<u8>), String> {
    unix_http_request(sock_path, "GET", path, &[])
}

/// Send HTTP `POST` over an `AF_UNIX` socket and return `(status_code, body)`.
///
/// # Errors
/// Returns an error string on socket I/O errors or malformed HTTP responses.
pub fn unix_http_post(sock_path: &Path, path: &str, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
    unix_http_request(sock_path, "POST", path, body)
}

fn unix_http_request(
    sock_path: &Path,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(u16, Vec<u8>), String> {
    let mut stream = UnixStream::connect(sock_path)
        .map_err(|e| format!("connect `{}` failed: {e}", sock_path.display()))?;
    stream
        .set_read_timeout(Some(HTTP_TIMEOUT))
        .map_err(|e| format!("set_read_timeout failed: {e}"))?;
    stream
        .set_write_timeout(Some(HTTP_TIMEOUT))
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
    let mut limited = stream.take(u64::try_from(MAX_HTTP_RESPONSE_BYTES).unwrap_or(u64::MAX));
    limited
        .read_to_end(&mut raw)
        .map_err(|e| format!("read HTTP response failed: {e}"))?;
    let Some(split_pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("malformed HTTP response: missing header terminator".to_owned());
    };
    let head_bytes = raw.get(..split_pos).unwrap_or_default();
    let resp_body = raw.get(split_pos + 4..).unwrap_or_default().to_vec();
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
    Ok((code, resp_body))
}

/// Probe `serve.sock` `GET /health`.
#[must_use]
pub fn probe_serve_health(sock_path: &Path) -> Option<ServeHealth> {
    let (code, body) = unix_http_get(sock_path, "/health").ok()?;
    if code != 200 {
        return None;
    }
    serde_json::from_slice::<ServeHealth>(&body).ok()
}

/// Liveness and power state of a simulator container session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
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
    let Some(health) = probe_serve_health(&record.socket_dir.join("serve.sock")) else {
        return Some((SessionState::Dead, false));
    };
    if !health.ok {
        return Some((SessionState::Dead, false));
    }
    (proc_alive == Some(true)).then(|| (inspect_live_freeze_state(record), health.input_connected))
}

/// Inspect the persisted container and host `xsim-serve` liveness and freeze state.
#[must_use]
pub fn inspect_session_state(record: &SessionRecord) -> SessionState {
    if !probe_serve_health(&record.socket_dir.join("serve.sock")).is_some_and(|h| h.ok) {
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
        Some((false, false)) | None => SessionState::Dead,
    }
}

/// Query OCI engine whether `container_name` is currently running.
#[must_use]
pub fn container_is_running(engine: &str, container_name: &str) -> bool {
    inspect_container_running_paused(engine, container_name).is_some_and(|(running, _)| running)
}

fn inspect_container_running_paused(engine: &str, container_name: &str) -> Option<(bool, bool)> {
    let out = Command::new(engine)
        .args([
            "inspect",
            "-f",
            "{{.State.Running}}|{{.State.Paused}}",
            container_name,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (run_tok, pause_tok) = text.trim().split_once('|')?;
    Some((
        run_tok.trim().eq_ignore_ascii_case("true"),
        pause_tok.trim().eq_ignore_ascii_case("true"),
    ))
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
    let out = Command::new(engine)
        .args(["inspect", "-f", "{{.State.Pid}}", container_name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|&pid| pid > 0)
}

fn run_engine_pause_op(engine: &str, op: &str, container_name: &str) -> Result<(), String> {
    let out = Command::new(engine)
        .args([op, container_name])
        .output()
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
    let hex: String = udid
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    format!("sim-{}", hex.to_ascii_lowercase())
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

struct SpawnedDaemons {
    container_name: String,
    power_pid: u32,
    gpud_pid: u32,
    serve_pid: u32,
    socket_dir: PathBuf,
    engine: String,
}

impl SpawnedDaemons {
    fn teardown_all(&self) {
        // Stop/remove the container before tearing down xsim-serve so backboardd
        // never sees frame.sock close while still alive ("Framebuffer Server Died").
        run_status_best_effort(Command::new(&self.engine).args(["rm", "-f", &self.container_name]));
        shutdown_http_best_effort(&self.socket_dir.join("serve.sock"));
        terminate_pid_if_owned(self.serve_pid);
        terminate_pid_if_owned(self.gpud_pid);
        terminate_pid_if_owned(self.power_pid);
        for sock_name in SOCK_FILES {
            drop(fs::remove_file(self.socket_dir.join(sock_name)));
        }
    }
}

/// Boot a simulator device via detached OCI container and host `iokit-power-bridge`/`xsim-gpud`/`xsim-serve`.
///
/// # Errors
/// Returns an error string on binary resolution failure, container startup error, or timeout.
pub fn boot_device(
    paths: &XsimPaths,
    runtime: &DiscoveredRuntime,
    device: &StoredDevice,
    engine: ContainerEngine,
    fresh: bool,
    env_vars: &BTreeMap<String, String>,
) -> Result<SessionRecord, String> {
    let layout = device_layout(paths, &device.udid);
    prepare_boot_dirs(&layout, fresh, engine)?;
    drop(fs::remove_file(layout.session_dir.join("home-ready")));
    let boot_script = layout.session_dir.join("in_container_boot.py");
    fs::write(&boot_script, EMBEDDED_IN_CONTAINER_BOOT_PY)
        .map_err(|e| format!("write `{}` failed: {e}", boot_script.display()))?;
    fs::set_permissions(&boot_script, fs::Permissions::from_mode(0o644))
        .map_err(|e| format!("chmod `{}` failed: {e}", boot_script.display()))?;

    let socket_dir = resolve_socket_dir(paths, env_vars, &device.udid);
    prepare_socket_dir(&socket_dir)?;

    let session_id = format!("simctl-{}", short_udid_slug(&device.udid));
    let container_name = format!("xsim-{session_id}");
    let (prog, argv) = build_detached_run_argv(
        &layout,
        runtime,
        &device.udid,
        &session_id,
        &socket_dir,
        &boot_script,
        engine,
        env_vars,
    )?;

    let daemons = start_daemons_and_launch_container(
        paths,
        &layout,
        runtime,
        &device.udid,
        &socket_dir,
        &container_name,
        engine,
        env_vars,
        prog,
        &argv,
    )?;
    match wait_launched_container_and_record(paths, &layout, device, &daemons, engine, env_vars) {
        Ok(record) => {
            save_session_record(paths, &record)?;
            Ok(record)
        }
        Err(err) => {
            daemons.teardown_all();
            drop(fs::remove_file(&layout.session_json));
            Err(err)
        }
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
            if engine == ContainerEngine::Podman {
                run_status_best_effort(
                    Command::new("podman")
                        .args(["unshare", "rm", "-rf"])
                        .arg(path),
                );
            } else if engine == ContainerEngine::Docker {
                let local_tag = OciImagePin::parse_toml(PINNED_OCI_TOML)
                    .map_or_else(|_| DEFAULT_LOCAL_OCI_TAG.to_owned(), |pin| pin.local_tag);
                let clean_bind = format!("{}:/xsim-clean:rw", path.display());
                run_status_best_effort(Command::new("docker").args([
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
                ]));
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

/// Resolve display refresh rate in hundredths of Hz (`3000..=12000`), defaulting to `6000`.
fn refresh_centihz_from_env(env_vars: &BTreeMap<String, String>) -> u32 {
    env_vars
        .get("XSIM_REFRESH_CENTIHZ")
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&hz| (3000..=12000).contains(&hz))
        .unwrap_or(6000)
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
            "boot-phases.json",
        ] {
            let p = layout.session_dir.join(sub);
            if p.is_dir() {
                remove_dir_tree(&p, engine)?;
            } else {
                drop(fs::remove_file(&p));
            }
        }
    }
    for dir in [
        &layout.data_dir,
        &layout.logs_dir,
        &layout.host_logs_dir,
        &layout.gpud_cache_dir,
    ] {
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
    power_res: &Result<u32, String>,
    gpud_res: &Result<u32, String>,
    serve_res: &Result<u32, String>,
    engine: ContainerEngine,
    container_name: &str,
) {
    if let Ok(pid) = *serve_res {
        terminate_pid_if_owned(pid);
    }
    if let Ok(pid) = *gpud_res {
        terminate_pid_if_owned(pid);
    }
    if let Ok(pid) = *power_res {
        terminate_pid_if_owned(pid);
    }
    run_status_best_effort(Command::new(engine.binary_name()).args(["rm", "-f", container_name]));
}

#[expect(
    clippy::too_many_arguments,
    reason = "spawns host power/gpud/serve daemons and overlaps podman run with gpud Vulkan init"
)]
fn start_daemons_and_launch_container(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    runtime: &DiscoveredRuntime,
    udid: &str,
    socket_dir: &Path,
    container_name: &str,
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
    prog: &'static str,
    argv: &[String],
) -> Result<SpawnedDaemons, String> {
    let (p_res, g_res, s_res, run_res) = thread::scope(|s| {
        let rm_h = s.spawn(|| {
            run_status_best_effort(Command::new(engine.binary_name()).args([
                "rm",
                "-f",
                container_name,
            ]));
        });
        let p =
            s.spawn(|| start_power_daemon(layout, runtime, socket_dir, container_name, env_vars));
        let g = s.spawn(|| start_gpud_daemon(layout, socket_dir, env_vars));
        let sv = s.spawn(|| start_serve_daemon(paths, layout, udid, engine, socket_dir, env_vars));
        drop(rm_h.join());
        let p_res = p
            .join()
            .unwrap_or_else(|_| Err("power daemon spawn panicked".to_owned()));
        let s_res = sv
            .join()
            .unwrap_or_else(|_| Err("serve daemon spawn panicked".to_owned()));
        let run_res = if p_res.is_ok() && s_res.is_ok() {
            Command::new(prog)
                .args(argv)
                .output()
                .map_err(|e| format!("spawn `{prog}` failed: {e}"))
        } else {
            Err("skipped container launch after host daemon failure".to_owned())
        };
        let g_res = g
            .join()
            .unwrap_or_else(|_| Err("gpud daemon spawn panicked".to_owned()));
        (p_res, g_res, s_res, run_res)
    });

    if let (Ok(power_pid), Ok(gpud_pid), Ok(serve_pid), Ok(out)) =
        (&p_res, &g_res, &s_res, &run_res)
        && out.status.success()
    {
        return Ok(SpawnedDaemons {
            container_name: container_name.to_owned(),
            power_pid: *power_pid,
            gpud_pid: *gpud_pid,
            serve_pid: *serve_pid,
            socket_dir: socket_dir.to_path_buf(),
            engine: engine.as_str().to_owned(),
        });
    }
    cleanup_partial_daemons(&p_res, &g_res, &s_res, engine, container_name);
    p_res.and(g_res).and(s_res)?;
    let out = run_res?;
    let stderr = String::from_utf8_lossy(&out.stderr);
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
    let mut child = Command::new(&power_bin)
        .args([
            "--socket",
            &power_sock.display().to_string(),
            "--log",
            &power_log.display().to_string(),
            "--owner",
            &owner,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn `{}` failed: {e}", power_bin.display()))?;
    let pid = child.id();
    if let Err(err) = wait_for_daemon_file(
        &mut child,
        &power_sock,
        Duration::from_secs(5),
        "power.sock",
    ) {
        terminate_pid_if_owned(pid);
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

fn start_gpud_daemon(
    layout: &DeviceLayout,
    socket_dir: &Path,
    env_vars: &BTreeMap<String, String>,
) -> Result<u32, String> {
    fs::create_dir_all(&layout.gpud_cache_dir).map_err(|e| {
        format!(
            "create_dir_all `{}` failed: {e}",
            layout.gpud_cache_dir.display()
        )
    })?;
    let gpud_bin = resolve_host_bin(env_vars, "XSIM_GPUD_BIN", "xsim-gpud");
    let gpud_log_path = layout.host_logs_dir.join("gpud.log");
    drop(fs::remove_file(&gpud_log_path));
    let gpud_log =
        File::create(&gpud_log_path).map_err(|e| format!("create gpud.log failed: {e}"))?;
    let gpud_err = gpud_log
        .try_clone()
        .map_err(|e| format!("clone gpud.log fd failed: {e}"))?;
    let gpud_sock = socket_dir.join("gpud.sock");
    let shm_path = socket_dir.join("frames.shm");
    let display_sock = socket_dir.join("display.sock");
    let backend = env_vars
        .get("XSIM_GPU_BACKEND")
        .map_or("auto", |v| v.trim());
    let mut args = vec![
        "--socket".to_owned(),
        gpud_sock.display().to_string(),
        "--cache-dir".to_owned(),
        layout.gpud_cache_dir.display().to_string(),
        "--shm-path".to_owned(),
        shm_path.display().to_string(),
        "--display-socket".to_owned(),
        display_sock.display().to_string(),
        "--backend".to_owned(),
        backend.to_owned(),
    ];
    if !debug_logs_enabled(env_vars) {
        args.push("--quiet".to_owned());
    }
    let mut cmd = Command::new(&gpud_bin);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(gpud_log)
        .stderr(gpud_err);
    if frame_trace_enabled(env_vars) {
        cmd.env("XSIM_FRAME_TRACE", "1");
    } else {
        cmd.env_remove("XSIM_FRAME_TRACE");
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn `{}` failed: {e}", gpud_bin.display()))?;
    let pid = child.id();
    if let Err(err) = wait_for_gpud_ready(
        &mut child,
        &gpud_sock,
        &gpud_log_path,
        Duration::from_secs(15),
    ) {
        terminate_pid_if_owned(pid);
        drop(child.wait());
        return Err(err);
    }
    Ok(pid)
}

fn resolve_simctl_control_bin() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && exe.file_stem().and_then(|s| s.to_str()) == Some("xsim")
    {
        return exe;
    }
    PathBuf::from("xsim")
}

fn start_serve_daemon(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    udid: &str,
    engine: ContainerEngine,
    socket_dir: &Path,
    env_vars: &BTreeMap<String, String>,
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
        "--audio-socket".to_owned(),
        socket_dir.join("audio.sock").display().to_string(),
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
    if !debug_logs_enabled(env_vars) {
        args.push("--quiet".to_owned());
    }
    if frame_trace_enabled(env_vars) {
        args.push("--frame-trace".to_owned());
    }
    let mut child = Command::new(&serve_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(serve_log)
        .stderr(serve_err)
        .spawn()
        .map_err(|e| format!("spawn `{}` failed: {e}", serve_bin.display()))?;
    let pid = child.id();
    if let Err(err) = wait_for_serve_ready(
        &mut child,
        &serve_sock,
        &serve_log_path,
        Duration::from_secs(10),
    ) {
        terminate_pid_if_owned(pid);
        drop(child.wait());
        return Err(err);
    }
    Ok(pid)
}

#[expect(
    clippy::too_many_arguments,
    reason = "detached OCI boot command construction"
)]
fn build_detached_run_argv(
    layout: &DeviceLayout,
    runtime: &DiscoveredRuntime,
    udid: &str,
    session_id: &str,
    socket_dir: &Path,
    boot_script: &Path,
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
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
    if let Some(image_override) = env_vars.get("XSIM_OCI_IMAGE")
        && !image_override.trim().is_empty()
    {
        image_override.trim().clone_into(&mut manifest.image);
    }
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
        refresh_centihz: refresh_centihz_from_env(env_vars),
        boot_profile,
        frame_trace: frame_trace_enabled(env_vars),
    };
    launch
        .to_detached_run_argv()
        .map_err(|e| format!("container spec error: {e}"))
}

fn wait_launched_container_and_record(
    paths: &XsimPaths,
    layout: &DeviceLayout,
    device: &StoredDevice,
    daemons: &SpawnedDaemons,
    engine: ContainerEngine,
    env_vars: &BTreeMap<String, String>,
) -> Result<SessionRecord, String> {
    let timeout_secs = env_vars
        .get("XSIM_BOOT_TIMEOUT_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_BOOT_TIMEOUT_SECS);
    let serve_starttime = read_proc_starttime(daemons.serve_pid);
    let container_pid = inspect_container_init_pid(engine.binary_name(), &daemons.container_name);
    let container_starttime = container_pid.and_then(read_proc_starttime);
    let cgroup_freeze_path = container_pid.and_then(discover_cgroup_freeze_path);
    let temp_rec = SessionRecord {
        udid: device.udid.clone(),
        engine: engine.as_str().to_owned(),
        container_name: daemons.container_name.clone(),
        gpud_pid: Some(daemons.gpud_pid),
        serve_pid: Some(daemons.serve_pid),
        serve_starttime,
        power_pid: Some(daemons.power_pid),
        container_pid,
        container_starttime,
        cgroup_freeze_path,
        standby: false,
        socket_dir: daemons.socket_dir.clone(),
        session_dir: layout.session_dir.clone(),
    };
    save_session_record(paths, &temp_rec)?;
    wait_for_boot_ready(&temp_rec, Duration::from_secs(timeout_secs))?;
    Ok(temp_rec)
}

/// Poll `serve.sock` `/health` until the simulator emits at least one frame and connects Indigo input.
///
/// # Errors
/// Returns an error string if the container exits before ready or timeout expires.
pub fn wait_for_boot_ready(record: &SessionRecord, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let serve_sock = record.socket_dir.join("serve.sock");
    let mut last_liveness_check = Instant::now();
    loop {
        if let Some(health) = probe_serve_health(&serve_sock)
            && health.ok
            && health.frames_received >= 1
            && health.input_connected
        {
            return Ok(());
        }
        let now = Instant::now();
        if now.duration_since(last_liveness_check) >= Duration::from_secs(1) {
            last_liveness_check = now;
            let alive = fast_proc_alive(record)
                .unwrap_or_else(|| container_is_running(&record.engine, &record.container_name));
            if !alive {
                let tail = read_container_logs_tail(&record.engine, &record.container_name);
                return Err(format!(
                    "container `{}` stopped before simulator readiness: {tail}",
                    record.container_name
                ));
            }
        }
        if now >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err(format!(
        "timed out after {}s waiting for simulator readiness",
        timeout.as_secs()
    ))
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

/// Resume a standby simulator via direct cgroup v2 thaw without redundant health polling.
///
/// # Errors
/// Returns an error string when cgroup thaw or `session.json` persistence fails.
pub fn resume_device_fast(
    paths: &XsimPaths,
    record: &SessionRecord,
    freeze_path: &Path,
) -> Result<SessionRecord, String> {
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
    let Ok(out) = Command::new(engine)
        .args(["logs", "--tail", "30", container_name])
        .output()
    else {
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
/// Returns an error string when state file cleanup fails.
pub fn shutdown_device(paths: &XsimPaths, record: &SessionRecord) -> Result<(), String> {
    thaw_before_shutdown(record);
    // Stop and remove the container before closing xsim-serve / frame.sock so
    // backboardd does not observe an abrupt SimFramebuffer server disconnect.
    run_status_best_effort(Command::new(&record.engine).args([
        "stop",
        "-t",
        "3",
        &record.container_name,
    ]));
    run_status_best_effort(Command::new(&record.engine).args(["rm", "-f", &record.container_name]));

    let serve_sock = record.socket_dir.join("serve.sock");
    shutdown_http_best_effort(&serve_sock);
    thread::sleep(Duration::from_millis(150));

    for pid in [record.serve_pid, record.gpud_pid, record.power_pid]
        .into_iter()
        .flatten()
    {
        terminate_pid_if_owned(pid);
    }
    for sock_name in SOCK_FILES {
        drop(fs::remove_file(record.socket_dir.join(sock_name)));
    }
    drop(fs::remove_dir(&record.socket_dir));
    drop(fs::remove_file(record.session_dir.join("spawn-env.json")));
    let session_json = device_layout(paths, &record.udid).session_json;
    if session_json.is_file() {
        fs::remove_file(&session_json)
            .map_err(|e| format!("remove `{}` failed: {e}", session_json.display()))?;
    }
    Ok(())
}

/// Capture live PNG framebuffer from `serve.sock` (`"-"` returns raw PNG bytes for stdout).
///
/// # Errors
/// Returns an error string when `GET /screenshot.png` fails, returns non-PNG bytes, or write fails.
pub fn screenshot_device(sock_path: &Path, output_path: &Path) -> Result<Option<Vec<u8>>, String> {
    let (code, body) = unix_http_get(sock_path, "/screenshot.png")?;
    if code != 200 {
        let msg = String::from_utf8_lossy(&body);
        return Err(format!("screenshot HTTP {code}: {msg}"));
    }
    if body.get(..PNG_MAGIC.len()) != Some(&PNG_MAGIC) {
        return Err("invalid PNG header returned from /screenshot.png".to_owned());
    }
    if output_path == Path::new("-") {
        return Ok(Some(body));
    }
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all `{}` failed: {e}", parent.display()))?;
    }
    let tmp = output_path.with_extension(format!("png.tmp.{}", process::id()));
    fs::write(&tmp, &body).map_err(|e| format!("write `{}` failed: {e}", tmp.display()))?;
    fs::rename(&tmp, output_path)
        .map_err(|e| format!("rename `{}` failed: {e}", output_path.display()))?;
    Ok(None)
}

/// Video capture summary returned by [`record_video_device`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordVideoStats {
    pub frames_written: u64,
    pub bytes_written: u64,
}

const XSF0_MAGIC: [u8; 4] = *b"XSF0";
const XSF0_HEADER_LEN: usize = 25;
const XSF0_CODEC_AVCC_H264: u8 = 1;
const MAX_RECORD_FRAME_BYTES: usize = 16 * 1024 * 1024;
const RECORD_READ_TICK: Duration = Duration::from_millis(250);
const DEFAULT_UNBOUNDED_RECORD_SECS: u64 = 3600;

/// Convert `4`-byte big-endian length-prefixed `AVCC` `H.264` NAL units into Annex B (`00 00 00 01`) bytes.
///
/// # Errors
/// Returns an error string when `avcc` is empty, truncated, has zero-length NALUs, or contains no units.
pub fn avcc_to_annexb(avcc: &[u8]) -> Result<Vec<u8>, String> {
    if avcc.is_empty() {
        return Err("AVCC payload is empty".to_owned());
    }
    let mut out = Vec::with_capacity(avcc.len().saturating_add(16));
    let mut offset = 0_usize;
    while offset < avcc.len() {
        let Some(len_slice) = avcc.get(offset..offset.saturating_add(4)) else {
            return Err("truncated AVCC NALU length prefix".to_owned());
        };
        let len_arr: [u8; 4] = len_slice
            .try_into()
            .map_err(|_| "AVCC length slice mismatch".to_owned())?;
        let nal_len = usize::try_from(u32::from_be_bytes(len_arr))
            .map_err(|_| "AVCC NALU length exceeds usize".to_owned())?;
        if nal_len == 0 {
            return Err("AVCC NALU length must be non-zero".to_owned());
        }
        let nal_start = offset.saturating_add(4);
        let nal_end = nal_start
            .checked_add(nal_len)
            .ok_or_else(|| "AVCC NALU length overflow".to_owned())?;
        let Some(nal) = avcc.get(nal_start..nal_end) else {
            return Err(format!(
                "truncated AVCC NALU payload (need {nal_len} bytes at offset {nal_start})"
            ));
        };
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        offset = nal_end;
    }
    if out.is_empty() {
        return Err("AVCC payload contained zero NAL units".to_owned());
    }
    Ok(out)
}

/// Record live `AVCC H.264` frames from `serve.sock` (`/stream.xsf0?codec=h264`) into an MP4 file via `ffmpeg`.
///
/// # Errors
/// Returns an error string when `output_path` exists without `force`, socket streaming fails, or `ffmpeg` fails.
pub fn record_video_device(
    sock_path: &Path,
    output_path: &Path,
    force: bool,
    duration: Option<Duration>,
) -> Result<RecordVideoStats, String> {
    prepare_video_output_path(output_path, force)?;
    let stream = connect_video_stream(sock_path)?;
    let mut reader = BufReader::new(stream);
    let head_deadline = Instant::now() + Duration::from_secs(5);
    read_http_stream_head(&mut reader, head_deadline)?;

    let (mux_target, movflags, rename_after) = if duration.is_some() {
        (
            output_path.with_extension(format!("mp4.tmp.{}", process::id())),
            "+faststart",
            true,
        )
    } else {
        (
            output_path.to_path_buf(),
            "+frag_keyframe+empty_moov+default_base_moof",
            false,
        )
    };
    let res = run_ffmpeg_mux(&mut reader, &mux_target, movflags, duration);
    match res {
        Ok(frames_written) => {
            finalize_video_file(output_path, &mux_target, rename_after, frames_written)
        }
        Err(err) => {
            if rename_after {
                drop(fs::remove_file(&mux_target));
            }
            Err(err)
        }
    }
}

fn prepare_video_output_path(output_path: &Path, force: bool) -> Result<(), String> {
    if output_path == Path::new("-") {
        return Err("recordVideo requires a file path (stdout '-' is unsupported)".to_owned());
    }
    if output_path.exists() && !force {
        return Err(format!(
            "output path `{}` already exists (pass --force to overwrite)",
            output_path.display()
        ));
    }
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all `{}` failed: {e}", parent.display()))?;
    }
    Ok(())
}

fn connect_video_stream(sock_path: &Path) -> Result<UnixStream, String> {
    let mut stream = UnixStream::connect(sock_path)
        .map_err(|e| format!("connect `{}` failed: {e}", sock_path.display()))?;
    stream
        .set_read_timeout(Some(RECORD_READ_TICK))
        .map_err(|e| format!("set_read_timeout failed: {e}"))?;
    stream
        .set_write_timeout(Some(HTTP_TIMEOUT))
        .map_err(|e| format!("set_write_timeout failed: {e}"))?;
    let req =
        "GET /stream.xsf0?codec=h264 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write /stream.xsf0 request failed: {e}"))?;
    Ok(stream)
}

fn read_http_stream_head(
    reader: &mut BufReader<UnixStream>,
    deadline: Instant,
) -> Result<(), String> {
    let mut head = Vec::with_capacity(256);
    let mut byte = [0_u8; 1];
    while head.len() < 8192 {
        if !read_exact_with_deadline(reader, &mut byte, deadline)? {
            return Err("timed out or EOF before /stream.xsf0 HTTP response header".to_owned());
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            let text = std::str::from_utf8(&head)
                .map_err(|_| "non-UTF8 /stream.xsf0 response header".to_owned())?;
            let status_line = text
                .lines()
                .next()
                .ok_or_else(|| "empty /stream.xsf0 HTTP response".to_owned())?;
            let code_tok = status_line
                .split_whitespace()
                .nth(1)
                .ok_or_else(|| format!("malformed HTTP status line: `{status_line}`"))?;
            if code_tok != "200" {
                return Err(format!("/stream.xsf0 returned HTTP {code_tok}"));
            }
            return Ok(());
        }
    }
    Err("/stream.xsf0 HTTP header exceeded 8192 bytes".to_owned())
}

fn run_ffmpeg_mux(
    reader: &mut BufReader<UnixStream>,
    mux_target: &Path,
    movflags: &str,
    duration: Option<Duration>,
) -> Result<u64, String> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "h264",
            "-r",
            "30",
            "-i",
            "pipe:0",
            "-c:v",
            "copy",
            "-f",
            "mp4",
            "-movflags",
            movflags,
        ])
        .arg(mux_target)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn ffmpeg for recordVideo: {e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "ffmpeg recordVideo stdin missing".to_owned())?;
    let stream_res = stream_xsf0_packets_to_stdin(reader, &mut stdin, duration);
    drop(stdin);
    let stderr_text = read_child_stderr(child.stderr.take());
    let status = child
        .wait()
        .map_err(|e| format!("wait for ffmpeg recordVideo failed: {e}"))?;
    let frames_written = stream_res?;
    if !status.success() {
        return Err(format!(
            "ffmpeg recordVideo mux failed ({status}): {}",
            stderr_text.trim()
        ));
    }
    Ok(frames_written)
}

fn stream_xsf0_packets_to_stdin(
    reader: &mut BufReader<UnixStream>,
    stdin: &mut impl Write,
    duration: Option<Duration>,
) -> Result<u64, String> {
    let dur = duration.unwrap_or_else(|| Duration::from_secs(DEFAULT_UNBOUNDED_RECORD_SECS));
    let capture_deadline = Instant::now() + dur;
    let first_frame_deadline = Instant::now() + dur.max(Duration::from_secs(10));
    let mut frames_written = 0_u64;
    let mut hdr = [0_u8; XSF0_HEADER_LEN];
    loop {
        let step_deadline = if frames_written == 0 {
            first_frame_deadline
        } else {
            capture_deadline
        };
        if !read_exact_with_deadline(reader, &mut hdr, step_deadline)? {
            break;
        }
        let payload_len = parse_xsf0_h264_header(&hdr)?;
        let mut payload = vec![0_u8; payload_len];
        let payload_deadline = Instant::now() + Duration::from_secs(5);
        if !read_exact_with_deadline(reader, &mut payload, payload_deadline)? {
            return Err("stream ended mid-packet while reading H.264 payload".to_owned());
        }
        let annexb = avcc_to_annexb(&payload)?;
        stdin
            .write_all(&annexb)
            .map_err(|e| format!("write H.264 bytes to ffmpeg failed: {e}"))?;
        frames_written = frames_written.saturating_add(1);
    }
    if frames_written == 0 {
        return Err("no H.264 frames received from /stream.xsf0 before timeout".to_owned());
    }
    stdin
        .flush()
        .map_err(|e| format!("flush ffmpeg stdin failed: {e}"))?;
    Ok(frames_written)
}

fn parse_xsf0_h264_header(hdr: &[u8; XSF0_HEADER_LEN]) -> Result<usize, String> {
    if hdr.get(..4) != Some(&XSF0_MAGIC) {
        return Err("invalid XSF0 frame magic from /stream.xsf0".to_owned());
    }
    let codec = hdr.get(4).copied().unwrap_or(0);
    if codec != XSF0_CODEC_AVCC_H264 {
        return Err(format!("unexpected XSF0 codec id {codec} (expected 1)"));
    }
    let width = read_be_u32(hdr, 5)?;
    let height = read_be_u32(hdr, 9)?;
    if width == 0 || height == 0 {
        return Err("XSF0 frame reported zero dimensions".to_owned());
    }
    let payload_len_u32 = read_be_u32(hdr, 21)?;
    let payload_len = usize::try_from(payload_len_u32)
        .map_err(|_| "XSF0 frame payload length overflow".to_owned())?;
    if payload_len == 0 || payload_len > MAX_RECORD_FRAME_BYTES {
        return Err(format!(
            "XSF0 frame payload length {payload_len} out of range"
        ));
    }
    Ok(payload_len)
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let Some(slice) = bytes.get(offset..offset.saturating_add(4)) else {
        return Err("truncated XSF0 header field".to_owned());
    };
    let arr: [u8; 4] = slice
        .try_into()
        .map_err(|_| "XSF0 header field length mismatch".to_owned())?;
    Ok(u32::from_be_bytes(arr))
}

fn read_exact_with_deadline(
    reader: &mut BufReader<UnixStream>,
    buf: &mut [u8],
    deadline: Instant,
) -> Result<bool, String> {
    let mut offset = 0_usize;
    let mut grace_deadline: Option<Instant> = None;
    while offset < buf.len() {
        let active_deadline = if offset == 0 {
            deadline
        } else {
            *grace_deadline
                .get_or_insert_with(|| deadline.max(Instant::now() + Duration::from_secs(2)))
        };
        if Instant::now() >= active_deadline {
            return if offset == 0 {
                Ok(false)
            } else {
                Err("timed out mid-packet while reading /stream.xsf0".to_owned())
            };
        }
        let Some(tail) = buf.get_mut(offset..) else {
            break;
        };
        match reader.read(tail) {
            Ok(0) => {
                return if offset == 0 {
                    Ok(false)
                } else {
                    Err("unexpected EOF mid-packet on /stream.xsf0".to_owned())
                };
            }
            Ok(n) => offset = offset.saturating_add(n),
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(err) => return Err(format!("read /stream.xsf0 failed: {err}")),
        }
    }
    Ok(true)
}

fn read_child_stderr(stderr: Option<process::ChildStderr>) -> String {
    let Some(mut pipe) = stderr else {
        return String::new();
    };
    let mut text = String::new();
    if pipe.read_to_string(&mut text).is_err() {
        return String::new();
    }
    text
}

fn finalize_video_file(
    output_path: &Path,
    mux_target: &Path,
    rename_after: bool,
    frames_written: u64,
) -> Result<RecordVideoStats, String> {
    if rename_after {
        fs::rename(mux_target, output_path).map_err(|e| {
            drop(fs::remove_file(mux_target));
            format!(
                "rename `{}` -> `{}` failed: {e}",
                mux_target.display(),
                output_path.display()
            )
        })?;
    }
    let meta = fs::metadata(output_path).map_err(|e| {
        format!(
            "stat recorded video `{}` failed: {e}",
            output_path.display()
        )
    })?;
    let bytes_written = meta.len();
    if bytes_written == 0 {
        return Err(format!(
            "recorded video `{}` is empty",
            output_path.display()
        ));
    }
    Ok(RecordVideoStats {
        frames_written,
        bytes_written,
    })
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

/// Spawn `binary [args...]` inside the booted `launchd_sim` domain via `exec` + `bootstrap-runtime-launch`.
///
/// # Errors
/// Returns an error string when `spawn-env.json` is missing or OCI `exec` cannot run.
pub fn spawn_in_device(
    record: &SessionRecord,
    binary: &str,
    args: &[String],
) -> Result<(i32, String, String), String> {
    spawn_in_device_with_env(record, binary, args, &BTreeMap::new())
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

    let mut effective_env = child_env.clone();
    if let Some(audio_dylib) = &spawn_env.audio_dylib_darwin
        && !binary.ends_with("xsim-appctl")
    {
        append_dyld_insert(&mut effective_env, audio_dylib);
    }
    let (prog, cmd_tokens) = build_exec_spawn_argv_with_env(
        engine,
        &record.container_name,
        &spawn_env,
        &out_darwin,
        &err_darwin,
        binary,
        args,
        &effective_env,
    );
    let res = Command::new(prog)
        .args(&cmd_tokens)
        .output()
        .map_err(|e| format!("`{prog} exec` failed: {e}"));
    let child_stdout = fs::read_to_string(&out_host).unwrap_or_default();
    let child_stderr = fs::read_to_string(&err_host).unwrap_or_default();
    drop(fs::remove_file(&out_host));
    drop(fs::remove_file(&err_host));

    let output = res?;
    let exit_code = output.status.code().unwrap_or(1);
    if exit_code == 78 && child_stderr.is_empty() {
        let diag = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        return Ok((exit_code, child_stdout, format!("{diag}\n")));
    }
    Ok((exit_code, child_stdout, child_stderr))
}

/// Launch an installed/system iOS app bundle inside the running simulator and return its guest PID.
///
/// # Errors
/// Returns an error string if the app executable cannot be resolved, container launch fails, or PID times out.
pub fn launch_app_in_device(
    record: &SessionRecord,
    bundle: &AppBundleInfo,
    runtime_root: &Path,
    args: &[String],
) -> Result<u32, String> {
    let spawn_env_path = record.session_dir.join("spawn-env.json");
    let spawn_text = fs::read_to_string(&spawn_env_path)
        .map_err(|e| format!("read `{}` failed: {e}", spawn_env_path.display()))?;
    let spawn_env: SpawnEnv = serde_json::from_str(&spawn_text)
        .map_err(|e| format!("parse `{}` failed: {e}", spawn_env_path.display()))?;
    let engine = ContainerEngine::parse_name(&record.engine)
        .map_err(|e| format!("invalid engine in session.json: {e}"))?;

    let guest_exec = map_app_exec_to_darwin(record, bundle, runtime_root, &spawn_env)?;
    let nonce = format!("{}-{}", process::id(), now_nanos());
    let out_darwin = format!("{}/launch-{nonce}.stdout.log", spawn_env.logs_darwin);
    let err_darwin = format!("{}/launch-{nonce}.stderr.log", spawn_env.logs_darwin);
    let meta_host = record.session_dir.join(format!("launch-{nonce}.meta.log"));
    let meta_container = format!("{CONTAINER_SESSION_MOUNT}/launch-{nonce}.meta.log");

    let mut launch_env = BTreeMap::new();
    if let Some(audio_dylib) = &spawn_env.audio_dylib_darwin {
        launch_env.insert("DYLD_INSERT_LIBRARIES".to_owned(), audio_dylib.clone());
    }
    let (prog, base_exec) = build_exec_spawn_argv_with_env(
        engine,
        &record.container_name,
        &spawn_env,
        &out_darwin,
        &err_darwin,
        &guest_exec,
        args,
        &launch_env,
    );
    let Some(after_exec) = base_exec.get(2..) else {
        return Err("internal exec argv build error".to_owned());
    };
    let mut detached_argv = vec![
        "exec".to_owned(),
        "-d".to_owned(),
        record.container_name.clone(),
        "sh".to_owned(),
        "-c".to_owned(),
        "meta=\"$1\"; shift; exec \"$@\" >\"$meta\" 2>&1".to_owned(),
        "_".to_owned(),
        meta_container,
    ];
    detached_argv.extend_from_slice(after_exec);

    let out = Command::new(prog)
        .args(&detached_argv)
        .output()
        .map_err(|e| format!("`{prog} exec -d` failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`{prog} exec -d` failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }

    let res = poll_launch_pid(&meta_host, &bundle.bundle_id);
    drop(fs::remove_file(&meta_host));
    res
}

fn append_dyld_insert(env: &mut BTreeMap<String, String>, dylib: &str) {
    match env.get_mut("DYLD_INSERT_LIBRARIES") {
        Some(existing) if !existing.is_empty() => {
            existing.push(':');
            existing.push_str(dylib);
        }
        _ => {
            env.insert("DYLD_INSERT_LIBRARIES".to_owned(), dylib.to_owned());
        }
    }
}

fn poll_launch_pid(meta_path: &Path, bundle_id: &str) -> Result<u32, String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if meta_path.is_file() {
            let content = fs::read_to_string(meta_path).unwrap_or_default();
            if let Some(pid) = extract_actual_child_pid(&content) {
                return Ok(pid);
            }
            if content.contains("result=") && content.contains("actual_child_pid=-1") {
                return Err(format!(
                    "failed to launch `{bundle_id}`: {}",
                    content.trim()
                ));
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!("timed out waiting for `{bundle_id}` launch PID"))
}

fn extract_actual_child_pid(text: &str) -> Option<u32> {
    let marker = "actual_child_pid=";
    let pos = text.find(marker)?;
    let after = text.get(pos + marker.len()..)?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u32>().ok().filter(|&n| n > 0)
}

fn map_app_exec_to_darwin(
    record: &SessionRecord,
    bundle: &AppBundleInfo,
    runtime_root: &Path,
    spawn_env: &SpawnEnv,
) -> Result<String, String> {
    if bundle.is_system {
        let rel = bundle
            .executable_path
            .strip_prefix(runtime_root)
            .map_err(|_| "system bundle path is outside runtime_root".to_owned())?;
        return Ok(format!("{}/{}", spawn_env.overlay_darwin, rel.display()));
    }
    let data_dir = record.session_dir.join("device").join("data");
    let rel = bundle
        .executable_path
        .strip_prefix(&data_dir)
        .map_err(|_| "installed bundle path is outside device data dir".to_owned())?;
    Ok(format!("{}/{}", spawn_env.data_darwin, rel.display()))
}

/// Install a `.app` bundle directory into `<device_data>/Containers/Bundle/Application/<UUID>/`.
///
/// # Errors
/// Returns an error string when `app_path` is not a valid `.app` bundle or file copy fails.
pub fn install_app(
    device_data_dir: &Path,
    app_path: &Path,
    engine: ContainerEngine,
) -> Result<String, String> {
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
    remove_user_bundle(&bundle_root, &bundle_id, engine)?;

    let app_name = app_path
        .file_name()
        .ok_or_else(|| "app_path missing directory name".to_owned())?;
    let container_uuid = generate_uuid_v4_upper()?;
    let uuid_dir = bundle_root.join(container_uuid);
    let dest = uuid_dir.join(app_name);
    if let Err(err) = install_bundle_on_host(&bundle_root, app_path, &dest) {
        if engine == ContainerEngine::Podman {
            podman_install_bundle(device_data_dir, app_path, &uuid_dir)?;
        } else {
            return Err(err);
        }
    }
    Ok(bundle_id)
}

fn install_bundle_on_host(bundle_root: &Path, app_path: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(bundle_root)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", bundle_root.display()))?;
    copy_dir_recursive(app_path, dest)
}

fn podman_install_bundle(
    device_data_dir: &Path,
    app_path: &Path,
    uuid_dir: &Path,
) -> Result<(), String> {
    let containers_dir = device_data_dir.join("Containers");
    let out = Command::new("podman")
        .args([
            "unshare",
            "sh",
            "-c",
            "mkdir -p \"$2\" && cp -a \"$1\" \"$2/\" && chown -R 1000:1000 \"$3\"",
            "_",
        ])
        .arg(app_path)
        .arg(uuid_dir)
        .arg(&containers_dir)
        .output()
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
            let out = Command::new("podman")
                .args([
                    "unshare",
                    "sh",
                    "-c",
                    "mkdir -p \"$1\" && chown 1000:1000 \"$1\"",
                    "_",
                ])
                .arg(dir)
                .output()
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
    let staged_host = stage_dir.join(app_name);
    if let Err(err) = install_bundle_on_host(&stage_dir, app_path, &staged_host) {
        if engine == ContainerEngine::Podman {
            podman_stage_tmp_bundle(app_path, &stage_dir)?;
        } else {
            return Err(err);
        }
    }
    let darwin_path = format!(
        "/Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp/{nonce}/{}",
        app_name.to_string_lossy()
    );
    Ok((stage_dir, darwin_path))
}

fn podman_stage_tmp_bundle(app_path: &Path, stage_dir: &Path) -> Result<(), String> {
    let out = Command::new("podman")
        .args([
            "unshare",
            "sh",
            "-c",
            "mkdir -p \"$2\" && cp -a \"$1\" \"$2/\" && chmod -R a+rX \"$2\" && chown -R 1000:1000 \"$2\"",
            "_",
        ])
        .arg(app_path)
        .arg(stage_dir)
        .output()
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
    if remove_user_bundle(&bundle_root, bundle_id, engine)? {
        let app_data = device_data_dir
            .join("Containers")
            .join("Data")
            .join("Application")
            .join(bundle_id);
        if app_data.exists() {
            drop(remove_dir_tree(&app_data, engine));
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
    bundle_root: &Path,
    target_bundle_id: &str,
    engine: ContainerEngine,
) -> Result<bool, String> {
    if !bundle_root.is_dir() {
        return Ok(false);
    }
    let mut removed = false;
    let entries = fs::read_dir(bundle_root)
        .map_err(|e| format!("read_dir `{}` failed: {e}", bundle_root.display()))?;
    for entry in entries.flatten() {
        let uuid_dir = entry.path();
        if !uuid_dir.is_dir() {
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

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", dst.display()))?;
    let entries =
        fs::read_dir(src).map_err(|e| format!("read_dir `{}` failed: {e}", src.display()))?;
    for entry in entries.flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|e| {
                format!(
                    "copy `{}` -> `{}` failed: {e}",
                    from.display(),
                    to.display()
                )
            })?;
        }
    }
    Ok(())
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
        if sock_path.exists() && probe_serve_health(sock_path).is_some_and(|h| h.ok) {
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
    let proc_cmd = PathBuf::from(format!("/proc/{pid}/cmdline"));
    let Ok(raw) = fs::read(&proc_cmd) else {
        return;
    };
    let text = String::from_utf8_lossy(&raw);
    if !(text.contains("xsim-") || text.contains("iokit-power-bridge")) {
        return;
    }
    run_status_best_effort(Command::new("kill").args(["-TERM", &pid.to_string()]));
    for _ in 0..50 {
        if !proc_cmd.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    if proc_cmd.exists() {
        run_status_best_effort(Command::new("kill").args(["-KILL", &pid.to_string()]));
    }
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "best-effort HTTP /shutdown notification during teardown"
)]
fn shutdown_http_best_effort(serve_sock: &Path) {
    let _ = unix_http_post(serve_sock, "/shutdown", &[]);
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "best-effort teardown command during rollback or shutdown"
)]
fn run_status_best_effort(cmd: &mut Command) {
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn avcc_to_annexb_converts_valid_and_rejects_malformed_packets() {
        let avcc = [0, 0, 0, 2, 0x67, 0x42, 0, 0, 0, 2, 0x65, 0x88];
        assert_eq!(
            avcc_to_annexb(&avcc).unwrap(),
            vec![0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x65, 0x88]
        );
        assert!(avcc_to_annexb(&[]).is_err());
        assert!(avcc_to_annexb(&[0, 0, 0]).is_err());
        assert!(avcc_to_annexb(&[0, 0, 0, 0]).is_err());
        assert!(avcc_to_annexb(&[0, 0, 0, 5, 0x65, 0x88]).is_err());
    }

    #[test]
    fn record_video_device_muxes_loopback_h264_xsf0_and_enforces_force() {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use xsim_serve::encode::H264StreamEncoder;
        use xsim_serve::frame_store::{FrameTransport, RawFrame};
        use xsim_serve::ingest::XSIM_FRAME_BGRA;
        use xsim_serve::{FrameHeader, VideoCodec};

        let root = PathBuf::from(format!("/tmp/xsim-simctl-recvid-{}", now_nanos()));
        fs::create_dir_all(&root).unwrap();
        let sock_path = root.join("serve.sock");
        let out_mp4 = root.join("clip.mp4");

        let mut enc = H264StreamEncoder::new(PathBuf::from("ffmpeg"));
        let frame = RawFrame {
            seq: 1,
            width: 64,
            height: 64,
            bytes_per_row: 64 * 4,
            pixel_format: XSIM_FRAME_BGRA,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: Arc::from(vec![0x80_u8; 64 * 64 * 4]),
        };
        let avcc = enc.encode_frame(&frame).unwrap();
        let hdr = FrameHeader {
            codec: VideoCodec::AvccH264,
            width: 64,
            height: 64,
            seq: 1,
            payload_len: u32::try_from(avcc.len()).unwrap(),
        }
        .encode()
        .unwrap();

        let listener = UnixListener::bind(&sock_path).unwrap();
        let srv = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req_buf = [0_u8; 512];
            assert!(conn.read(&mut req_buf).is_ok());
            conn.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\r\n")
                .unwrap();
            conn.write_all(&hdr).unwrap();
            conn.write_all(&avcc).unwrap();
            conn.flush().unwrap();
        });

        let stats =
            record_video_device(&sock_path, &out_mp4, false, Some(Duration::from_secs(1))).unwrap();
        srv.join().unwrap();
        assert_eq!(stats.frames_written, 1);
        assert!(stats.bytes_written > 0);
        let mp4_bytes = fs::read(&out_mp4).unwrap();
        assert!(mp4_bytes.windows(4).any(|w| w == b"ftyp"));
        assert!(mp4_bytes.windows(4).any(|w| w == b"moov"));

        let no_force =
            record_video_device(&sock_path, &out_mp4, false, Some(Duration::from_secs(1)));
        assert!(no_force.is_err());

        assert!(fs::remove_dir_all(&root).is_ok());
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
    fn resolves_refresh_centihz_with_bounds_and_fallback() {
        let mut env = BTreeMap::new();
        assert_eq!(refresh_centihz_from_env(&env), 6000);
        env.insert("XSIM_REFRESH_CENTIHZ".to_owned(), "12000".to_owned());
        assert_eq!(refresh_centihz_from_env(&env), 12000);
        env.insert("XSIM_REFRESH_CENTIHZ".to_owned(), "900".to_owned());
        assert_eq!(refresh_centihz_from_env(&env), 6000);
        env.insert("XSIM_REFRESH_CENTIHZ".to_owned(), "invalid".to_owned());
        assert_eq!(refresh_centihz_from_env(&env), 6000);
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
}
