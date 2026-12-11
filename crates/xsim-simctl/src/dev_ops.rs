//! Execution handlers for Wave 3 developer `simctl` subcommands.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use xsim_runtime::CONTAINER_SESSION_MOUNT;

use crate::execute::{
    SimctlContext, SimctlOutcome, appctl_darwin_path, appctl_failure_outcome, find_device_runtime,
    resolve_booted_session, resolve_device_and_session,
};
use crate::parse_dev::{
    LocationAction, LogAction, PrivacyAction, StatusBarAction, StatusBarOverrides, UiAction,
    UiContentSize,
};
use crate::session::spawn_in_device_with_env;
use crate::store::{SessionRecord, device_layout};
use crate::{EXIT_OK, EXIT_UNSUPPORTED, EXIT_USAGE};

const LOG_STREAM_DEFAULT_SECS: u64 = 5;

pub(crate) fn exec_pbcopy(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    let bytes = ctx.stdin_bytes.as_deref().unwrap_or_default();
    if std::str::from_utf8(bytes).is_err() {
        return SimctlOutcome::err(EXIT_USAGE, "simctl pbcopy: stdin must be valid UTF-8");
    }
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(t) => t,
        Err(out) => return out,
    };
    let rt = find_device_runtime(&runtimes, &dev);
    let Some(appctl) = appctl_darwin_path(rt) else {
        return SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            "simctl pbcopy: in-guest appctl bridge is unavailable",
        );
    };
    let name = format!("stage-pbcopy-{}.txt", nonce_tag());
    let (host_path, darwin_path) = match stage_log_file(&record, &name, bytes) {
        Ok(p) => p,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let args = ["pbcopy".to_owned(), darwin_path];
    let res = spawn_in_device_with_env(&record, &appctl, &args, &BTreeMap::new());
    drop(fs::remove_file(&host_path));
    match res {
        Ok((0, _, _)) => SimctlOutcome::ok_text(String::new()),
        Ok((code, stdout, stderr)) => appctl_failure_outcome(code, "pbcopy", &stdout, &stderr),
        Err(err) => SimctlOutcome::err(1, err),
    }
}

pub(crate) fn exec_pbpaste(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    let args = ["pbpaste".to_owned()];
    match run_appctl(ctx, selector, "pbpaste", &args) {
        Ok((stdout, _)) => SimctlOutcome::ok_text(stdout),
        Err(out) => out,
    }
}

fn ui_appctl_args(action: UiAction) -> Vec<String> {
    match action {
        UiAction::Appearance(None) => vec!["ui-appearance".to_owned(), "get".to_owned()],
        UiAction::Appearance(Some(a)) => vec!["ui-appearance".to_owned(), a.as_str().to_owned()],
        UiAction::Orientation(o) => vec!["rotate".to_owned(), o.as_str().to_owned()],
        UiAction::Shake => vec!["shake".to_owned()],
        UiAction::ContentSize(val) => vec![
            "ui-content-size".to_owned(),
            val.map_or("get", UiContentSize::as_str).to_owned(),
        ],
        UiAction::IncreaseContrast(val) => vec![
            "ui-increase-contrast".to_owned(),
            match val {
                None => "get",
                Some(true) => "enabled",
                Some(false) => "disabled",
            }
            .to_owned(),
        ],
    }
}

pub(crate) fn exec_ui(ctx: &SimctlContext, selector: &str, action: UiAction) -> SimctlOutcome {
    let args = ui_appctl_args(action);
    let is_query = matches!(
        action,
        UiAction::Appearance(None) | UiAction::ContentSize(None) | UiAction::IncreaseContrast(None)
    );
    match run_appctl(ctx, selector, "ui", &args) {
        Ok((stdout, _)) if is_query => SimctlOutcome::ok_text(stdout),
        Ok(_) => SimctlOutcome::ok_text(String::new()),
        Err(out) => out,
    }
}

/// Query the foreground app on a booted device via `xsim-appctl frontmost`.
///
/// Backs the host-only `xsim internal frontmost <udid>` route (not a `simctl` verb).
/// On success stdout is exactly one compact JSON line.
#[must_use]
pub fn exec_frontmost(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    let args = ["frontmost".to_owned()];
    match run_appctl(ctx, selector, "frontmost", &args) {
        Ok((stdout, _)) => match serde_json::from_str::<serde_json::Value>(stdout.trim()) {
            Ok(v) if v.get("bundleId").is_some() => SimctlOutcome::ok_text(format!("{v}\n")),
            _ => SimctlOutcome::err(1, "simctl frontmost: guest returned malformed output"),
        },
        Err(out) => out,
    }
}

