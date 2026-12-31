//! Execution handlers for Wave 3 developer `simctl` subcommands.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use xsim_runtime::{CONTAINER_SESSION_MOUNT, DiscoveredRuntime};

use crate::execute::{
    SimctlContext, SimctlOutcome, appctl_darwin_path, appctl_failure_outcome,
    clipboard_darwin_path, find_device_runtime, push_fmt, resolve_booted_session,
    resolve_device_and_session,
};
use crate::ns_error::NsError;
use crate::parse_dev::{
    BiometricAction, BiometricOp, LocationAction, LogAction, Predicate, PrivacyAction,
    StatusBarAction, UiAction, UiContentSize, UiKeyboardMode, UiOrientation, valid_locale,
};
use crate::session::{
    ServeHealth, SessionState, probe_serve_health_with_frame_stats, spawn_in_device_with_env,
    unix_http_post,
};
use crate::store::{SessionRecord, StoredDevice, device_layout};
use crate::{APPCTL_USAGE, EXIT_INVALID_STATE, EXIT_UNSUPPORTED, EXIT_USAGE};

const FAILED_REQUEST: &str = "Simulator device failed to complete the requested operation.";

const MAX_PUSH_BYTES: usize = 4096;
const PUSH_TARGET: &str = "Simulator Target Bundle";
const LOG_STREAM_DEFAULT_SECS: u64 = 5;
const LOG_POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_LOG_READ_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LOG_STREAM_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy)]
struct OrientationSettleConfig {
    poll_interval: Duration,
    stable_polls: u8,
    min_wait_no_frames: Duration,
    max_wait: Duration,
    blackout_max_wait: Duration,
    blackout_stall_polls: u8,
}

const DEFAULT_ORIENTATION_SETTLE: OrientationSettleConfig = OrientationSettleConfig {
    poll_interval: Duration::from_millis(120),
    stable_polls: 17,
    min_wait_no_frames: Duration::from_millis(2040),
    max_wait: Duration::from_millis(10_500),
    blackout_max_wait: Duration::from_secs(18),
    blackout_stall_polls: 50,
};

const RECOVERY_ORIENTATION_SETTLE: OrientationSettleConfig = OrientationSettleConfig {
    poll_interval: Duration::from_millis(120),
    stable_polls: 13,
    min_wait_no_frames: Duration::from_millis(1560),
    max_wait: Duration::from_secs(8),
    blackout_max_wait: Duration::from_secs(10),
    blackout_stall_polls: 35,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrientationSettleOutcome {
    Settled,
    BlackoutPersisted,
}

pub(crate) fn exec_pbcopy(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    let bytes = ctx.stdin_bytes.as_deref().unwrap_or_default();
    if std::str::from_utf8(bytes).is_err() {
        return SimctlOutcome::err(EXIT_USAGE, "simctl pbcopy: stdin must be valid UTF-8");
    }
    match with_clipboard_file(ctx, selector, "pbcopy", bytes, |file| {
        vec!["pbcopy".to_owned(), file]
    }) {
        Ok(_) => SimctlOutcome::ok_text(String::new()),
        Err(out) => out,
    }
}

/// The clipboard commands have their own words for a device that isn't booted.
fn no_clipboard(out: SimctlOutcome) -> SimctlOutcome {
    if out.exit_code != EXIT_INVALID_STATE {
        return out;
    }
    let mut outcome =
        NsError::sim(405).outcome(&["Device must be booted to access its pasteboard."]);
    outcome
        .stderr
        .insert_str(0, "Unable to connect to device pasteboard.\n");
    outcome
}

/// Runs a clipboard command of `xsim-appctl` with a file that holds `bytes`. Returns what it printed and what the
/// file holds afterwards.
pub(crate) fn with_clipboard_file(
    ctx: &SimctlContext,
    selector: &str,
    label: &str,
    bytes: &[u8],
    args: impl FnOnce(String) -> Vec<String>,
) -> Result<(String, Vec<u8>), SimctlOutcome> {
    let (dev, record, runtimes) = resolve_booted_session(ctx, selector).map_err(no_clipboard)?;
    let session = BootedSession::new(&dev, &record, &runtimes);
    let program = session.appctl(label)?;
    let program = clipboard_darwin_path(session.runtime).unwrap_or(program);
    let name = format!("stage-pbcopy-{}.txt", nonce_tag());
    let failed = |err| SimctlOutcome::err(1, err);
    let (host_path, darwin_path) = stage_log_file(&record, &name, bytes).map_err(failed)?;
    let printed = invoke_appctl(&record, &program, label, &args(darwin_path));
    let after = fs::read(&host_path)
        .map_err(|e| failed(format!("read `{}` failed: {e}", host_path.display())));
    drop(fs::remove_file(&host_path));
    Ok((printed?, after?))
}

pub(crate) fn exec_pbpaste(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    let args = ["pbpaste".to_owned()];
    match run_appctl(ctx, selector, "pbpaste", &args) {
        Ok((stdout, _)) => SimctlOutcome::ok_text(stdout),
        Err(out) => no_clipboard(out),
    }
}

enum UiRequest<'a> {
    Appctl(Vec<String>),
    Input(&'a serde_json::Value),
}

fn rotation_args(orientation: UiOrientation) -> Vec<String> {
    vec!["rotate".to_owned(), orientation.as_str().to_owned()]
}

fn ui_request(action: &UiAction) -> UiRequest<'_> {
    UiRequest::Appctl(match action {
        UiAction::Input(payload) => return UiRequest::Input(payload),
        UiAction::Appearance(None) => vec!["ui-appearance".to_owned(), "get".to_owned()],
        UiAction::Appearance(Some(a)) => vec!["ui-appearance".to_owned(), a.as_str().to_owned()],
        UiAction::Orientation(o) => rotation_args(*o),
        UiAction::Keyboard(mode) => vec!["ui-keyboard".to_owned(), mode.as_str().to_owned()],
        UiAction::MemoryWarning => vec!["ui-memory-warning".to_owned()],
        UiAction::Locale(id) => vec![
            "ui-locale".to_owned(),
            id.as_deref().unwrap_or("get").to_owned(),
        ],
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
    })
}

// A drag and hold may take eight seconds. Paste can also wait for the
// fifteen-second simctl control timeout before returning its status.
fn post_input(path: &Path, payload: &serde_json::Value) -> Result<(), String> {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixStream;
    const BASE_TIMEOUT: Duration = Duration::from_secs(20);
    const MAX_RESPONSE: u64 = 8192;
    let text_len = payload
        .get("text")
        .and_then(serde_json::Value::as_str)
        .map_or(0, str::len);
    let timeout = BASE_TIMEOUT + Duration::from_millis(60 * text_len as u64);
    let body = payload.to_string();
    let mut sock = UnixStream::connect(path).map_err(|e| format!("connect serve.sock: {e}"))?;
    sock.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    sock.set_write_timeout(Some(BASE_TIMEOUT))
        .map_err(|e| e.to_string())?;
    write!(sock, "POST /input HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        .map_err(|e| e.to_string())?;
    let mut response = BufReader::new(sock.take(MAX_RESPONSE));
    let mut status = String::new();
    response.read_line(&mut status).map_err(|e| e.to_string())?;
    if status.split_whitespace().nth(1) == Some("200") {
        return Ok(());
    }
    let mut detail = String::new();
    response
        .read_to_string(&mut detail)
        .map_err(|e| e.to_string())?;
    let body = detail.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    Err(format!(
        "serve.sock /input failed: {} {body}",
        status.trim()
    ))
}

pub(crate) struct BootedSession<'a> {
    pub(crate) device: &'a StoredDevice,
    pub(crate) record: &'a SessionRecord,
    runtime: Option<&'a DiscoveredRuntime>,
}