pub(crate) fn exec_status_bar(
    ctx: &SimctlContext,
    selector: &str,
    action: &StatusBarAction,
) -> SimctlOutcome {
    let args = match action {
        StatusBarAction::Clear => vec!["status-bar-clear".to_owned()],
        StatusBarAction::Override(ov) => build_status_bar_args(ov),
    };
    match run_appctl(ctx, selector, "status_bar", &args) {
        Ok(_) => SimctlOutcome::ok_text(String::new()),
        Err(out) => out,
    }
}

fn run_appctl(
    ctx: &SimctlContext,
    selector: &str,
    op_label: &str,
    args: &[String],
) -> Result<(String, String), SimctlOutcome> {
    let (dev, record, runtimes) = resolve_booted_session(ctx, selector)?;
    let rt = find_device_runtime(&runtimes, &dev);
    let Some(appctl) = appctl_darwin_path(rt) else {
        return Err(SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            format!("simctl {op_label}: in-guest appctl bridge is unavailable"),
        ));
    };
    match spawn_in_device_with_env(&record, &appctl, args, &BTreeMap::new()) {
        Ok((0, stdout, stderr)) => Ok((stdout, stderr)),
        Ok((code, stdout, stderr)) => Err(appctl_failure_outcome(code, op_label, &stdout, &stderr)),
        Err(err) => Err(SimctlOutcome::err(1, err)),
    }
}

fn stage_log_file(
    record: &SessionRecord,
    filename: &str,
    bytes: &[u8],
) -> Result<(PathBuf, String), String> {
    let staging_dir = record.session_dir.join("staging");
    fs::create_dir_all(&staging_dir)
        .map_err(|e| format!("create `{}` failed: {e}", staging_dir.display()))?;
    fs::set_permissions(&staging_dir, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod `{}` failed: {e}", staging_dir.display()))?;
    let host_path = staging_dir.join(filename);
    fs::write(&host_path, bytes)
        .map_err(|e| format!("write `{}` failed: {e}", host_path.display()))?;
    fs::set_permissions(&host_path, fs::Permissions::from_mode(0o644))
        .map_err(|e| format!("chmod `{}` failed: {e}", host_path.display()))?;
    let darwin_path = format!("/Volumes/SystemRoot{CONTAINER_SESSION_MOUNT}/staging/{filename}");
    Ok((host_path, darwin_path))
}

fn nonce_tag() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{nanos}", process::id())
}

fn build_status_bar_args(ov: &StatusBarOverrides) -> Vec<String> {
    let mut args = vec!["status-bar-override".to_owned()];
    let str_pairs = [
        ("--time", &ov.time),
        ("--dataNetwork", &ov.data_network),
        ("--wifiMode", &ov.wifi_mode),
        ("--cellularMode", &ov.cellular_mode),
        ("--operatorName", &ov.operator_name),
        ("--batteryState", &ov.battery_state),
    ];
    for (flag, val) in str_pairs {
        if let Some(s) = val {
            args.push(flag.to_owned());
            args.push(s.clone());
        }
    }
    for (flag, val) in [
        ("--wifiBars", ov.wifi_bars),
        ("--cellularBars", ov.cellular_bars),
        ("--batteryLevel", ov.battery_level),
    ] {
        if let Some(n) = val {
            args.push(flag.to_owned());
            args.push(n.to_string());
        }
    }
    args
}

pub(crate) fn exec_location(
    ctx: &SimctlContext,
    selector: &str,
    action: &LocationAction,
) -> SimctlOutcome {
    let args = match action {
        LocationAction::Clear => vec!["location-clear".to_owned()],
        LocationAction::Set { lat, lon } => {
            vec!["location-set".to_owned(), lat.clone(), lon.clone()]
        }
        LocationAction::Start { waypoints } => {
            let mut v = Vec::with_capacity(1 + waypoints.len() * 2);
            v.push("location-start".to_owned());
            for (lat, lon) in waypoints {
                v.push(lat.clone());
                v.push(lon.clone());
            }
            v
        }
    };
    match run_appctl(ctx, selector, "location", &args) {
        Ok(_) => SimctlOutcome::ok_text(String::new()),
        Err(out) => out,
    }
}

pub(crate) fn exec_push(
    ctx: &SimctlContext,
    selector: &str,
    bundle_id: &str,
    payload_path: &Path,
) -> SimctlOutcome {
    let bytes = if payload_path == Path::new("-") {
        ctx.stdin_bytes.clone().unwrap_or_default()
    } else {
        match fs::read(payload_path) {
            Ok(b) => b,
            Err(err) => {
                return SimctlOutcome::err(
                    1,
                    format!(
                        "simctl push: read `{}` failed: {err}",
                        payload_path.display()
                    ),
                );
            }
        }
    };
    if let Err(err) = serde_json::from_slice::<serde_json::Value>(&bytes) {
        return SimctlOutcome::err(
            EXIT_USAGE,
            format!("simctl push: invalid JSON payload: {err}"),
        );
    }
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(t) => t,
        Err(out) => return out,
    };
    let rt = find_device_runtime(&runtimes, &dev);
    let Some(appctl) = appctl_darwin_path(rt) else {
        return SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            "simctl push: in-guest appctl bridge is unavailable",
        );
    };
    let name = format!("stage-push-{}.json", nonce_tag());
    let (host_path, darwin_path) = match stage_log_file(&record, &name, &bytes) {
        Ok(p) => p,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let args = ["push".to_owned(), bundle_id.to_owned(), darwin_path];
    let res = spawn_in_device_with_env(&record, &appctl, &args, &BTreeMap::new());
    drop(fs::remove_file(&host_path));
    match res {
        Ok((0, _, _)) => SimctlOutcome::ok_text(String::new()),
        Ok((code, stdout, stderr)) => appctl_failure_outcome(code, "push", &stdout, &stderr),
        Err(err) => SimctlOutcome::err(1, err),
    }
}

pub(crate) fn exec_privacy(
    ctx: &SimctlContext,
    selector: &str,
    action: PrivacyAction,
    service: &str,
    bundle_id: Option<&str>,
) -> SimctlOutcome {
    let mut args = vec![
        "privacy".to_owned(),
        action.as_str().to_owned(),
        service.to_owned(),
    ];
    if let Some(bid) = bundle_id {
        args.push(bid.to_owned());
    }
    match run_appctl(ctx, selector, "privacy", &args) {
        Ok(_) => SimctlOutcome::ok_text(String::new()),
        Err(out) => out,
    }
}

pub(crate) fn exec_addmedia(
    ctx: &SimctlContext,
    selector: &str,
    paths: &[PathBuf],
) -> SimctlOutcome {
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(t) => t,
        Err(out) => return out,
    };
    let rt = find_device_runtime(&runtimes, &dev);
    let Some(appctl) = appctl_darwin_path(rt) else {
        return SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            "simctl addmedia: in-guest appctl bridge is unavailable",
        );
    };
    let nonce = nonce_tag();
    let mut staged_host = Vec::with_capacity(paths.len());
    let mut args = Vec::with_capacity(1 + paths.len());
    args.push("addmedia".to_owned());
    for (idx, p) in paths.iter().enumerate() {
        let bytes = match fs::read(p) {
            Ok(b) => b,
            Err(err) => {
                cleanup_staged(&staged_host);
                return SimctlOutcome::err(
                    1,
                    format!("simctl addmedia: read `{}` failed: {err}", p.display()),
                );
            }
        };
        let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("bin");
        let name = format!("stage-media-{nonce}-{idx}.{ext}");
        match stage_log_file(&record, &name, &bytes) {
            Ok((host_p, darwin_p)) => {
                staged_host.push(host_p);
                args.push(darwin_p);
            }
            Err(err) => {
                cleanup_staged(&staged_host);
                return SimctlOutcome::err(1, err);
            }
        }
    }
    let res = spawn_in_device_with_env(&record, &appctl, &args, &BTreeMap::new());
    cleanup_staged(&staged_host);
    match res {
        Ok((0, _, _)) => SimctlOutcome::ok_text(String::new()),
        Ok((code, stdout, stderr)) => appctl_failure_outcome(code, "addmedia", &stdout, &stderr),
        Err(err) => SimctlOutcome::err(1, err),
    }
}