impl<'a> BootedSession<'a> {
    pub(crate) fn new(
        device: &'a StoredDevice,
        record: &'a SessionRecord,
        runtimes: &'a [DiscoveredRuntime],
    ) -> Self {
        Self {
            device,
            record,
            runtime: find_device_runtime(runtimes, device),
        }
    }

    pub(crate) fn appctl(&self, label: &str) -> Result<String, SimctlOutcome> {
        appctl_darwin_path(self.runtime).ok_or_else(|| {
            SimctlOutcome::err(
                EXIT_UNSUPPORTED,
                format!("simctl {label}: in-guest appctl bridge is unavailable"),
            )
        })
    }

    pub(crate) fn run(&self, label: &str, args: &[String]) -> Result<String, SimctlOutcome> {
        invoke_appctl(self.record, &self.appctl(label)?, label, args)
    }
}

fn with_booted_session(
    ctx: &SimctlContext,
    selector: &str,
    op: impl FnOnce(&BootedSession<'_>) -> SimctlOutcome,
) -> SimctlOutcome {
    match resolve_booted_session(ctx, selector) {
        Ok((dev, record, runtimes)) => op(&BootedSession::new(&dev, &record, &runtimes)),
        Err(err) => err,
    }
}

pub(crate) fn exec_ui(ctx: &SimctlContext, selector: &str, action: &UiAction) -> SimctlOutcome {
    if let UiAction::Locale(id) = action {
        let (dev, record, state, runtimes) = match resolve_device_and_session(ctx, selector) {
            Ok(session) => session,
            Err((code, msg)) => return SimctlOutcome::err(code, msg),
        };
        return match (state, record) {
            (SessionState::Dead, _) => {
                let data = device_layout(&ctx.paths, &dev.udid).data_dir;
                let result = match id {
                    Some(locale) => write_locale(&data, locale).map(|()| String::new()),
                    None => saved_locale(&data),
                };
                result.map_or_else(|err| err, SimctlOutcome::ok_text)
            }
            (SessionState::Booted, Some(rec)) => {
                exec_ui_resolved(ctx, &BootedSession::new(&dev, &rec, &runtimes), action)
            }
            _ => SimctlOutcome::err(EXIT_INVALID_STATE, "simctl ui locale: session unavailable"),
        };
    }
    if matches!(
        action,
        UiAction::Appearance(None) | UiAction::ContentSize(None) | UiAction::IncreaseContrast(None)
    ) && let Ok((_, _, SessionState::Dead, _)) = resolve_device_and_session(ctx, selector)
    {
        return SimctlOutcome::ok_text("unknown\n".to_owned());
    }
    let before_health = if matches!(action, UiAction::Orientation(_)) {
        resolve_booted_session(ctx, selector)
            .ok()
            .and_then(|(_, record, _)| {
                probe_serve_health_with_frame_stats(&record.socket_dir.join("serve.sock"))
            })
    } else {
        None
    };
    with_booted_session(ctx, selector, |session| {
        let out = exec_ui_resolved(ctx, session, action);
        if let UiAction::Orientation(orientation) = action
            && out.exit_code == 0
        {
            let serve_sock = session.record.socket_dir.join("serve.sock");
            settle_or_recover_orientation(
                ctx,
                selector,
                &serve_sock,
                before_health.as_ref(),
                *orientation,
                &rotation_args(*orientation),
            );
            drop(unix_http_post(
                &serve_sock,
                "/control/orientation?state_only=1",
                orientation.as_str().as_bytes(),
            ));
        }
        out
    })
}

pub(crate) fn exec_ui_resolved(
    ctx: &SimctlContext,
    session: &BootedSession<'_>,
    action: &UiAction,
) -> SimctlOutcome {
    let record = session.record;
    let args = match ui_request(action) {
        UiRequest::Appctl(args) => args,
        UiRequest::Input(payload) => {
            return match post_input(&record.socket_dir.join("serve.sock"), payload) {
                Ok(()) => SimctlOutcome::ok_text(String::new()),
                Err(err) => SimctlOutcome::err(1, err),
            };
        }
    };
    let appctl = match session.appctl("ui") {
        Ok(path) => path,
        Err(err) => return err,
    };
    if let UiAction::Locale(Some(id)) = action {
        let data = device_layout(&ctx.paths, &session.device.udid).data_dir;
        if let Err(err) = write_locale(&data, id) {
            return err;
        }
    }
    let stdout = match invoke_appctl(record, &appctl, "ui", &args) {
        Ok(stdout) => stdout,
        Err(out) => return out,
    };
    match action {
        UiAction::Appearance(None)
        | UiAction::Locale(None)
        | UiAction::ContentSize(None)
        | UiAction::IncreaseContrast(None)
        | UiAction::Keyboard(UiKeyboardMode::Get | UiKeyboardMode::Toggle) => {
            SimctlOutcome::ok_text(stdout)
        }
        _ => SimctlOutcome::ok_text(String::new()),
    }
}

const fn recovery_detour_orientation(orientation: UiOrientation) -> &'static str {
    match orientation {
        UiOrientation::LandscapeLeft => "landscape-right",
        UiOrientation::LandscapeRight | UiOrientation::Portrait => "landscape-left",
        UiOrientation::PortraitUpsideDown => "portrait",
    }
}

fn refresh_baseline_preserving_black(
    serve_sock: &Path,
    original: Option<&ServeHealth>,
) -> Option<ServeHealth> {
    let fresh = probe_serve_health_with_frame_stats(serve_sock);
    match (fresh, original) {
        (Some(mut cur), Some(orig)) => {
            if orig.frame_black_top_pct.is_some() {
                cur.frame_black_top_pct = orig.frame_black_top_pct;
            }
            if orig.frame_black_bottom_pct.is_some() {
                cur.frame_black_bottom_pct = orig.frame_black_bottom_pct;
            }
            if orig.frame_black_corners_pct.is_some() {
                cur.frame_black_corners_pct = orig.frame_black_corners_pct;
            }
            if orig.frame_black_edge_max_pct.is_some() {
                cur.frame_black_edge_max_pct = orig.frame_black_edge_max_pct;
            }
            Some(cur)
        }
        (Some(cur), None) => Some(cur),
        (None, orig) => orig.cloned(),
    }
}

fn settle_or_recover_orientation(
    ctx: &SimctlContext,
    selector: &str,
    serve_sock: &Path,
    before: Option<&ServeHealth>,
    orientation: UiOrientation,
    target_args: &[String],
) {
    if wait_for_orientation_settle(
        serve_sock,
        before,
        orientation.as_str(),
        DEFAULT_ORIENTATION_SETTLE,
    ) == OrientationSettleOutcome::Settled
    {
        return;
    }
    let detour = recovery_detour_orientation(orientation);
    let detour_args = ["rotate".to_owned(), detour.to_owned()];
    let detour_before = refresh_baseline_preserving_black(serve_sock, before);
    if run_appctl(ctx, selector, "ui", &detour_args).is_ok() {
        let _ = wait_for_orientation_settle(
            serve_sock,
            detour_before.as_ref(),
            detour,
            RECOVERY_ORIENTATION_SETTLE,
        );
    }
    let retry_before = refresh_baseline_preserving_black(serve_sock, before);
    if run_appctl(ctx, selector, "ui", target_args).is_ok() {
        let _ = wait_for_orientation_settle(
            serve_sock,
            retry_before.as_ref(),
            orientation.as_str(),
            RECOVERY_ORIENTATION_SETTLE,
        );
    }
}