fn cleanup_staged(paths: &[PathBuf]) {
    for p in paths {
        drop(fs::remove_file(p));
    }
}

pub(crate) fn exec_log(ctx: &SimctlContext, selector: &str, action: &LogAction) -> SimctlOutcome {
    let (dev, _maybe_rec, _state, _runtimes) = match resolve_device_and_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let layout = device_layout(&ctx.paths, &dev.udid);
    let dirs = [
        layout.session_dir.join("logs"),
        layout.host_logs_dir,
        layout.logs_dir,
    ];
    match action {
        LogAction::Show {
            predicate,
            last,
            style: _,
        } => {
            let max_lines = parse_last_line_cap(last.as_deref());
            let needle = extract_predicate_needle(predicate.as_deref());
            let out = collect_matching_log_lines(&dirs, needle.as_deref(), max_lines);
            SimctlOutcome {
                exit_code: EXIT_OK,
                stdout: out,
                stderr: String::new(),
                raw_stdout: None,
            }
        }
        LogAction::Stream {
            predicate,
            style: _,
            timeout_secs,
        } => {
            let needle = extract_predicate_needle(predicate.as_deref());
            let dur = Duration::from_secs(timeout_secs.unwrap_or(LOG_STREAM_DEFAULT_SECS));
            let out = tail_matching_log_lines(&dirs, needle.as_deref(), dur);
            SimctlOutcome {
                exit_code: EXIT_OK,
                stdout: out,
                stderr: String::new(),
                raw_stdout: None,
            }
        }
    }
}

fn parse_last_line_cap(last: Option<&str>) -> usize {
    let Some(raw) = last else { return 200 };
    if let Ok(n) = raw.parse::<usize>() {
        return n.clamp(1, 10_000);
    }
    200
}

fn extract_predicate_needle(predicate: Option<&str>) -> Option<String> {
    let raw = predicate?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some((_, after_q)) = raw.split_once('"')
        && let Some((inner, _)) = after_q.split_once('"')
        && !inner.is_empty()
    {
        return Some(inner.to_ascii_lowercase());
    }
    Some(raw.to_ascii_lowercase())
}

fn gather_log_files(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for dir in dirs {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && !p
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("stage-"))
                {
                    files.push(p);
                }
            }
        }
    }
    files.sort();
    files
}

fn collect_matching_log_lines(dirs: &[PathBuf], needle: Option<&str>, max_lines: usize) -> String {
    let mut matched = Vec::new();
    for path in gather_log_files(dirs) {
        let label = path.file_name().and_then(|s| s.to_str()).unwrap_or("log");
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                if needle.is_none_or(|n| line.to_ascii_lowercase().contains(n)) {
                    matched.push(format!("[{label}] {line}"));
                }
            }
        }
    }
    let start = matched.len().saturating_sub(max_lines);
    let mut out = String::new();
    for line in matched.get(start..).unwrap_or_default() {
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn tail_matching_log_lines(dirs: &[PathBuf], needle: Option<&str>, duration: Duration) -> String {
    let deadline = Instant::now() + duration;
    let mut offsets: BTreeMap<PathBuf, usize> = BTreeMap::new();
    let mut out = String::new();
    for path in gather_log_files(dirs) {
        if let Ok(bytes) = fs::read(&path) {
            offsets.insert(path, bytes.len());
        }
    }
    while Instant::now() < deadline {
        for path in gather_log_files(dirs) {
            append_matching_tail(&path, &mut offsets, needle, &mut out);
        }
        thread::sleep(Duration::from_millis(100));
    }
    if out.is_empty() {
        out = collect_matching_log_lines(dirs, needle, 50);
    }
    out
}

fn append_matching_tail(
    path: &Path,
    offsets: &mut BTreeMap<PathBuf, usize>,
    needle: Option<&str>,
    out: &mut String,
) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let prev = offsets.get(path).copied().unwrap_or(0);
    if text.len() <= prev {
        return;
    }
    let slice = text.get(prev..).unwrap_or_default();
    let label = path.file_name().and_then(|s| s.to_str()).unwrap_or("log");
    for line in slice.lines() {
        if needle.is_none_or(|n| line.to_ascii_lowercase().contains(n)) {
            out.push('[');
            out.push_str(label);
            out.push_str("] ");
            out.push_str(line);
            out.push('\n');
        }
    }
    offsets.insert(path.to_path_buf(), text.len());
}