fn is_black_jump(before_pct: Option<u8>, cur_pct: Option<u8>, max_before: u8, min_cur: u8) -> bool {
    matches!((before_pct, cur_pct), (Some(b), Some(c)) if b < max_before && c >= min_cur)
}

fn is_transition_blackout(before: Option<&ServeHealth>, cur: &ServeHealth) -> bool {
    let Some(prev) = before else {
        return false;
    };
    is_black_jump(prev.frame_black_top_pct, cur.frame_black_top_pct, 85, 95)
        || is_black_jump(
            prev.frame_black_bottom_pct,
            cur.frame_black_bottom_pct,
            85,
            95,
        )
        || is_black_jump(
            prev.frame_black_corners_pct,
            cur.frame_black_corners_pct,
            30,
            50,
        )
        || is_black_jump(
            prev.frame_black_edge_max_pct,
            cur.frame_black_edge_max_pct,
            25,
            45,
        )
}

/// Wait until `CoreAnimation` rotation frames settle on `serve.sock` before flipping state.
fn wait_for_orientation_settle(
    serve_sock: &Path,
    before: Option<&ServeHealth>,
    target_orientation: &str,
    cfg: OrientationSettleConfig,
) -> OrientationSettleOutcome {
    wait_for_orientation_quiescence_with(
        before,
        target_orientation,
        cfg,
        || probe_serve_health_with_frame_stats(serve_sock),
        thread::sleep,
    )
}

fn wait_for_orientation_quiescence_with<P, S>(
    before: Option<&ServeHealth>,
    target_orientation: &str,
    cfg: OrientationSettleConfig,
    mut probe: P,
    mut sleep: S,
) -> OrientationSettleOutcome
where
    P: FnMut() -> Option<ServeHealth>,
    S: FnMut(Duration),
{
    let Some(first) = probe() else {
        return OrientationSettleOutcome::Settled;
    };
    let before_frames = before.map_or(first.frames_received, |h| h.frames_received);
    let unchanged_orientation =
        before.and_then(|h| h.orientation.as_deref()) == Some(target_orientation);
    let mut saw_new_frame = first.frames_received > before_frames;
    let mut in_blackout = is_transition_blackout(before, &first);
    if unchanged_orientation && !saw_new_frame && !in_blackout {
        return OrientationSettleOutcome::Settled;
    }
    let mut last_frames = first.frames_received;
    let mut stable_polls: u8 = 0;
    let mut blackout_flat_polls: u8 = 0;
    let mut missing_probes: u8 = 0;
    let mut elapsed = Duration::ZERO;
    loop {
        let limit = if in_blackout {
            cfg.blackout_max_wait
        } else {
            cfg.max_wait
        };
        if elapsed >= limit {
            break;
        }
        sleep(cfg.poll_interval);
        elapsed = elapsed.saturating_add(cfg.poll_interval);
        let Some(cur) = probe() else {
            missing_probes = missing_probes.saturating_add(1);
            if missing_probes >= 3 {
                return OrientationSettleOutcome::Settled;
            }
            continue;
        };
        missing_probes = 0;
        in_blackout = is_transition_blackout(before, &cur);
        if cur.frames_received == last_frames {
            if in_blackout {
                stable_polls = 0;
                blackout_flat_polls = blackout_flat_polls.saturating_add(1);
                if elapsed >= cfg.max_wait && blackout_flat_polls >= cfg.blackout_stall_polls {
                    return OrientationSettleOutcome::BlackoutPersisted;
                }
            } else {
                blackout_flat_polls = 0;
                stable_polls = stable_polls.saturating_add(1);
                if stable_polls >= cfg.stable_polls
                    && (saw_new_frame || elapsed >= cfg.min_wait_no_frames)
                {
                    return OrientationSettleOutcome::Settled;
                }
            }
        } else {
            saw_new_frame = true;
            last_frames = cur.frames_received;
            stable_polls = 0;
            blackout_flat_polls = 0;
        }
    }
    if in_blackout {
        OrientationSettleOutcome::BlackoutPersisted
    } else {
        OrientationSettleOutcome::Settled
    }
}

const GLOBAL_PREFS: &str = "Library/Preferences/.GlobalPreferences.plist";

fn read_preferences(path: &Path) -> Result<plist::Dictionary, SimctlOutcome> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(plist::Dictionary::new()),
        Err(e) => {
            return Err(SimctlOutcome::err(
                1,
                format!("read {}: {e}", path.display()),
            ));
        }
    };
    plist::from_reader(file)
        .map_err(|e| SimctlOutcome::err(1, format!("parse {}: {e}", path.display())))
}

fn saved_locale(data: &Path) -> Result<String, SimctlOutcome> {
    let prefs = read_preferences(&data.join(GLOBAL_PREFS))?;
    let locale = prefs
        .get("AppleLocale")
        .and_then(plist::Value::as_string)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            prefs
                .get("AppleLanguages")?
                .as_array()?
                .first()?
                .as_string()
        })
        .unwrap_or("en_US");
    Ok(format!("{}\n", locale.replace('-', "_")))
}

pub(crate) fn write_locale(data: &Path, id: &str) -> Result<(), SimctlOutcome> {
    if !valid_locale(id) {
        return Err(SimctlOutcome::err(EXIT_USAGE, "invalid locale identifier"));
    }
    let path = data.join(GLOBAL_PREFS);
    if let Err(err) = crate::safe_path::reject_symlink_ancestors(data, &path) {
        return Err(SimctlOutcome::err(1, err));
    }
    let mut prefs = read_preferences(&path)?;
    let lang = id.replace('_', "-");
    let add_english = !lang.eq_ignore_ascii_case("en-US");
    let mut languages = vec![plist::Value::String(lang)];
    if add_english {
        languages.push(plist::Value::String("en-US".to_owned()));
    }
    prefs.insert(
        "AppleLocale".to_owned(),
        plist::Value::String(id.replace('-', "_")),
    );
    prefs.insert("AppleLanguages".to_owned(), plist::Value::Array(languages));
    let failure = |e| SimctlOutcome::err(1, format!("write {}: {e}", path.display()));
    crate::safe_path::create_dir_all_confined(data, &data.join("Library/Preferences"))
        .map_err(|err| SimctlOutcome::err(1, err))?;
    let temp = path.with_extension(format!("{}.tmp", nonce_tag()));
    let mut bytes = Vec::new();
    plist::Value::Dictionary(prefs)
        .to_writer_binary(&mut bytes)
        .map_err(|e| SimctlOutcome::err(1, format!("encode global preferences: {e}")))?;
    if let Err(e) = fs::write(&temp, bytes).and_then(|()| fs::rename(&temp, &path)) {
        drop(fs::remove_file(temp));
        return Err(failure(e));
    }
    Ok(())
}

pub(crate) fn exec_biometric(
    ctx: &SimctlContext,
    selector: &str,
    action: BiometricAction,
) -> SimctlOutcome {
    let mut args = vec!["biometric".to_owned(), action.op.as_str().to_owned()];
    if matches!(action.op, BiometricOp::Match | BiometricOp::NonMatch) {
        args.push(action.kind.as_str().to_owned());
    }
    let (stdout, _) = match run_appctl(ctx, selector, "biometric", &args) {
        Ok(result) => result,
        Err(out) => return out,
    };
    let text = if action.op == BiometricOp::Status {
        let enrolled = match stdout.trim() {
            "enrolled" => true,
            "unenrolled" => false,
            _ => return SimctlOutcome::err(1, "simctl biometric: malformed status"),
        };
        if action.json {
            format!("{{\"enrolled\":{enrolled}}}\n")
        } else {
            stdout
        }
    } else if action.json {
        "{\"ok\":true}\n".to_owned()
    } else {
        String::new()
    };
    SimctlOutcome::ok_text(text)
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
    with_booted_session(ctx, selector, |session| {
        crate::status_bar::execute(session, action)
    })
}

fn run_appctl(
    ctx: &SimctlContext,
    selector: &str,
    op_label: &str,
    args: &[String],
) -> Result<(String, SessionRecord), SimctlOutcome> {
    let (dev, record, runtimes) = resolve_booted_session(ctx, selector)?;
    let stdout = BootedSession::new(&dev, &record, &runtimes).run(op_label, args)?;
    Ok((stdout, record))
}

pub(crate) fn invoke_appctl(
    record: &SessionRecord,
    appctl: &str,
    op_label: &str,
    args: &[String],
) -> Result<String, SimctlOutcome> {
    match spawn_in_device_with_env(record, appctl, args, &BTreeMap::new()) {
        Ok((0, stdout, _)) => Ok(stdout),
        Ok((code, stdout, stderr)) => Err(appctl_failure_outcome(code, op_label, &stdout, &stderr)),
        Err(err) => Err(SimctlOutcome::err(1, err)),
    }
}

pub(crate) fn stage_log_file(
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

pub(crate) fn nonce_tag() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{nanos}", process::id())
}

pub(crate) fn exec_location(
    ctx: &SimctlContext,
    selector: &str,
    action: &LocationAction,
) -> SimctlOutcome {
    let started;
    let named = matches!(action, LocationAction::Run(_));
    let mut notes = String::new();
    let action = if let LocationAction::StartFromStdin {
        interval_secs,
        speed_mps,
        distance_m,
    } = action
    {
        let waypoints = match read_waypoints(ctx.stdin_bytes.as_deref().unwrap_or_default()) {
            Ok(waypoints) => waypoints,
            Err(err) => return SimctlOutcome::err(EXIT_USAGE, format!("simctl location: {err}")),
        };
        started = LocationAction::Start {
            waypoints,
            interval_secs: interval_secs.clone(),
            speed_mps: speed_mps.clone(),
            distance_m: distance_m.clone(),
        };
        &started
    } else if let LocationAction::Run(name) = action {
        let Some(route) = crate::routes::find(name) else {
            return SimctlOutcome::err(1, format!("Could not find scenario '{name}'"));
        };
        started = route;
        &started
    } else {
        action
    };
    if let LocationAction::Set { lat, lon } = action
        && !on_earth(lat, lon)
    {
        // A Mac takes it as well.
        return with_booted_session(ctx, selector, |_| {
            SimctlOutcome::ok_text(String::new()).with_warnings(&format!(
                "{lat},{lon} is not a place on Earth. The location stays as it was.\n"
            ))
        });
    }
    if let LocationAction::Start { waypoints, .. } = action
        && waypoints.len() < crate::parse_dev::MIN_WAYPOINTS
    {
        return with_booted_session(ctx, selector, |_| too_few_waypoints(waypoints.len()));
    }
    // Apple's tool says this for every route that the caller gives, but not for a named one.
    if let (LocationAction::Start { waypoints, .. }, false) = (action, named) {
        notes = format!("Parsed {} waypoints\n", waypoints.len());
    }
    if *action == LocationAction::List {
        return match resolve_device_and_session(ctx, selector) {
            Ok(_) => SimctlOutcome::ok_text(crate::routes::table()),
            Err((code, err)) => SimctlOutcome::err(code, err),
        };
    }
    let outcome = with_booted_session(ctx, selector, |session| {
        exec_location_resolved(session, action)
    });
    SimctlOutcome {
        stderr: notes + &outcome.stderr,
        ..outcome
    }
}

fn on_earth(lat: &str, lon: &str) -> bool {
    let within = |text: &str, limit: f64| text.parse::<f64>().is_ok_and(|deg| deg.abs() <= limit);
    within(lat, 90.0) && within(lon, 180.0)
}

fn too_few_waypoints(count: usize) -> SimctlOutcome {
    let mut outcome =
        NsError::posix(22).request(FAILED_REQUEST, "Invalid waypoints", "Invalid argument");
    outcome.stderr.insert_str(
        0,
        &format!("Must specify at least two waypoints\nParsed {count} waypoints\n"),
    );
    outcome
}

/// Read one waypoint per line.
fn read_waypoints(input: &[u8]) -> Result<Vec<(String, String)>, String> {
    let text = std::str::from_utf8(input).map_err(|_| "the waypoints are not text")?;
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let waypoints = lines
        .map(|line| {
            crate::parse_dev::split_coord_pair(line)
                .ok_or_else(|| format!("{line:?} is not a waypoint such as 52.5,13.4"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if waypoints.len() < crate::parse_dev::MIN_WAYPOINTS {
        return Err("at least two waypoints are required".to_owned());
    }
    Ok(waypoints)
}

pub(crate) fn exec_location_resolved(
    session: &BootedSession<'_>,
    action: &LocationAction,
) -> SimctlOutcome {
    let args = match action {
        LocationAction::Clear => vec!["location-clear".to_owned()],
        LocationAction::StartFromStdin { .. } | LocationAction::Run(_) | LocationAction::List => {
            return SimctlOutcome::err(EXIT_USAGE, "simctl location: the waypoints were not read");
        }
        LocationAction::Set { lat, lon } => {
            vec!["location-set".to_owned(), lat.clone(), lon.clone()]
        }
        LocationAction::Start {
            waypoints,
            interval_secs,
            speed_mps,
            distance_m,
        } => {
            let mut v = Vec::with_capacity(1 + waypoints.len() * 2);
            v.push("location-start".to_owned());
            for (flag, value) in [
                ("--interval", interval_secs),
                ("--speed", speed_mps),
                ("--distance", distance_m),
            ] {
                if let Some(value) = value {
                    v.extend([flag.to_owned(), value.clone()]);
                }
            }
            for (lat, lon) in waypoints {
                v.push(lat.clone());
                v.push(lon.clone());
            }
            v
        }
    };
    match session.run("location", &args) {
        Ok(_) => SimctlOutcome::ok_text(String::new()),
        Err(out) => out,
    }
}

/// Check a payload as Apple's tool does, and find the app that it is for.
fn push_target(payload: &[u8], bundle_id: Option<&str>) -> Result<String, SimctlOutcome> {
    let json: serde_json::Value = serde_json::from_slice(payload).map_err(|err| {
        NsError::new("NSCocoaErrorDomain", 3840).outcome(&[
            "The data couldn’t be read because it isn’t in the correct format.",
            &format!("The data is not in the correct format: {err}"),
        ])
    })?;
    if payload.len() > MAX_PUSH_BYTES {
        return Err(NsError::posix(28).outcome(&[
            &format!("Payload too large, must be {MAX_PUSH_BYTES} bytes or less"),
            "No space left on device",
        ]));
    }
    if !json.get("aps").is_some_and(serde_json::Value::is_object) {
        let detail = "Notification payload is missing the aps key";
        return Err(NsError::posix(22).request(FAILED_REQUEST, detail, "Invalid argument"));
    }
    bundle_id
        .or_else(|| json.get(PUSH_TARGET)?.as_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            NsError::posix(22).outcome(&[
                &format!(
                    "BundleID was not provided as an argument and payload does not contain '{PUSH_TARGET}' key"
                ),
                "Invalid argument",
            ])
        })
}

fn missing_payload(path: &Path) -> SimctlOutcome {
    let name = path.file_name().unwrap_or_default().display();
    let reason = "No such file or directory";
    NsError::new("NSCocoaErrorDomain", 260).outcome_from(
        &[
            &format!("The file “{name}” couldn’t be opened because there is no such file."),
            "The file doesn’t exist.",
        ],
        NsError::posix(2),
        &[
            &format!("The operation couldn’t be completed. {reason}"),
            reason,
        ],
    )
}

pub(crate) fn exec_push(
    ctx: &SimctlContext,
    selector: &str,
    bundle_id: Option<&str>,
    payload_path: &Path,
) -> SimctlOutcome {
    let bytes = if payload_path == Path::new("-") {
        ctx.stdin_bytes.clone().unwrap_or_default()
    } else {
        match fs::read(payload_path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return missing_payload(payload_path);
            }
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
    let bundle_id = match push_target(&bytes, bundle_id) {
        Ok(bundle_id) => bundle_id,
        Err(refused) => return refused,
    };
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
    let args = ["push".to_owned(), bundle_id.clone(), darwin_path];
    let res = spawn_in_device_with_env(&record, &appctl, &args, &BTreeMap::new());
    drop(fs::remove_file(&host_path));
    match res {
        Ok((0, _, _)) => SimctlOutcome::ok_text(format!("Notification sent to '{bundle_id}'\n")),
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
    with_booted_session(ctx, selector, |session| {
        exec_privacy_resolved(session, action, service, bundle_id)
    })
}

pub(crate) fn exec_privacy_resolved(
    session: &BootedSession<'_>,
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
    match session.run("privacy", &args) {
        Ok(_) => SimctlOutcome::ok_text(String::new()),
        // The guest doesn't know this service.
        Err(out) if out.exit_code == APPCTL_USAGE => NsError::posix(1).request(
            FAILED_REQUEST,
            "Failed to set access",
            "Operation not permitted",
        ),
        Err(out) => out,
    }
}

/// Apple's tool explains each file on a line of its own, and then says this, also for a stopped device.
fn addmedia_failure(details: &str) -> SimctlOutcome {
    let mut outcome = NsError::new("com.apple.CoreSimulator.LaunchdSimError", 133)
        .outcome(&["Multiple errors were returned; see stderr"]);
    outcome.stderr.insert_str(0, details);
    outcome
}

pub(crate) fn exec_addmedia(
    ctx: &SimctlContext,
    selector: &str,
    paths: &[PathBuf],
) -> SimctlOutcome {
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(t) => t,
        Err(out) if out.exit_code == EXIT_INVALID_STATE => return addmedia_failure(""),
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
                return addmedia_failure(&format!(
                    "Failed to import '{}', error {err}\n\n",
                    p.display()
                ));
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
    let failures = import_media(&record, &appctl, paths, &args);
    cleanup_staged(&staged_host);
    match failures {
        Ok(details) if details.is_empty() => SimctlOutcome::ok_text(String::new()),
        Ok(details) => addmedia_failure(&details),
        Err(err) => SimctlOutcome::err(1, err),
    }
}

/// Import all files at once. Photos takes all or none, so after a failure each one is tried alone.
///
/// Returns a line for each file that failed. `args` holds the verb and the staged copies of `paths`.
fn import_media(
    record: &SessionRecord,
    appctl: &str,
    paths: &[PathBuf],
    args: &[String],
) -> Result<String, String> {
    let import = |args: &[String]| -> Result<Option<String>, String> {
        let (code, stdout, stderr) =
            spawn_in_device_with_env(record, appctl, args, &BTreeMap::new())?;
        let detail = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        Ok((code != 0).then_some(detail))
    };
    let mut details = String::new();
    let Some(failure) = import(args)? else {
        return Ok(details);
    };
    let Some((verb, copies)) = args.split_first() else {
        return Ok(failure);
    };
    for (path, copy) in paths.iter().zip(copies) {
        let failure = if paths.len() == 1 {
            Some(failure.clone())
        } else {
            import(&[verb.clone(), copy.clone()])?
        };
        let Some(failure) = failure else { continue };
        // iOS's "invalid resource", in the words of Apple's tool.
        let reason = if failure.contains("PHPhotosErrorDomain Code=3302") {
            "[NSPOSIXErrorDomain] 22: The operation couldn’t be completed. File type unsupported."
        } else {
            failure.trim()
        };
        push_fmt(
            &mut details,
            format_args!("Failed to import '{}', error {reason}\n\n", path.display()),
        );
    }
    Ok(details)
}

fn cleanup_staged(paths: &[PathBuf]) {
    for p in paths {
        drop(fs::remove_file(p));
    }
}

pub(crate) fn exec_log(
    ctx: &SimctlContext,
    selector: &str,
    action: &LogAction,
    stream_stdio: bool,
) -> SimctlOutcome {
    let (dev, _maybe_rec, _state, _runtimes) = match resolve_device_and_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let layout = device_layout(&ctx.paths, &dev.udid);
    let dirs = [
        (layout.host_logs_dir, 0),
        (layout.logs_dir, 0),
        (
            layout.data_dir.join("Library/Logs/DiagnosticReports"),
            MAX_REPORT_DEPTH,
        ),
    ];
    let raw = match action {
        LogAction::Show { predicate, .. } | LogAction::Stream { predicate, .. } => predicate,
    };
    let filter = match Predicate::parse(raw.as_deref()) {
        Ok(expr) => expr,
        Err(err) => return SimctlOutcome::err(EXIT_USAGE, err.to_string()),
    };
    let text = match action {
        LogAction::Show { last, .. } => {
            collect_matching_log_lines(&dirs, &filter, parse_last_line_cap(last.as_deref()))
        }
        LogAction::Stream { timeout_secs, .. } => {
            let dur = Duration::from_secs(timeout_secs.unwrap_or(LOG_STREAM_DEFAULT_SECS));
            if stream_stdio {
                tail_matching_log_lines_with_sink(&dirs, &filter, dur, &mut |chunk| {
                    use std::io::Write as _;
                    let mut out = std::io::stdout().lock();
                    drop(out.write_all(chunk.as_bytes()));
                    drop(out.flush());
                });
                String::new()
            } else {
                tail_matching_log_lines(&dirs, &filter, dur)
            }
        }
    };
    SimctlOutcome::ok_text(text)
}

const MAX_REPORT_DEPTH: usize = 8;

fn parse_last_line_cap(last: Option<&str>) -> usize {
    let Some(raw) = last else { return 200 };
    if let Ok(n) = raw.parse::<usize>() {
        return n.clamp(1, 10_000);
    }
    200
}

impl Predicate {
    fn matches(&self, line: &str) -> bool {
        if let Self::Plain(text) = self {
            return text.is_empty() || line.to_lowercase().contains(text);
        }
        let record = serde_json::from_str::<serde_json::Value>(line).ok();
        self.evaluate(line, record.as_ref())
    }

    fn evaluate(&self, line: &str, record: Option<&serde_json::Value>) -> bool {
        match self {
            Self::Plain(text) => line.to_lowercase().contains(text),
            Self::Any(items) => items.iter().any(|p| p.evaluate(line, record)),
            Self::All(items) => items.iter().all(|p| p.evaluate(line, record)),
            Self::Not(inner) => !inner.evaluate(line, record),
            Self::Compare {
                field,
                contains,
                options,
                value,
            } => {
                let Some(actual) = log_field(line, record, field) else {
                    return false;
                };
                let actual = fold_text(actual, options);
                let expected = fold_text(value, options);
                if *contains {
                    actual.contains(&expected)
                } else {
                    actual == expected
                }
            }
        }
    }
}

fn log_field<'a>(
    line: &'a str,
    record: Option<&'a serde_json::Value>,
    field: &str,
) -> Option<&'a str> {
    if let Some(json) = record {
        let get = |key: &str| json.get(key)?.as_str();
        return get(field).or_else(|| match field {
            "process" => get("procName")
                .or_else(|| get("app_name"))
                .or_else(|| get("processImagePath")?.rsplit('/').next()),
            "eventMessage" | "composedMessage" => get("message"),
            _ => None,
        });
    }
    if let Some(value) = text_log_value(line, field) {
        return Some(value);
    }
    match field {
        "process" => {
            let mut words = line.split_whitespace();
            let name = words
                .find_map(|word| {
                    let (name, pid) = word.split_once('[')?;
                    (!name.is_empty() && pid.starts_with(|c: char| c.is_ascii_digit()))
                        .then_some(name)
                })
                .or_else(|| line.split_whitespace().next())?;
            Some(name.trim_matches(['[', ']', ':']))
        }
        "subsystem" | "category" => {
            let (system, category) = line.split('[').skip(1).find_map(|tail| {
                let (system, category) = tail.split_once(']')?.0.split_once(':')?;
                (!system.starts_with(|c: char| c.is_ascii_digit())).then_some((system, category))
            })?;
            Some(if field == "subsystem" {
                system
            } else {
                category
            })
        }
        "eventMessage" | "composedMessage" => Some(line),
        _ => None,
    }
}

fn text_log_value<'a>(line: &'a str, field: &str) -> Option<&'a str> {
    for (offset, _) in line.match_indices(field) {
        if !line.get(..offset)?.ends_with(char::is_whitespace) && offset != 0 {
            continue;
        }
        let Some(value) = line.get(offset..)?.strip_prefix(field)?.strip_prefix('=') else {
            continue;
        };
        if let Some(tail) = value.strip_prefix('"') {
            return tail.split_once('"').map(|(text, _)| text);
        }
        if matches!(field, "eventMessage" | "composedMessage") {
            return Some(value);
        }
        return value.split_whitespace().next();
    }
    None
}

fn fold_text(text: &str, options: &str) -> String {
    let text = if options.contains('c') {
        text.to_lowercase()
    } else {
        text.to_owned()
    };
    if !options.contains('d') || text.is_ascii() {
        return text;
    }
    // Fold combining marks and common precomposed Latin characters.
    text.chars()
        .filter(|c| !matches!(c, '\u{300}'..='\u{36f}'))
        .map(|c| {
            let base = match c {
                'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'Á' | 'À' | 'Â' | 'Ä' | 'Ã' | 'Å' => {
                    'a'
                }
                'ç' | 'Ç' => 'c',
                'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'e',
                'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'i',
                'ñ' | 'Ñ' => 'n',
                'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'Ó' | 'Ò' | 'Ô' | 'Ö' | 'Õ' => 'o',
                'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'u',
                'ý' | 'ÿ' | 'Ý' | 'Ÿ' => 'y',
                _ => return c,
            };
            if c.is_uppercase() {
                base.to_ascii_uppercase()
            } else {
                base
            }
        })
        .collect()
}

fn gather_log_files(dirs: &[(PathBuf, usize)]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = dirs.to_vec();
    while let Some((dir, depth)) = pending.pop() {
        if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && depth > 0 {
                pending.push((entry.path(), depth - 1));
            } else if kind.is_file() && !entry.file_name().to_string_lossy().starts_with("stage-") {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    files
}

fn read_log_slice(mut file: fs::File, start: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(MAX_LOG_READ_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn log_label(path: &Path) -> &str {
    path.file_name().and_then(|s| s.to_str()).unwrap_or("log")
}

fn collect_matching_log_lines(
    dirs: &[(PathBuf, usize)],
    filter: &Predicate,
    max_lines: usize,
) -> String {
    // Walk backwards to bound both retained history and the idle stream fallback.
    let mut matched = Vec::new();
    let mut remaining = MAX_LOG_STREAM_OUTPUT_BYTES;
    'files: for path in gather_log_files(dirs).into_iter().rev() {
        let label = log_label(&path);
        let Ok(bytes) = fs::File::open(&path).and_then(|file| {
            let start = file.metadata()?.len().saturating_sub(MAX_LOG_READ_BYTES);
            read_log_slice(file, start)
        }) else {
            continue;
        };
        for line in String::from_utf8_lossy(&bytes).lines().rev() {
            if !filter.matches(line) {
                continue;
            }
            let size = label.len() + line.len() + 4;
            if size > remaining {
                break 'files;
            }
            matched.push(format!("[{label}] {line}\n"));
            remaining -= size;
            if matched.len() == max_lines {
                break 'files;
            }
        }
    }
    matched.reverse();
    matched.concat()
}

struct LogOffset {
    inode: u64,
    position: u64,
}

fn tail_matching_log_lines(
    dirs: &[(PathBuf, usize)],
    filter: &Predicate,
    duration: Duration,
) -> String {
    let mut out = String::new();
    tail_matching_log_lines_with_sink(dirs, filter, duration, &mut |chunk| {
        out.push_str(chunk);
    });
    out
}

fn tail_matching_log_lines_with_sink(
    dirs: &[(PathBuf, usize)],
    filter: &Predicate,
    duration: Duration,
    on_chunk: &mut dyn FnMut(&str),
) {
    let started = Instant::now();
    poll_matching_log_lines(
        dirs,
        filter,
        duration,
        on_chunk,
        || started.elapsed(),
        thread::sleep,
    );
}

fn poll_matching_log_lines(
    dirs: &[(PathBuf, usize)],
    filter: &Predicate,
    duration: Duration,
    on_chunk: &mut dyn FnMut(&str),
    elapsed: impl Fn() -> Duration,
    mut sleep: impl FnMut(Duration),
) {
    let mut offsets = BTreeMap::new();
    let mut emitted_bytes = 0usize;
    let mut changed = false;
    for path in gather_log_files(dirs) {
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_file()
        {
            offsets.insert(
                path,
                LogOffset {
                    inode: meta.ino(),
                    position: meta.len(),
                },
            );
        }
    }
    while elapsed() < duration {
        for path in gather_log_files(dirs) {
            let mut chunk = String::new();
            let res = append_matching_tail(&path, &mut offsets, filter, emitted_bytes, &mut chunk);
            if !chunk.is_empty() {
                emitted_bytes = emitted_bytes.saturating_add(chunk.len());
                on_chunk(&chunk);
            }
            match res {
                TailUpdate::Idle => {}
                TailUpdate::Changed => changed = true,
                TailUpdate::Full => return,
            }
        }
        sleep(LOG_POLL_INTERVAL);
    }
    if !changed {
        let fallback = collect_matching_log_lines(dirs, filter, 50);
        if !fallback.is_empty() {
            on_chunk(&fallback);
        }
    }
}

enum TailUpdate {
    Idle,
    Changed,
    Full,
}

fn append_matching_tail(
    path: &Path,
    offsets: &mut BTreeMap<PathBuf, LogOffset>,
    filter: &Predicate,
    emitted_bytes: usize,
    out: &mut String,
) -> TailUpdate {
    let Ok(file) = fs::File::open(path) else {
        return TailUpdate::Idle;
    };
    let Ok(meta) = file.metadata() else {
        return TailUpdate::Idle;
    };
    let inode = meta.ino();
    let old = offsets.get(path);
    if old.is_some_and(|old| old.inode == inode && old.position == meta.len()) {
        return TailUpdate::Idle;
    }
    let prev = old
        .filter(|old| old.inode == inode && old.position <= meta.len())
        .map_or(0, |old| old.position);
    let Ok(bytes) = read_log_slice(file, prev) else {
        return TailUpdate::Idle;
    };
    let position = prev + bytes.len() as u64;
    offsets.insert(path.to_path_buf(), LogOffset { inode, position });
    let label = log_label(path);
    for line in String::from_utf8_lossy(&bytes).lines() {
        if filter.matches(line) {
            let used = emitted_bytes.saturating_add(out.len());
            if label.len() + line.len() + 4 > MAX_LOG_STREAM_OUTPUT_BYTES.saturating_sub(used) {
                return TailUpdate::Full;
            }
            out.push('[');
            out.push_str(label);
            out.push_str("] ");
            out.push_str(line);
            out.push('\n');
        }
    }
    TailUpdate::Changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_limits_file_reads_and_includes_labels_in_output_budget() {
        let uuid = crate::store::generate_uuid_v4_upper().unwrap();
        let root = PathBuf::from(format!("/tmp/xsim-log-{uuid}"));
        fs::create_dir(&root).unwrap();
        let path = root.join("a");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_LOG_READ_BYTES + 1).unwrap();
        let bytes = read_log_slice(fs::File::open(&path).unwrap(), 0).unwrap();
        assert_eq!(bytes.len() as u64, MAX_LOG_READ_BYTES);

        let mut offsets = BTreeMap::new();
        let mut out = "x".repeat(MAX_LOG_STREAM_OUTPUT_BYTES - "[a] ok\n".len());
        fs::write(&path, b"ok\nextra\n").unwrap();
        let filter = Predicate::Plain(String::new());
        let update = append_matching_tail(&path, &mut offsets, &filter, 0, &mut out);
        assert!(matches!(update, TailUpdate::Full));
        assert_eq!(out.len(), MAX_LOG_STREAM_OUTPUT_BYTES);
        assert!(out.ends_with("[a] ok\n"));
        fs::remove_dir_all(root).unwrap();
    }

    fn health_sample(frames: u64, orientation: &str) -> ServeHealth {
        health_sample_black(frames, orientation, Some(0), Some(0))
    }

    fn health_sample_black(
        frames: u64,
        orientation: &str,
        frame_black_top_pct: Option<u8>,
        frame_black_bottom_pct: Option<u8>,
    ) -> ServeHealth {
        ServeHealth {
            ok: true,
            frames_received: frames,
            input_connected: true,
            orientation: Some(orientation.to_owned()),
            frame_black_top_pct,
            frame_black_bottom_pct,
            frame_black_corners_pct: Some(0),
            frame_black_edge_max_pct: Some(0),
        }
    }

    fn health_sample_frame_stats(
        frames: u64,
        orientation: &str,
        stats: (u8, u8, u8, u8),
    ) -> ServeHealth {
        ServeHealth {
            ok: true,
            frames_received: frames,
            input_connected: true,
            orientation: Some(orientation.to_owned()),
            frame_black_top_pct: Some(stats.0),
            frame_black_bottom_pct: Some(stats.1),
            frame_black_corners_pct: Some(stats.2),
            frame_black_edge_max_pct: Some(stats.3),
        }
    }

    #[test]
    fn orientation_settle_skips_true_noop() {
        let before = health_sample(100, "landscape-left");
        let mut sleeps = 0usize;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-left",
            DEFAULT_ORIENTATION_SETTLE,
            || Some(health_sample(100, "landscape-left")),
            |_| sleeps = sleeps.saturating_add(1),
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        assert_eq!(sleeps, 0);
    }

    #[test]
    fn orientation_settle_waits_for_burst_then_quiescence() {
        let before = health_sample(100, "portrait");
        // Initial burst (120->146), a 720ms mid-rotation pause (6 flat reads),
        // a second relayout burst (170->204), and 17 stable quiescence polls at 204.
        let sequence = [120_u64, 146, 146, 146, 146, 146, 146, 146, 170, 204];
        let mut idx = 0usize;
        let mut sleeps = 0usize;
        let mut last_seen = 0_u64;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-left",
            DEFAULT_ORIENTATION_SETTLE,
            || {
                let frames = sequence.get(idx).copied().unwrap_or(204);
                idx = idx.saturating_add(1);
                last_seen = frames;
                Some(health_sample(frames, "portrait"))
            },
            |_| sleeps = sleeps.saturating_add(1),
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        assert_eq!(last_seen, 204);
        assert_eq!(sleeps, 26);
    }

    #[test]
    fn orientation_settle_waits_min_duration_when_no_frames_arrive() {
        let before = health_sample(200, "portrait");
        let mut sleeps = 0usize;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-right",
            DEFAULT_ORIENTATION_SETTLE,
            || Some(health_sample(200, "portrait")),
            |_| sleeps = sleeps.saturating_add(1),
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        // 120ms * 17 = 2040ms >= min_wait_no_frames (2040ms) and stable_polls=17 >= 17.
        assert_eq!(sleeps, 17);
    }

    #[test]
    fn orientation_settle_holds_through_half_black_relayout_pause() {
        let before = health_sample_black(100, "portrait", Some(0), Some(0));
        let mut idx = 0usize;
        let mut sleeps = 0usize;
        let mut last_seen = 0_u64;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-left",
            DEFAULT_ORIENTATION_SETTLE,
            || {
                let sample = if idx == 0 {
                    health_sample_black(120, "portrait", Some(0), Some(100))
                } else if idx <= 20 {
                    health_sample_black(146, "portrait", Some(7), Some(100))
                } else {
                    health_sample_black(204, "portrait", Some(0), Some(0))
                };
                idx = idx.saturating_add(1);
                last_seen = sample.frames_received;
                Some(sample)
            },
            |_| sleeps = sleeps.saturating_add(1),
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        assert_eq!(last_seen, 204);
        assert_eq!(sleeps, 38);
    }

    #[test]
    fn orientation_settle_does_not_stall_on_native_dark_screen() {
        let before = health_sample_black(200, "portrait", Some(98), Some(98));
        let mut sleeps = 0usize;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-right",
            DEFAULT_ORIENTATION_SETTLE,
            || Some(health_sample_black(200, "portrait", Some(98), Some(100))),
            |_| sleeps = sleeps.saturating_add(1),
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        assert_eq!(sleeps, 17);
    }

    #[test]
    fn orientation_settle_honors_max_wait_on_continuous_frames() {
        let before = health_sample(10, "portrait");
        let mut frames = 10_u64;
        let mut elapsed = Duration::ZERO;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-left",
            DEFAULT_ORIENTATION_SETTLE,
            || {
                frames = frames.saturating_add(1);
                Some(health_sample(frames, "portrait"))
            },
            |d| elapsed = elapsed.saturating_add(d),
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        assert!(elapsed >= DEFAULT_ORIENTATION_SETTLE.max_wait);
        assert!(
            elapsed
                < DEFAULT_ORIENTATION_SETTLE.max_wait + DEFAULT_ORIENTATION_SETTLE.poll_interval
        );
    }

    #[test]
    fn orientation_settle_returns_immediately_when_probe_unavailable() {
        let before = health_sample(50, "portrait");
        let mut sleeps = 0usize;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-left",
            DEFAULT_ORIENTATION_SETTLE,
            || None,
            |_| sleeps = sleeps.saturating_add(1),
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        assert_eq!(sleeps, 0);
    }

    #[test]
    fn orientation_settle_extends_past_max_wait_and_clears_slow_blackout() {
        let before = health_sample_black(100, "portrait", Some(0), Some(0));
        let mut idx = 0usize;
        let mut elapsed = Duration::ZERO;
        let mut last_seen = 0_u64;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-left",
            DEFAULT_ORIENTATION_SETTLE,
            || {
                let sample = if idx <= 110 {
                    // Slow frames trickle (+1 every 4 polls) past 10.5s max_wait at (6, 99).
                    let frames = 120_u64.saturating_add(u64::try_from(idx / 4).unwrap_or(0));
                    health_sample_black(frames, "portrait", Some(6), Some(99))
                } else {
                    health_sample_black(204, "portrait", Some(0), Some(0))
                };
                idx = idx.saturating_add(1);
                last_seen = sample.frames_received;
                Some(sample)
            },
            |d| elapsed = elapsed.saturating_add(d),
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        assert_eq!(last_seen, 204);
        assert!(elapsed > DEFAULT_ORIENTATION_SETTLE.max_wait);
        assert!(elapsed < DEFAULT_ORIENTATION_SETTLE.blackout_max_wait);
    }

    #[test]
    fn orientation_settle_reports_persisted_blackout_on_stall() {
        let before = health_sample_black(100, "portrait", Some(0), Some(0));
        let mut elapsed = Duration::ZERO;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-left",
            DEFAULT_ORIENTATION_SETTLE,
            || Some(health_sample_black(146, "portrait", Some(6), Some(99))),
            |d| elapsed = elapsed.saturating_add(d),
        );
        assert_eq!(outcome, OrientationSettleOutcome::BlackoutPersisted);
        assert!(elapsed >= DEFAULT_ORIENTATION_SETTLE.max_wait);
        assert!(elapsed < DEFAULT_ORIENTATION_SETTLE.blackout_max_wait);
    }

    #[test]
    fn recovery_detour_picks_distinct_orientation() {
        for orient in [
            UiOrientation::Portrait,
            UiOrientation::PortraitUpsideDown,
            UiOrientation::LandscapeLeft,
            UiOrientation::LandscapeRight,
        ] {
            let detour = recovery_detour_orientation(orient);
            assert_ne!(detour, orient.as_str());
        }
    }

    #[test]
    fn orientation_settle_holds_through_rounded_corner_transition() {
        let before = health_sample_frame_stats(100, "portrait", (0, 0, 0, 0));
        let mut idx = 0usize;
        let mut last_seen = 0_u64;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "landscape-left",
            DEFAULT_ORIENTATION_SETTLE,
            || {
                let sample = if idx <= 25 {
                    health_sample_frame_stats(146, "portrait", (0, 0, 100, 10))
                } else {
                    health_sample_frame_stats(204, "portrait", (0, 0, 0, 0))
                };
                idx = idx.saturating_add(1);
                last_seen = sample.frames_received;
                Some(sample)
            },
            |_| {},
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        assert_eq!(last_seen, 204);
    }

    #[test]
    fn orientation_settle_holds_through_status_bar_black_rect() {
        let before = health_sample_frame_stats(100, "landscape-right", (0, 0, 0, 1));
        let mut idx = 0usize;
        let mut last_seen = 0_u64;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before),
            "portrait",
            DEFAULT_ORIENTATION_SETTLE,
            || {
                let sample = if idx <= 25 {
                    health_sample_frame_stats(146, "landscape-right", (7, 0, 0, 98))
                } else {
                    health_sample_frame_stats(204, "landscape-right", (0, 0, 0, 1))
                };
                idx = idx.saturating_add(1);
                last_seen = sample.frames_received;
                Some(sample)
            },
            |_| {},
        );
        assert_eq!(outcome, OrientationSettleOutcome::Settled);
        assert_eq!(last_seen, 204);
    }

    #[test]
    fn orientation_settle_stalled_edge_rect_triggers_recovery_and_dark_mode_skips() {
        let before_light = health_sample_frame_stats(100, "landscape-right", (0, 0, 0, 1));
        let mut elapsed = Duration::ZERO;
        let outcome = wait_for_orientation_quiescence_with(
            Some(&before_light),
            "portrait",
            DEFAULT_ORIENTATION_SETTLE,
            || {
                Some(health_sample_frame_stats(
                    146,
                    "landscape-right",
                    (7, 0, 0, 98),
                ))
            },
            |d| elapsed = elapsed.saturating_add(d),
        );
        assert_eq!(outcome, OrientationSettleOutcome::BlackoutPersisted);
        assert!(elapsed >= DEFAULT_ORIENTATION_SETTLE.max_wait);
        assert!(elapsed < DEFAULT_ORIENTATION_SETTLE.blackout_max_wait);

        let before_dark = health_sample_frame_stats(200, "landscape-right", (95, 95, 100, 96));
        let mut sleeps = 0usize;
        let dark_outcome = wait_for_orientation_quiescence_with(
            Some(&before_dark),
            "portrait",
            DEFAULT_ORIENTATION_SETTLE,
            || {
                Some(health_sample_frame_stats(
                    200,
                    "landscape-right",
                    (95, 95, 100, 98),
                ))
            },
            |_| sleeps = sleeps.saturating_add(1),
        );
        assert_eq!(dark_outcome, OrientationSettleOutcome::Settled);
        assert_eq!(sleeps, 17);
    }

    #[test]
    fn a_push_needs_an_app_and_a_valid_payload() {
        let named = br#"{"aps":{},"Simulator Target Bundle":"in.file"}"#;
        assert_eq!(push_target(named, None).unwrap(), "in.file");
        assert_eq!(push_target(named, Some("argument")).unwrap(), "argument");
        let filled = |length: usize| {
            let empty = r#"{"aps":{"alert":""}}"#.len();
            format!(r#"{{"aps":{{"alert":"{}"}}}}"#, "x".repeat(length - empty))
        };
        assert!(push_target(filled(4096).as_bytes(), Some("a")).is_ok());
        assert!(push_target(filled(4097).as_bytes(), Some("a")).is_err());
        for bad in [&b"{"[..], b"[]", b"{}", br#"{"aps":1}"#] {
            assert!(push_target(bad, Some("a")).is_err());
        }
        assert!(push_target(br#"{"aps":{}}"#, None).is_err());
    }

    #[test]
    fn waypoints_are_read_from_lines() {
        let point = |lat: &str, lon: &str| (lat.to_owned(), lon.to_owned());
        assert_eq!(
            read_waypoints(b"1,2\r\n\n 3.5, -4 \n").unwrap(),
            [point("1", "2"), point("3.5", "-4")]
        );
        for bad in [&b""[..], b"1,2", b"1,2\nhere", b"1,2\n\xff"] {
            assert!(read_waypoints(bad).is_err());
        }
    }

    #[test]
    fn tail_matching_log_lines_streams_increments_before_timeout() {
        use std::io::Write as _;

        let uuid = crate::store::generate_uuid_v4_upper().unwrap();
        let root = PathBuf::from(format!("/tmp/xsim-tail-{uuid}"));
        fs::create_dir_all(&root).unwrap();
        let log_file = root.join("daemon.log");
        fs::write(&log_file, "initial-ignored\n").unwrap();

        let elapsed = std::cell::Cell::new(Duration::ZERO);
        let mut received = Vec::new();
        let mut writer = fs::OpenOptions::new().append(true).open(log_file).unwrap();
        poll_matching_log_lines(
            &[(root.clone(), 0)],
            &Predicate::parse(Some("hello")).unwrap(),
            Duration::from_millis(300),
            &mut |chunk| received.push((elapsed.get(), chunk.to_owned())),
            || elapsed.get(),
            |delay| {
                assert_eq!(delay, Duration::from_millis(100));
                elapsed.set(elapsed.get() + delay);
                writeln!(writer, "hello at {}", elapsed.get().as_millis()).unwrap();
            },
        );
        assert_eq!(elapsed.get(), Duration::from_millis(300));
        assert_eq!(
            received,
            [
                (
                    Duration::from_millis(100),
                    "[daemon.log] hello at 100\n".to_owned()
                ),
                (
                    Duration::from_millis(200),
                    "[daemon.log] hello at 200\n".to_owned()
                ),
            ]
        );
        assert!(fs::remove_dir_all(&root).is_ok());
    }
}
