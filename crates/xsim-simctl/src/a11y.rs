#![forbid(unsafe_code)]
//! Semantic accessibility snapshot, diffing, WCAG 2.1/target-size audit, and pure-Rust OCR.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::a11y_ocr::{
    BoundsPx, OcrRegion, RgbaImage, contrast_ratio_from_luminance, decode_png_rgba,
    estimate_region_contrast, extract_ocr_regions, extract_ocr_regions_in_bounds, glyph_bitmap_5x7,
    recognize_region_text, relative_luminance, srgb_channel_linear,
};
use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, resolve_booted_session};
use crate::session::{a11y_snapshot_get, unix_http_get, unix_http_post};
use crate::store::{SessionRecord, device_layout};
use crate::{EXIT_INVALID_STATE, EXIT_USAGE, SimctlCommand, SimctlParseError};

const DEFAULT_SCALE_MILLI: u32 = 3000;
const MIN_HIT_TARGET_PT: f64 = 44.0;
const MIN_CONTRAST_NORMAL: f64 = 4.5;
const MIN_CONTRAST_LARGE: f64 = 3.0;
const DEFAULT_SCREEN_W_PX: u32 = 1170;
const DEFAULT_SCREEN_H_PX: u32 = 2532;
const TAP_SETTLE: Duration = Duration::from_millis(250);
const WAIT_DEFAULT: Duration = Duration::from_secs(10);
const WAIT_LIMIT: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const MAX_BASIS_POINTS: u32 = 10_000;

/// Parsed `simctl a11y` subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum A11yAction {
    Snapshot {
        device: String,
        tree_path: Option<PathBuf>,
        screenshot_path: Option<PathBuf>,
        out_path: Option<PathBuf>,
        ocr: bool,
        scale_milli: u32,
        text: bool,
        json: bool,
    },
    Diff {
        prev_path: PathBuf,
        next_or_device: String,
        tree_path: Option<PathBuf>,
        screenshot_path: Option<PathBuf>,
        scale_milli: u32,
        json: bool,
    },
    Audit {
        target: String,
        tree_path: Option<PathBuf>,
        screenshot_path: Option<PathBuf>,
        scale_milli: u32,
        strict: bool,
        json: bool,
    },
    Ocr {
        target: String,
        json: bool,
    },
    Tap(TapArgs),
    Wait {
        device: String,
        text: String,
        timeout: Duration,
        interval: Duration,
        ocr: bool,
        json: bool,
    },
}

/// Input source and independent post-tap capture options.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TapArgs {
    device: String,
    target: String,
    label: bool,
    snapshot_path: Option<PathBuf>,
    tree_path: Option<PathBuf>,
    screenshot_path: Option<PathBuf>,
    scale_milli: u32,
    ocr: bool,
    output: TapOutput,
}

impl TapArgs {
    pub(crate) fn device(&self) -> &str {
        &self.device
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TapOutput {
    #[default]
    Text,
    Json,
    Snapshot,
}

/// Point-space bounding rectangle (`px / scale`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BoundsPt {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Optional explicit sRGB RGBA color tuple for node text/background audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgbaColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

/// Raw accessibility element parsed from a native or fixture JSON tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawA11yNode {
    #[serde(default, alias = "type", alias = "ax_role")]
    pub role: String,
    #[serde(default, alias = "title", alias = "name")]
    pub label: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default, alias = "ax_identifier")]
    pub identifier: Option<String>,
    #[serde(default)]
    pub hint: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub interactive: Option<bool>,
    #[serde(default)]
    pub traits: Vec<String>,
    #[serde(default, alias = "bounds")]
    pub frame: Option<BoundsPx>,
    #[serde(default)]
    pub x: Option<u32>,
    #[serde(default)]
    pub y: Option<u32>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub fg_rgba: Option<RgbaColor>,
    #[serde(default)]
    pub bg_rgba: Option<RgbaColor>,
    #[serde(default)]
    pub children: Vec<RawA11yNode>,
}

const fn default_true() -> bool {
    true
}

/// Flattened, deterministic accessibility node with stable `@eN` ref.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct A11yNode {
    pub ref_id: String,
    pub role: String,
    pub label: String,
    pub value: Option<String>,
    pub identifier: Option<String>,
    pub hint: Option<String>,
    pub enabled: bool,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default)]
    pub traits: Vec<String>,
    pub bounds_px: BoundsPx,
    pub bounds_pt: BoundsPt,
    #[serde(default)]
    pub depth: usize,
    pub ocr_text: Option<String>,
    pub wcag_contrast: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg_rgba: Option<RgbaColor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_rgba: Option<RgbaColor>,
}

/// Complete semantic accessibility + OCR UI snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct A11ySnapshot {
    pub schema: String,
    #[serde(default)]
    pub rev: String,
    pub source: String,
    pub device_udid: String,
    pub screen_width_px: u32,
    pub screen_height_px: u32,
    pub scale: f64,
    pub nodes: Vec<A11yNode>,
    #[serde(default)]
    pub ocr_regions: Vec<OcrRegion>,
    #[serde(flatten)]
    pub metadata: BTreeMap<String, Value>,
}

/// Node property change reported by [`diff_snapshots`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yNodeDelta {
    pub ref_id: String,
    pub role: String,
    pub label: String,
    pub field: String,
    pub before: String,
    pub after: String,
}

/// Structural diff between two accessibility snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct A11yDiffReport {
    pub changed: bool,
    pub prev_rev: String,
    pub next_rev: String,
    pub added: Vec<A11yNode>,
    pub removed: Vec<A11yNode>,
    pub modified: Vec<A11yNodeDelta>,
}

/// Accessibility audit issue severity (`"error"` or `"warning"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditSeverity {
    Error,
    Warning,
}

/// Single accessibility or WCAG compliance finding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct A11yAuditIssue {
    pub ref_id: String,
    pub rule: String,
    pub severity: AuditSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
}

/// Complete WCAG 2.1 contrast, label, and hit-target audit summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct A11yAuditReport {
    pub schema: String,
    pub rev: String,
    pub passed: bool,
    pub strict: bool,
    pub checked_nodes: usize,
    pub error_count: usize,
    pub warning_count: usize,
    pub issues: Vec<A11yAuditIssue>,
}

/// Parse `simctl a11y <snapshot|diff|audit|ocr|tap|wait> ...`.
///
/// # Errors
/// Returns [`SimctlParseError`] on missing action or invalid flags.
pub fn parse_a11y(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((action, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "a11y",
            arg: "<snapshot|diff|audit|ocr|tap|wait>",
        });
    };
    let parsed = match action.as_str() {
        "snapshot" => parse_a11y_snapshot(rest)?,
        "diff" => parse_a11y_diff(rest)?,
        "audit" => parse_a11y_audit(rest)?,
        "ocr" => parse_a11y_ocr(rest)?,
        "tap" => parse_a11y_tap(rest)?,
        "wait" => parse_a11y_wait(rest)?,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "a11y",
                flag: action.clone(),
            });
        }
    };
    Ok(SimctlCommand::A11y { action: parsed })
}

fn parse_a11y_snapshot(args: &[String]) -> Result<A11yAction, SimctlParseError> {
    let mut device: Option<String> = None;
    let mut tree_path = None;
    let mut screenshot_path = None;
    let mut out_path = None;
    let mut ocr = false;
    let mut scale_milli = DEFAULT_SCALE_MILLI;
    let mut text = false;
    let mut json = false;
    let mut i = 0_usize;
    while i < args.len() {
        let tok = args.get(i).map_or_default(String::as_str);
        match tok {
            "--tree" => {
                i += 1;
                tree_path = Some(PathBuf::from(req_next(args, i, "a11y snapshot", "--tree")?));
            }
            "--screenshot" => {
                i += 1;
                screenshot_path = Some(PathBuf::from(req_next(
                    args,
                    i,
                    "a11y snapshot",
                    "--screenshot",
                )?));
            }
            "--out" | "-o" => {
                i += 1;
                out_path = Some(PathBuf::from(req_next(args, i, "a11y snapshot", "-o")?));
            }
            "--scale" => {
                i += 1;
                scale_milli =
                    parse_scale_milli_arg(req_next(args, i, "a11y snapshot", "--scale")?)?;
            }
            "--ocr" => ocr = true,
            "--text" => text = true,
            "-j" | "--json" => json = true,
            _ if tok.starts_with('-') => {
                return Err(unknown_a11y_flag("a11y snapshot", tok));
            }
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(unknown_a11y_flag("a11y snapshot", tok)),
        }
        i += 1;
    }
    let Some(device) = device else {
        return Err(missing_a11y_arg("a11y snapshot", "<device>"));
    };
    Ok(A11yAction::Snapshot {
        device,
        tree_path,
        screenshot_path,
        out_path,
        ocr,
        scale_milli,
        text,
        json,
    })
}

fn parse_a11y_diff(args: &[String]) -> Result<A11yAction, SimctlParseError> {
    let mut prev_path: Option<PathBuf> = None;
    let mut next_or_device: Option<String> = None;
    let mut tree_path = None;
    let mut screenshot_path = None;
    let mut scale_milli = DEFAULT_SCALE_MILLI;
    let mut json = false;
    let mut i = 0_usize;
    while i < args.len() {
        let tok = args.get(i).map_or_default(String::as_str);
        match tok {
            "--tree" => {
                i += 1;
                tree_path = Some(PathBuf::from(req_next(args, i, "a11y diff", "--tree")?));
            }
            "--screenshot" => {
                i += 1;
                screenshot_path = Some(PathBuf::from(req_next(
                    args,
                    i,
                    "a11y diff",
                    "--screenshot",
                )?));
            }
            "--scale" => {
                i += 1;
                scale_milli = parse_scale_milli_arg(req_next(args, i, "a11y diff", "--scale")?)?;
            }
            "-j" | "--json" => json = true,
            _ if tok.starts_with('-') => return Err(unknown_a11y_flag("a11y diff", tok)),
            _ if prev_path.is_none() => prev_path = Some(PathBuf::from(tok)),
            _ if next_or_device.is_none() => next_or_device = Some(tok.to_owned()),
            _ => return Err(unknown_a11y_flag("a11y diff", tok)),
        }
        i += 1;
    }
    let Some(prev_path) = prev_path else {
        return Err(missing_a11y_arg("a11y diff", "<prev.json>"));
    };
    let Some(next_or_device) = next_or_device else {
        return Err(missing_a11y_arg("a11y diff", "<next.json|device>"));
    };
    Ok(A11yAction::Diff {
        prev_path,
        next_or_device,
        tree_path,
        screenshot_path,
        scale_milli,
        json,
    })
}

fn parse_a11y_audit(args: &[String]) -> Result<A11yAction, SimctlParseError> {
    let mut target: Option<String> = None;
    let mut tree_path = None;
    let mut screenshot_path = None;
    let mut scale_milli = DEFAULT_SCALE_MILLI;
    let mut strict = false;
    let mut json = false;
    let mut i = 0_usize;
    while i < args.len() {
        let tok = args.get(i).map_or_default(String::as_str);
        match tok {
            "--tree" => {
                i += 1;
                tree_path = Some(PathBuf::from(req_next(args, i, "a11y audit", "--tree")?));
            }
            "--screenshot" => {
                i += 1;
                screenshot_path = Some(PathBuf::from(req_next(
                    args,
                    i,
                    "a11y audit",
                    "--screenshot",
                )?));
            }
            "--scale" => {
                i += 1;
                scale_milli = parse_scale_milli_arg(req_next(args, i, "a11y audit", "--scale")?)?;
            }
            "--strict" => strict = true,
            "-j" | "--json" => json = true,
            _ if tok.starts_with('-') => return Err(unknown_a11y_flag("a11y audit", tok)),
            _ if target.is_none() => target = Some(tok.to_owned()),
            _ => return Err(unknown_a11y_flag("a11y audit", tok)),
        }
        i += 1;
    }
    let Some(target) = target else {
        return Err(missing_a11y_arg("a11y audit", "<device|snapshot.json>"));
    };
    Ok(A11yAction::Audit {
        target,
        tree_path,
        screenshot_path,
        scale_milli,
        strict,
        json,
    })
}

fn parse_a11y_ocr(args: &[String]) -> Result<A11yAction, SimctlParseError> {
    let mut target: Option<String> = None;
    let mut json = false;
    for tok in args {
        match tok.as_str() {
            "-j" | "--json" => json = true,
            _ if tok.starts_with('-') => return Err(unknown_a11y_flag("a11y ocr", tok)),
            _ if target.is_none() => target = Some(tok.clone()),
            _ => return Err(unknown_a11y_flag("a11y ocr", tok)),
        }
    }
    let Some(target) = target else {
        return Err(missing_a11y_arg("a11y ocr", "<screenshot.png|device>"));
    };
    Ok(A11yAction::Ocr { target, json })
}

fn parse_a11y_tap(args: &[String]) -> Result<A11yAction, SimctlParseError> {
    let mut tap = TapArgs {
        scale_milli: DEFAULT_SCALE_MILLI,
        ..TapArgs::default()
    };
    let mut positional = Vec::new();
    let mut optional_path = None;
    let mut tokens = args.iter().map(String::as_str).peekable();
    while let Some(tok) = tokens.next() {
        let mut value = |flag| {
            tokens
                .next_if(|s| !s.starts_with('-'))
                .ok_or_else(|| missing_a11y_arg("a11y tap", flag))
        };
        match tok {
            "--snapshot" if optional_path.is_none() => {
                // Resolve the optional path after accounting for device and target.
                optional_path = Some(
                    tokens
                        .peek()
                        .filter(|s| !s.starts_with('-'))
                        .map(|_| positional.len()),
                );
            }
            "--from-snapshot" => tap.snapshot_path = Some(value("--from-snapshot")?.into()),
            "--return-snapshot" => tap.output = TapOutput::Snapshot,
            "--ocr" => tap.ocr = true,
            "--label" if !tap.label => {
                tap.label = true;
                value("--label")?.clone_into(&mut tap.target);
            }
            "--tree" => tap.tree_path = Some(value("--tree")?.into()),
            "--screenshot" => tap.screenshot_path = Some(value("--screenshot")?.into()),
            "--scale" => tap.scale_milli = parse_scale_milli_arg(value("--scale")?)?,
            "-j" | "--json" => {
                if tap.output == TapOutput::Text {
                    tap.output = TapOutput::Json;
                }
            }
            _ if tok.starts_with('-') => return Err(unknown_a11y_flag("a11y tap", tok)),
            _ => positional.push(tok),
        }
    }
    if let Some(index) = optional_path {
        if let Some(i) = index
            && positional.len() > (if tap.label { 1 } else { 2 })
            && tap.snapshot_path.is_none()
            && i < positional.len()
        {
            tap.snapshot_path = Some(positional.remove(i).into());
        } else {
            tap.output = TapOutput::Snapshot;
        }
    }
    let mut args = positional.into_iter();
    args.next()
        .ok_or_else(|| missing_a11y_arg("a11y tap", "<device>"))?
        .clone_into(&mut tap.device);
    if !tap.label {
        args.next().unwrap_or_default().clone_into(&mut tap.target);
    }
    if tap.target.trim().is_empty() {
        return Err(missing_a11y_arg("a11y tap", "<@ref|x,y|--label text>"));
    }
    if let Some(extra) = args.next() {
        return Err(unknown_a11y_flag("a11y tap", extra));
    }
    Ok(A11yAction::Tap(tap))
}

fn parse_a11y_wait(args: &[String]) -> Result<A11yAction, SimctlParseError> {
    let mut device = None;
    let mut text = None;
    let mut timeout = WAIT_DEFAULT;
    let mut interval = POLL_INTERVAL;
    let mut ocr = false;
    let mut json = false;
    let mut tokens = args.iter().map(String::as_str);
    while let Some(tok) = tokens.next() {
        let mut value = |flag| {
            tokens
                .next()
                .filter(|s| !s.starts_with('-'))
                .ok_or_else(|| missing_a11y_arg("a11y wait", flag))
        };
        match tok {
            "--text" => text = Some(value("--text")?.to_owned()),
            "--timeout" => {
                let raw = value("--timeout")?;
                timeout = raw
                    .parse()
                    .ok()
                    .and_then(|v| Duration::try_from_secs_f64(v).ok())
                    .filter(|v| !v.is_zero() && *v <= WAIT_LIMIT)
                    .ok_or_else(|| {
                        unknown_a11y_flag(
                            "a11y wait",
                            &format!("--timeout {raw} (expected 0 < seconds <= 300)"),
                        )
                    })?;
            }
            "--interval-ms" => {
                let raw = value("--interval-ms")?;
                interval = raw
                    .parse()
                    .ok()
                    .filter(|v| *v > 0)
                    .map(Duration::from_millis)
                    .ok_or_else(|| {
                        unknown_a11y_flag(
                            "a11y wait",
                            &format!("--interval-ms {raw} (expected positive milliseconds)"),
                        )
                    })?;
            }
            "--ocr" => ocr = true,
            "--json" | "-j" => json = true,
            _ if !tok.starts_with('-') && device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(unknown_a11y_flag("a11y wait", tok)),
        }
    }
    let device = device.ok_or_else(|| missing_a11y_arg("a11y wait", "<device>"))?;
    let text = text
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| missing_a11y_arg("a11y wait", "--text <substring>"))?;
    Ok(A11yAction::Wait {
        device,
        text,
        timeout,
        interval,
        ocr,
        json,
    })
}

fn req_next<'a>(
    args: &'a [String],
    idx: usize,
    subcommand: &'static str,
    arg: &'static str,
) -> Result<&'a str, SimctlParseError> {
    args.get(idx)
        .map(String::as_str)
        .ok_or(SimctlParseError::MissingArg { subcommand, arg })
}

fn parse_scale_milli_arg(raw: &str) -> Result<u32, SimctlParseError> {
    let parsed = raw
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 16.0);
    let Some(val) = parsed else {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "a11y",
            flag: format!("--scale {raw}"),
        });
    };
    let scaled = (val * 1000.0).round();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "val validated finite and in (0, 16]"
    )]
    let milli = scaled as u32;
    Ok(milli.max(1))
}

fn unknown_a11y_flag(subcommand: &'static str, flag: &str) -> SimctlParseError {
    SimctlParseError::UnknownFlag {
        subcommand,
        flag: flag.to_owned(),
    }
}

const fn missing_a11y_arg(subcommand: &'static str, arg: &'static str) -> SimctlParseError {
    SimctlParseError::MissingArg { subcommand, arg }
}

/// Execute parsed [`A11yAction`].
#[must_use]
pub fn exec_a11y(ctx: &SimctlContext, action: &A11yAction) -> SimctlOutcome {
    match action {
        A11yAction::Snapshot {
            device,
            tree_path,
            screenshot_path,
            out_path,
            ocr,
            scale_milli,
            text,
            json,
        } => exec_snapshot(
            ctx,
            device,
            tree_path.as_deref(),
            screenshot_path.as_deref(),
            out_path.as_deref(),
            *ocr,
            f64::from(*scale_milli) / 1000.0,
            *text,
            *json,
        ),
        A11yAction::Diff {
            prev_path,
            next_or_device,
            tree_path,
            screenshot_path,
            scale_milli,
            json,
        } => exec_diff(
            ctx,
            prev_path,
            next_or_device,
            tree_path.as_deref(),
            screenshot_path.as_deref(),
            f64::from(*scale_milli) / 1000.0,
            *json,
        ),
        _ => exec_a11y_secondary(ctx, action),
    }
}

fn exec_a11y_secondary(ctx: &SimctlContext, action: &A11yAction) -> SimctlOutcome {
    match action {
        A11yAction::Audit {
            target,
            tree_path,
            screenshot_path,
            scale_milli,
            strict,
            json,
        } => exec_audit(
            ctx,
            target,
            tree_path.as_deref(),
            screenshot_path.as_deref(),
            f64::from(*scale_milli) / 1000.0,
            *strict,
            *json,
        ),
        A11yAction::Ocr { target, json } => exec_ocr(ctx, target, *json),
        A11yAction::Tap(tap) => exec_tap(ctx, tap),
        A11yAction::Wait {
            device,
            text,
            timeout,
            interval,
            ocr,
            json,
        } => exec_wait(ctx, device, text, *timeout, *interval, *ocr, *json),
        _ => SimctlOutcome::err(1, "unreachable a11y action"),
    }
}

#[expect(clippy::too_many_arguments, reason = "CLI snapshot flag bundle")]
fn exec_snapshot(
    ctx: &SimctlContext,
    device: &str,
    tree_path: Option<&Path>,
    screenshot_path: Option<&Path>,
    out_path: Option<&Path>,
    ocr: bool,
    scale: f64,
    text: bool,
    json: bool,
) -> SimctlOutcome {
    let snap = match capture_snapshot(ctx, device, tree_path, screenshot_path, ocr, scale) {
        Ok(s) => s,
        Err(outcome) => return outcome,
    };
    if let Some(dest) = out_path {
        let Ok(raw) = serde_json::to_string_pretty(&snap) else {
            return SimctlOutcome::err(1, "serialize accessibility snapshot failed");
        };
        if let Err(err) = fs::write(dest, raw) {
            return SimctlOutcome::err(1, format!("write {}: {err}", dest.display()));
        }
    }
    if text && !json {
        return SimctlOutcome::ok_text(render_snapshot_text(&snap));
    }
    json_outcome(&snap)
}

fn exec_diff(
    ctx: &SimctlContext,
    prev_path: &Path,
    next_or_device: &str,
    tree_path: Option<&Path>,
    screenshot_path: Option<&Path>,
    scale: f64,
    json: bool,
) -> SimctlOutcome {
    let prev = match load_snapshot_file(prev_path) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let next_file = Path::new(next_or_device);
    let next = if next_file.is_file() {
        match load_snapshot_file(next_file) {
            Ok(s) => s,
            Err(err) => return SimctlOutcome::err(1, err),
        }
    } else {
        match capture_snapshot(ctx, next_or_device, tree_path, screenshot_path, true, scale) {
            Ok(s) => s,
            Err(outcome) => return outcome,
        }
    };
    let report = diff_snapshots(&prev, &next);
    if json {
        return json_outcome(&report);
    }
    let summary = format!(
        "changed={} added={} removed={} modified={}\n",
        report.changed,
        report.added.len(),
        report.removed.len(),
        report.modified.len()
    );
    SimctlOutcome::ok_text(summary)
}

fn exec_audit(
    ctx: &SimctlContext,
    target: &str,
    tree_path: Option<&Path>,
    screenshot_path: Option<&Path>,
    scale: f64,
    strict: bool,
    json: bool,
) -> SimctlOutcome {
    let target_path = Path::new(target);
    let snap = if target_path.is_file() && tree_path.is_none() {
        match load_snapshot_file(target_path) {
            Ok(s) => s,
            Err(err) => return SimctlOutcome::err(1, err),
        }
    } else {
        match capture_snapshot(ctx, target, tree_path, screenshot_path, true, scale) {
            Ok(s) => s,
            Err(outcome) => return outcome,
        }
    };
    let rgba = match load_optional_rgba(screenshot_path) {
        Ok(img) => img,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let mut report = audit_accessibility(&snap, rgba.as_ref());
    report.strict = strict;
    let failed = report.error_count > 0 || (strict && report.warning_count > 0);
    report.passed = !failed;
    let mut outcome = if json {
        json_outcome(&report)
    } else {
        SimctlOutcome::ok_text(render_audit_text(&report))
    };
    if failed {
        outcome.exit_code = 1;
    }
    outcome
}

fn exec_ocr(ctx: &SimctlContext, target: &str, json: bool) -> SimctlOutcome {
    let path = Path::new(target);
    let png_bytes = if path.is_file() {
        match fs::read(path) {
            Ok(b) => b,
            Err(err) => return SimctlOutcome::err(1, format!("read {}: {err}", path.display())),
        }
    } else {
        let (_dev, rec, _rts) = match resolve_booted_session(ctx, target) {
            Ok(t) => t,
            Err(out) => return out,
        };
        match fetch_live_screenshot(&rec) {
            Ok(Some(b)) => b,
            Ok(None) => {
                return SimctlOutcome::err(
                    EXIT_INVALID_STATE,
                    "live screenshot unavailable from serve.sock",
                );
            }
            Err(err) => return SimctlOutcome::err(1, err),
        }
    };
    let rgba = match decode_png_rgba(&png_bytes) {
        Ok(img) => img,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let regions = extract_ocr_regions(&rgba);
    if json {
        return json_outcome(&regions);
    }
    let lines: Vec<String> = regions.iter().map(|r| r.text.clone()).collect();
    let out = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    SimctlOutcome::ok_text(out)
}

fn exec_tap(ctx: &SimctlContext, tap: &TapArgs) -> SimctlOutcome {
    let (dev, rec, _rts) = match resolve_booted_session(ctx, &tap.device) {
        Ok(t) => t,
        Err(out) => return out,
    };
    let (cx, cy, sw, sh) = match resolve_tap_coords(&rec, tap) {
        Ok(coords) => coords,
        Err(err) => return SimctlOutcome::err(EXIT_USAGE, err),
    };
    let (x_bp, y_bp) = match pixels_to_basis_points(cx, cy, sw, sh) {
        Ok(bp) => bp,
        Err(err) => return SimctlOutcome::err(EXIT_USAGE, err),
    };
    let serve_sock = rec.socket_dir.join("serve.sock");
    if let Err(err) = dispatch_serve_tap(&serve_sock, x_bp, y_bp) {
        return SimctlOutcome::err(EXIT_INVALID_STATE, err);
    }
    if tap.output == TapOutput::Text {
        return SimctlOutcome::ok_text(format!("Tapped {} at ({cx}, {cy}) px\n", tap.target));
    }
    let snapshot = if tap.output == TapOutput::Snapshot {
        thread::sleep(TAP_SETTLE);
        match fetch_live_snapshot(&rec) {
            Ok(snap) => Some(snap),
            Err(err) => {
                return SimctlOutcome::err(1, format!("tap sent, post-tap snapshot failed: {err}"));
            }
        }
    } else {
        None
    };
    let mut payload = serde_json::json!({
        "ok": true, "udid": dev.udid, "target": tap.target, "x_px": cx, "y_px": cy,
        "x_norm_bp": x_bp, "y_norm_bp": y_bp,
    });
    if let (Some(snap), Some(fields)) = (snapshot, payload.as_object_mut()) {
        fields.insert("snapshot".to_owned(), serde_json::json!(snap));
    }
    json_outcome(&payload)
}

fn resolve_tap_coords(rec: &SessionRecord, tap: &TapArgs) -> Result<(u32, u32, u32, u32), String> {
    if !tap.label && !tap.target.starts_with('@') {
        let (x, y) = parse_xy_pair(&tap.target)?;
        let (sw, sh) = resolve_screen_dimensions(
            rec,
            tap.snapshot_path.as_deref(),
            tap.screenshot_path.as_deref(),
        )?;
        return Ok((x, y, sw, sh));
    }
    let snap = tap_snapshot(rec, tap)?;
    let node = if tap.label {
        let needle = tap.target.to_lowercase();
        let mut matches = snap.nodes.iter().filter(|node| visible(&snap, node));
        matches
            .clone()
            .find(|n| node_text(n).any(|s| s.to_lowercase() == needle))
            .or_else(|| matches.find(|n| node_text(n).any(|s| s.to_lowercase().contains(&needle))))
            .ok_or_else(|| format!("no accessibility node matches label {:?}", tap.target))?
    } else {
        snap.nodes
            .iter()
            .find(|n| n.ref_id == tap.target)
            .ok_or_else(|| format!("unknown accessibility ref `{}`", tap.target))?
    };
    let (cx, cy) = node.bounds_px.center();
    Ok((cx, cy, snap.screen_width_px, snap.screen_height_px))
}

fn tap_snapshot(rec: &SessionRecord, tap: &TapArgs) -> Result<A11ySnapshot, String> {
    if let Some(path) = &tap.snapshot_path {
        return load_snapshot_file(path);
    }
    if tap.tree_path.is_none() && !tap.ocr {
        let response = a11y_snapshot_get(&rec.socket_dir);
        // Legacy screenshot-only servers either close unknown routes or return
        // 404. Never reinterpret a live server's 503 or invalid tree as OCR.
        let missing_route = matches!(response, Err(_) | Ok((404, _)));
        if tap.label || !missing_route || !legacy_ocr_server(rec) {
            return decode_live_snapshot(rec, response);
        }
    }
    let tree = read_tree(tap.tree_path.as_deref())?;
    let png = resolve_png_bytes(tap.screenshot_path.as_deref(), Some(rec))?;
    build_snapshot_from_inputs(
        &rec.udid,
        tree.as_deref(),
        png.as_deref(),
        f64::from(tap.scale_milli) / 1000.0,
        true,
    )
}

fn legacy_ocr_server(rec: &SessionRecord) -> bool {
    let Ok((200, body)) = unix_http_get(&rec.socket_dir.join("serve.sock"), "/health") else {
        return false;
    };
    serde_json::from_slice::<Value>(&body).is_ok_and(|h| {
        h.get("ok").and_then(Value::as_bool) == Some(true) && h.get("a11y_clients").is_none()
    })
}

fn node_text(node: &A11yNode) -> impl Iterator<Item = &str> {
    [
        Some(node.label.as_str()),
        node.identifier.as_deref(),
        node.value.as_deref(),
    ]
    .into_iter()
    .flatten()
}

fn visible(snapshot: &A11ySnapshot, node: &A11yNode) -> bool {
    let b = node.bounds_px;
    let pt = node.bounds_pt;
    b.width > 0
        && b.height > 0
        && pt.x + pt.width > 0.0
        && pt.y + pt.height > 0.0
        && b.x < snapshot.screen_width_px
        && b.y < snapshot.screen_height_px
}

fn exec_wait(
    ctx: &SimctlContext,
    device: &str,
    text: &str,
    timeout: Duration,
    interval: Duration,
    ocr: bool,
    json: bool,
) -> SimctlOutcome {
    let (_, rec, _) = match resolve_booted_session(ctx, device) {
        Ok(session) => session,
        Err(out) => return out,
    };
    let started = Instant::now();
    let deadline = started + timeout;
    let needle = text.to_lowercase();
    // The shared HTTP transport can block longer than a short CLI timeout.
    // Keep at most one capture in flight and reject replies after the deadline.
    let (tx, rx) = std::sync::mpsc::sync_channel(0);
    let (poll, requests) = std::sync::mpsc::channel();
    let worker = thread::Builder::new().spawn(move || {
        let mut previous = None;
        while requests.recv().is_ok() && Instant::now() < deadline {
            let result = if ocr {
                poll_ocr(&rec.udid, fetch_live_screenshot(&rec), &mut previous)
            } else {
                fetch_live_snapshot(&rec).map(Some)
            };
            if tx.send(result).is_err() {
                break;
            }
        }
    });
    if let Err(err) = worker {
        return SimctlOutcome::err(1, format!("start accessibility wait: {err}"));
    }
    let mut last_error = None;
    while Instant::now() < deadline && poll.send(()).is_ok() {
        let Ok(result) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
            break;
        };
        if Instant::now() >= deadline {
            break;
        }
        last_error = match result {
            Ok(None) => None,
            Ok(Some(snap)) => {
                if let Some(out) = wait_match(&snap, text, &needle, started, json) {
                    return out;
                }
                None
            }
            Err(err) => Some(err),
        };
        thread::sleep(interval.min(deadline.saturating_duration_since(Instant::now())));
    }
    let mut error = format!("timeout waiting for accessibility text {text:?}");
    if let Some(detail) = last_error {
        error.push_str(": ");
        error.push_str(&detail);
    }
    if !json {
        return SimctlOutcome::err(1, error);
    }
    let mut out = json_outcome(&serde_json::json!({"ok":false,"found":false, "text":text,
        "elapsed_ms":started.elapsed().as_millis(), "error":error}));
    out.exit_code = 1;
    out
}

fn wait_match(
    snapshot: &A11ySnapshot,
    text: &str,
    needle: &str,
    started: Instant,
    json: bool,
) -> Option<SimctlOutcome> {
    let node = snapshot.nodes.iter().find(|node| {
        visible(snapshot, node)
            && node_text(node)
                .chain(node.hint.as_deref())
                .any(|s| s.to_lowercase().contains(needle))
    })?;
    if !json {
        return Some(SimctlOutcome::ok_text(format!(
            "Found {text:?} at {}\n",
            node.ref_id
        )));
    }
    Some(json_outcome(
        &serde_json::json!({"ok":true, "found":true, "text":text,
        "elapsed_ms":started.elapsed().as_millis(), "matched_node":node, "snapshot":snapshot}),
    ))
}

// Another poll means the previous snapshot did not match this wait's fixed text.
// The PNG includes dimensions and already reflects display orientation. Device
// and scale are fixed for this worker, so identical bytes imply the same miss.
fn poll_ocr(
    udid: &str,
    capture: Result<Option<Vec<u8>>, String>,
    previous: &mut Option<Vec<u8>>,
) -> Result<Option<A11ySnapshot>, String> {
    let last = previous.take();
    let png = capture?.ok_or("live screenshot unavailable from serve.sock")?;
    if last.as_ref() == Some(&png) {
        *previous = last;
        return Ok(None);
    }
    drop(last);
    let snapshot = build_snapshot_from_inputs(udid, None, Some(&png), 3.0, true)?;
    *previous = Some(png);
    Ok(Some(snapshot))
}

fn fetch_ocr_snapshot(rec: &SessionRecord, scale: f64) -> Result<A11ySnapshot, String> {
    let png = fetch_live_screenshot(rec)?.ok_or("live screenshot unavailable from serve.sock")?;
    build_snapshot_from_inputs(&rec.udid, None, Some(&png), scale, true)
}

fn fetch_live_snapshot(rec: &SessionRecord) -> Result<A11ySnapshot, String> {
    decode_live_snapshot(rec, a11y_snapshot_get(&rec.socket_dir))
}

fn decode_live_snapshot(
    rec: &SessionRecord,
    response: Result<(u16, Vec<u8>), String>,
) -> Result<A11ySnapshot, String> {
    let (status, body) = response.map_err(|e| format!("live accessibility unavailable: {e}"))?;
    if status != 200 {
        return Err(format!(
            "live accessibility unavailable (HTTP {status}): {}",
            String::from_utf8_lossy(&body)
        ));
    }
    let mut snap: A11ySnapshot = serde_json::from_slice(&body)
        .map_err(|e| format!("invalid live accessibility snapshot: {e}"))?;
    if snap.source != "live_a11y"
        || snap.screen_width_px == 0
        || snap.screen_height_px == 0
        || snap.scale <= 0.0
        || (!snap.device_udid.is_empty() && snap.device_udid != rec.udid)
    {
        return Err("invalid live accessibility source, device or screen geometry".to_owned());
    }
    snap.device_udid.clone_from(&rec.udid);
    snap.rev = compute_snapshot_rev(&snap.nodes);
    Ok(snap)
}

#[derive(Deserialize)]
struct DisplayGeometry {
    ok: bool,
    frames_received: u64,
    width: u32,
    height: u32,
    orientation: String,
}

impl DisplayGeometry {
    fn viewport(&self) -> Option<(u32, u32)> {
        if !self.ok || self.frames_received == 0 {
            return None;
        }
        crate::a11y_ocr::check_ocr_dimensions(self.width, self.height).ok()?;
        match self.orientation.as_str() {
            "portrait" | "portrait-upside-down" => Some((self.width, self.height)),
            "landscape-left" | "landscape-right" => Some((self.height, self.width)),
            _ => None,
        }
    }
}

fn live_viewport(rec: &SessionRecord) -> Option<(u32, u32)> {
    let (200, body) = unix_http_get(&rec.socket_dir.join("serve.sock"), "/health").ok()? else {
        return None;
    };
    serde_json::from_slice::<DisplayGeometry>(&body)
        .ok()?
        .viewport()
}

fn resolve_screen_dimensions(
    rec: &SessionRecord,
    snapshot_path: Option<&Path>,
    screenshot_path: Option<&Path>,
) -> Result<(u32, u32), String> {
    if let Some(path) = snapshot_path {
        let snap = load_snapshot_file(path)?;
        return Ok((snap.screen_width_px.max(1), snap.screen_height_px.max(1)));
    }
    // Explicit inputs take precedence. Older servers may omit frame geometry.
    if screenshot_path.is_none()
        && let Some(size) = live_viewport(rec)
    {
        return Ok(size);
    }
    if let Some(bytes) = resolve_png_bytes(screenshot_path, Some(rec))? {
        let img = decode_png_rgba(&bytes)?;
        return Ok((img.width.max(1), img.height.max(1)));
    }
    if let Ok(snap) = fetch_live_snapshot(rec) {
        return Ok((snap.screen_width_px, snap.screen_height_px));
    }
    Ok((DEFAULT_SCREEN_W_PX, DEFAULT_SCREEN_H_PX))
}

fn parse_xy_pair(raw: &str) -> Result<(u32, u32), String> {
    let Some((xs, ys)) = raw.split_once(',') else {
        return Err(format!(
            "invalid tap target `{raw}`; expected `@eN` or `x,y`"
        ));
    };
    let x = xs
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("invalid tap x coordinate `{xs}`"))?;
    let y = ys
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("invalid tap y coordinate `{ys}`"))?;
    Ok((x, y))
}

fn pixels_to_basis_points(x: u32, y: u32, width: u32, height: u32) -> Result<(u16, u16), String> {
    if width == 0 || height == 0 || x >= width || y >= height {
        return Err(format!(
            "tap coordinate ({x},{y}) out of bounds for {width}x{height} screen"
        ));
    }
    let xb = (u64::from(x) * u64::from(MAX_BASIS_POINTS)) / u64::from(width);
    let yb = (u64::from(y) * u64::from(MAX_BASIS_POINTS)) / u64::from(height);
    Ok((
        u16::try_from(xb).unwrap_or(10_000),
        u16::try_from(yb).unwrap_or(10_000),
    ))
}

fn dispatch_serve_tap(serve_sock: &Path, x_bp: u16, y_bp: u16) -> Result<(), String> {
    let mut down = [1_u8, 0, 0, 0, 0, 0];
    let xb = x_bp.to_be_bytes();
    let yb = y_bp.to_be_bytes();
    copy_coord_bytes(&mut down, xb, yb);
    let mut up = [3_u8, 0, 0, 0, 0, 0];
    copy_coord_bytes(&mut up, xb, yb);
    let (c1, b1) = unix_http_post(serve_sock, "/input", &down)?;
    if c1 != 200 {
        return Err(format!(
            "POST /input TouchDown returned HTTP {c1}: {}",
            String::from_utf8_lossy(&b1)
        ));
    }
    let (c2, b2) = unix_http_post(serve_sock, "/input", &up)?;
    if c2 != 200 {
        return Err(format!(
            "POST /input TouchUp returned HTTP {c2}: {}",
            String::from_utf8_lossy(&b2)
        ));
    }
    Ok(())
}

fn copy_coord_bytes(pkt: &mut [u8; 6], xb: [u8; 2], yb: [u8; 2]) {
    if let Some(s) = pkt.get_mut(2..4) {
        s.copy_from_slice(&xb);
    }
    if let Some(s) = pkt.get_mut(4..6) {
        s.copy_from_slice(&yb);
    }
}

fn capture_snapshot(
    ctx: &SimctlContext,
    device: &str,
    tree_path: Option<&Path>,
    screenshot_path: Option<&Path>,
    ocr: bool,
    scale: f64,
) -> Result<A11ySnapshot, SimctlOutcome> {
    if tree_path.is_some() || (ocr && screenshot_path.is_some()) {
        let booted = resolve_booted_session(ctx, device).ok();
        let udid = booted
            .as_ref()
            .map_or_else(|| device.to_owned(), |(d, _, _)| d.udid.clone());
        let rec_opt = booted.as_ref().map(|(_, r, _)| r);
        let tree_raw = read_tree(tree_path).map_err(|err| SimctlOutcome::err(1, err))?;
        let png_bytes = resolve_png_bytes(screenshot_path, rec_opt)
            .map_err(|err| SimctlOutcome::err(1, err))?;
        return build_snapshot_from_inputs(
            &udid,
            tree_raw.as_deref(),
            png_bytes.as_deref(),
            scale,
            ocr,
        )
        .map_err(|err| SimctlOutcome::err(1, err));
    }
    let (dev, rec, _rts) = resolve_booted_session(ctx, device)?;
    if ocr {
        return fetch_ocr_snapshot(&rec, scale)
            .map_err(|err| SimctlOutcome::err(EXIT_INVALID_STATE, err));
    }
    let err = match fetch_live_snapshot(&rec) {
        Ok(snap) => return Ok(snap),
        Err(err) => err,
    };
    let path = device_layout(&ctx.paths, &dev.udid)
        .data_dir
        .join("tmp/a11y-tree.json");
    if !path.is_file() {
        return Err(SimctlOutcome::err(
            EXIT_INVALID_STATE,
            format!("{err}. Use --ocr or --tree <path> for an explicit source."),
        ));
    }
    let raw = read_tree(Some(&path)).map_err(|err| SimctlOutcome::err(1, err))?;
    build_snapshot_from_inputs(&dev.udid, raw.as_deref(), None, scale, false)
        .map_err(|err| SimctlOutcome::err(1, err))
}

fn read_tree(tree_path: Option<&Path>) -> Result<Option<String>, String> {
    tree_path
        .map(|p| fs::read_to_string(p).map_err(|e| format!("read {}: {e}", p.display())))
        .transpose()
}

fn resolve_png_bytes(
    screenshot_path: Option<&Path>,
    rec: Option<&SessionRecord>,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(p) = screenshot_path {
        let raw = fs::read(p).map_err(|e| format!("read {}: {e}", p.display()))?;
        return Ok(Some(raw));
    }
    if let Some(session) = rec {
        return fetch_live_screenshot(session);
    }
    Ok(None)
}

fn fetch_live_screenshot(rec: &SessionRecord) -> Result<Option<Vec<u8>>, String> {
    let serve_sock = rec.socket_dir.join("serve.sock");
    if !serve_sock.exists() {
        return Ok(None);
    }
    let (code, body) = unix_http_get(&serve_sock, "/screenshot.png")?;
    if code == 200 && body.starts_with(b"\x89PNG\r\n\x1a\n") {
        Ok(Some(body))
    } else {
        Ok(None)
    }
}

fn load_optional_rgba(screenshot_path: Option<&Path>) -> Result<Option<RgbaImage>, String> {
    let Some(path) = screenshot_path else {
        return Ok(None);
    };
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    decode_png_rgba(&bytes).map(Some)
}

fn load_snapshot_file(path: &Path) -> Result<A11ySnapshot, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))
}

/// Build an [`A11ySnapshot`] deterministically from optional native AX JSON and optional PNG bytes.
///
/// # Errors
/// Returns an error string when neither input is supplied or JSON/PNG parsing fails.
pub fn build_snapshot_from_inputs(
    device_udid: &str,
    raw_tree_json: Option<&str>,
    png_bytes: Option<&[u8]>,
    scale: f64,
    run_ocr: bool,
) -> Result<A11ySnapshot, String> {
    if raw_tree_json.is_none() && png_bytes.is_none() {
        return Err("missing accessibility tree and screenshot input".to_owned());
    }
    let rgba = match png_bytes {
        Some(bytes) => Some(decode_png_rgba(bytes)?),
        None => None,
    };
    let (screen_w, screen_h) = rgba
        .as_ref()
        .map_or((DEFAULT_SCREEN_W_PX, DEFAULT_SCREEN_H_PX), |img| {
            (img.width, img.height)
        });
    let safe_scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        3.0
    };
    let raw_roots = match raw_tree_json {
        Some(raw) => parse_raw_a11y_roots(raw)?,
        None => Vec::new(),
    };
    let mut nodes = flatten_raw_nodes(&raw_roots, safe_scale, rgba.as_ref());
    let ocr_regions = match rgba.as_ref() {
        Some(img) if run_ocr || nodes.is_empty() => extract_ocr_regions(img),
        _ => Vec::new(),
    };
    if nodes.is_empty() && !ocr_regions.is_empty() {
        nodes = ocr_regions_to_nodes(&ocr_regions, safe_scale, rgba.as_ref());
    }
    let source = match (raw_tree_json.is_some(), !ocr_regions.is_empty()) {
        (true, true) => "ax+ocr",
        (true, false) => "ax",
        (false, _) => "ocr",
    };
    let rev = compute_snapshot_rev(&nodes);
    Ok(A11ySnapshot {
        schema: "xsim.a11y.snapshot.v1".to_owned(),
        rev,
        source: source.to_owned(),
        device_udid: device_udid.to_owned(),
        screen_width_px: screen_w,
        screen_height_px: screen_h,
        scale: safe_scale,
        nodes,
        ocr_regions,
        metadata: BTreeMap::new(),
    })
}

fn parse_raw_a11y_roots(raw: &str) -> Result<Vec<RawA11yNode>, String> {
    let val: Value = serde_json::from_str(raw).map_err(|e| format!("parse a11y tree JSON: {e}"))?;
    if val.is_array() {
        return serde_json::from_value(val).map_err(|e| format!("decode a11y nodes array: {e}"));
    }
    if let Some(arr) = val.get("nodes") {
        return serde_json::from_value(arr.clone())
            .map_err(|e| format!("decode a11y nodes list: {e}"));
    }
    let single: RawA11yNode =
        serde_json::from_value(val).map_err(|e| format!("decode root a11y node: {e}"))?;
    Ok(vec![single])
}

fn flatten_raw_nodes(roots: &[RawA11yNode], scale: f64, rgba: Option<&RgbaImage>) -> Vec<A11yNode> {
    let mut out = Vec::new();
    for root in roots {
        flatten_recursive(root, 0, scale, rgba, &mut out);
    }
    out
}

fn flatten_recursive(
    raw: &RawA11yNode,
    depth: usize,
    scale: f64,
    rgba: Option<&RgbaImage>,
    out: &mut Vec<A11yNode>,
) {
    let idx = out.len() + 1;
    let role = normalize_role(&raw.role);
    let interactive = raw
        .interactive
        .unwrap_or_else(|| is_interactive_role(&role));
    let bounds_px = resolve_bounds_px(raw);
    let pt_bounds = BoundsPt {
        x: f64::from(bounds_px.x) / scale,
        y: f64::from(bounds_px.y) / scale,
        width: f64::from(bounds_px.width) / scale,
        height: f64::from(bounds_px.height) / scale,
    };
    let ocr_text = rgba
        .map(|img| recognize_region_text(img, bounds_px))
        .filter(|s| !s.is_empty());
    let wcag_contrast = compute_node_contrast(raw.fg_rgba, raw.bg_rgba, rgba, bounds_px);
    out.push(A11yNode {
        ref_id: format!("@e{idx}"),
        role,
        label: raw.label.trim().to_owned(),
        value: raw.value.clone(),
        identifier: raw.identifier.clone(),
        hint: raw.hint.clone(),
        enabled: raw.enabled,
        interactive,
        traits: raw.traits.clone(),
        bounds_px,
        bounds_pt: pt_bounds,
        depth,
        ocr_text,
        wcag_contrast,
        fg_rgba: raw.fg_rgba,
        bg_rgba: raw.bg_rgba,
    });
    for child in &raw.children {
        flatten_recursive(child, depth + 1, scale, rgba, out);
    }
}

fn ocr_regions_to_nodes(
    regions: &[OcrRegion],
    scale: f64,
    rgba: Option<&RgbaImage>,
) -> Vec<A11yNode> {
    regions
        .iter()
        .enumerate()
        .map(|(idx, reg)| {
            let contrast = rgba.and_then(|img| estimate_region_contrast(img, reg.bounds_px));
            A11yNode {
                ref_id: format!("@e{}", idx + 1),
                role: "ocr-text".to_owned(),
                label: reg.text.clone(),
                value: None,
                identifier: None,
                hint: None,
                enabled: true,
                interactive: false,
                traits: vec!["ocr".to_owned()],
                bounds_px: reg.bounds_px,
                bounds_pt: BoundsPt {
                    x: f64::from(reg.bounds_px.x) / scale,
                    y: f64::from(reg.bounds_px.y) / scale,
                    width: f64::from(reg.bounds_px.width) / scale,
                    height: f64::from(reg.bounds_px.height) / scale,
                },
                depth: 0,
                ocr_text: Some(reg.text.clone()),
                wcag_contrast: contrast,
                fg_rgba: None,
                bg_rgba: None,
            }
        })
        .collect()
}

fn resolve_bounds_px(raw: &RawA11yNode) -> BoundsPx {
    if let Some(f) = raw.frame {
        return f;
    }
    BoundsPx {
        x: raw.x.unwrap_or(0),
        y: raw.y.unwrap_or(0),
        width: raw.width.unwrap_or(0),
        height: raw.height.unwrap_or(0),
    }
}

fn compute_node_contrast(
    fg: Option<RgbaColor>,
    bg: Option<RgbaColor>,
    rgba: Option<&RgbaImage>,
    bounds: BoundsPx,
) -> Option<f64> {
    if let (Some(f), Some(b)) = (fg, bg) {
        let fl = relative_luminance(f.r, f.g, f.b);
        let bl = relative_luminance(b.r, b.g, b.b);
        return Some(contrast_ratio_from_luminance(fl, bl));
    }
    rgba.and_then(|img| estimate_region_contrast(img, bounds))
}

fn normalize_role(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .strip_prefix("XCUIElementType")
        .or_else(|| raw.trim().strip_prefix("AX"))
        .unwrap_or_else(|| raw.trim());
    let lower = trimmed.to_ascii_lowercase();
    if lower.is_empty() {
        "unknown".to_owned()
    } else {
        lower
    }
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "link"
            | "textfield"
            | "securetextfield"
            | "searchfield"
            | "switch"
            | "toggle"
            | "slider"
            | "stepper"
            | "cell"
            | "tab"
            | "menuitem"
    )
}

fn compute_snapshot_rev(nodes: &[A11yNode]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for node in nodes {
        for piece in [
            node.ref_id.as_bytes(),
            node.role.as_bytes(),
            node.label.as_bytes(),
            node.value.as_deref().unwrap_or("").as_bytes(),
        ] {
            for &b in piece {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        for v in [
            node.bounds_px.x,
            node.bounds_px.y,
            node.bounds_px.width,
            node.bounds_px.height,
        ] {
            for b in v.to_le_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    format!("a11y-{h:016x}")
}

/// Diff two accessibility snapshots cleanly by ref and structural identity.
#[must_use]
pub fn diff_snapshots(prev: &A11ySnapshot, next: &A11ySnapshot) -> A11yDiffReport {
    let prev_map: BTreeMap<String, &A11yNode> = prev
        .nodes
        .iter()
        .map(|n| (node_identity_key(n), n))
        .collect();
    let next_map: BTreeMap<String, &A11yNode> = next
        .nodes
        .iter()
        .map(|n| (node_identity_key(n), n))
        .collect();
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut modified = Vec::new();
    for (k, node) in &next_map {
        if let Some(old) = prev_map.get(k) {
            collect_node_deltas(old, node, &mut modified);
        } else {
            added.push((*node).clone());
        }
    }
    for (k, node) in &prev_map {
        if !next_map.contains_key(k) {
            removed.push((*node).clone());
        }
    }
    let changed = !added.is_empty() || !removed.is_empty() || !modified.is_empty();
    A11yDiffReport {
        changed,
        prev_rev: prev.rev.clone(),
        next_rev: next.rev.clone(),
        added,
        removed,
        modified,
    }
}

fn node_identity_key(node: &A11yNode) -> String {
    if let Some(id) = node.identifier.as_deref().filter(|s| !s.is_empty()) {
        return format!("id:{id}");
    }
    format!("ref:{}:{}", node.ref_id, node.role)
}

fn collect_node_deltas(old: &A11yNode, new: &A11yNode, out: &mut Vec<A11yNodeDelta>) {
    if old.label != new.label {
        out.push(A11yNodeDelta {
            ref_id: new.ref_id.clone(),
            role: new.role.clone(),
            label: new.label.clone(),
            field: "label".to_owned(),
            before: old.label.clone(),
            after: new.label.clone(),
        });
    }
    if old.value != new.value {
        out.push(A11yNodeDelta {
            ref_id: new.ref_id.clone(),
            role: new.role.clone(),
            label: new.label.clone(),
            field: "value".to_owned(),
            before: old.value.clone().unwrap_or_default(),
            after: new.value.clone().unwrap_or_default(),
        });
    }
    if old.bounds_px != new.bounds_px {
        out.push(A11yNodeDelta {
            ref_id: new.ref_id.clone(),
            role: new.role.clone(),
            label: new.label.clone(),
            field: "bounds_px".to_owned(),
            before: format!(
                "{},{}:{}x{}",
                old.bounds_px.x, old.bounds_px.y, old.bounds_px.width, old.bounds_px.height
            ),
            after: format!(
                "{},{}:{}x{}",
                new.bounds_px.x, new.bounds_px.y, new.bounds_px.width, new.bounds_px.height
            ),
        });
    }
}

/// Audit a semantic snapshot against WCAG 2.1 contrast, missing labels, and `44x44 pt` hit targets.
#[must_use]
pub fn audit_accessibility(snapshot: &A11ySnapshot, rgba: Option<&RgbaImage>) -> A11yAuditReport {
    let mut issues = Vec::new();
    let mut seen_labels = BTreeSet::new();
    for node in &snapshot.nodes {
        audit_single_node(node, rgba, &mut seen_labels, &mut issues);
    }
    let error_count = issues
        .iter()
        .filter(|i| i.severity == AuditSeverity::Error)
        .count();
    let warning_count = issues
        .iter()
        .filter(|i| i.severity == AuditSeverity::Warning)
        .count();
    A11yAuditReport {
        schema: "xsim.a11y.audit.v1".to_owned(),
        rev: snapshot.rev.clone(),
        passed: error_count == 0,
        strict: false,
        checked_nodes: snapshot.nodes.len(),
        error_count,
        warning_count,
        issues,
    }
}

fn audit_single_node(
    node: &A11yNode,
    rgba: Option<&RgbaImage>,
    seen_labels: &mut BTreeSet<(String, String)>,
    issues: &mut Vec<A11yAuditIssue>,
) {
    let decorative = node.traits.iter().any(|t| t == "decorative");
    if (node.interactive || (node.role == "image" && !decorative)) && node.label.trim().is_empty() {
        issues.push(A11yAuditIssue {
            ref_id: node.ref_id.clone(),
            rule: "missing-label".to_owned(),
            severity: AuditSeverity::Error,
            message: format!(
                "{} ({}) is missing an accessibility label",
                node.ref_id, node.role
            ),
            measured: None,
            threshold: None,
        });
    }
    if node.interactive && node.enabled {
        check_hit_target(node, issues);
        if !node.label.trim().is_empty()
            && !seen_labels.insert((node.role.clone(), node.label.clone()))
        {
            issues.push(A11yAuditIssue {
                ref_id: node.ref_id.clone(),
                rule: "duplicate-label".to_owned(),
                severity: AuditSeverity::Warning,
                message: format!("duplicate {} label {:?}", node.role, node.label),
                measured: None,
                threshold: None,
            });
        }
    }
    check_node_contrast(node, rgba, issues);
}

fn check_hit_target(node: &A11yNode, issues: &mut Vec<A11yAuditIssue>) {
    if node.bounds_pt.width <= 0.0 && node.bounds_pt.height <= 0.0 {
        return;
    }
    let min_dim = node.bounds_pt.width.min(node.bounds_pt.height);
    if min_dim < MIN_HIT_TARGET_PT {
        issues.push(A11yAuditIssue {
            ref_id: node.ref_id.clone(),
            rule: "min-target-size".to_owned(),
            severity: AuditSeverity::Error,
            message: format!(
                "{} target {:.1}x{:.1} pt is below {MIN_HIT_TARGET_PT:.0}x{MIN_HIT_TARGET_PT:.0} pt minimum",
                node.ref_id, node.bounds_pt.width, node.bounds_pt.height
            ),
            measured: Some(min_dim),
            threshold: Some(MIN_HIT_TARGET_PT),
        });
    }
}

fn check_node_contrast(
    node: &A11yNode,
    rgba: Option<&RgbaImage>,
    issues: &mut Vec<A11yAuditIssue>,
) {
    let contrast = node
        .wcag_contrast
        .or_else(|| rgba.and_then(|img| estimate_region_contrast(img, node.bounds_px)));
    let Some(ratio) = contrast else {
        return;
    };
    let is_large = node.bounds_pt.height >= 24.0
        || node
            .traits
            .iter()
            .any(|t| t == "header" || t == "large-text");
    let required = if is_large {
        MIN_CONTRAST_LARGE
    } else {
        MIN_CONTRAST_NORMAL
    };
    if ratio < required {
        issues.push(A11yAuditIssue {
            ref_id: node.ref_id.clone(),
            rule: "wcag-contrast".to_owned(),
            severity: AuditSeverity::Error,
            message: format!(
                "{} contrast ratio {ratio:.2}:1 is below WCAG AA {required:.1}:1",
                node.ref_id
            ),
            measured: Some(ratio),
            threshold: Some(required),
        });
    }
}

/// Render human-readable semantic tree lines (`@e1 [button] "Label" ...`).
#[must_use]
pub fn render_snapshot_text(snapshot: &A11ySnapshot) -> String {
    let mut lines = vec![format!(
        "rev={} source={} screen={}x{}@{:.1}x nodes={}",
        snapshot.rev,
        snapshot.source,
        snapshot.screen_width_px,
        snapshot.screen_height_px,
        snapshot.scale,
        snapshot.nodes.len()
    )];
    for node in &snapshot.nodes {
        let indent = "  ".repeat(node.depth);
        let contrast = node
            .wcag_contrast
            .map_or_else(String::new, |c| format!(" wcag={c:.2}:1"));
        lines.push(format!(
            "{indent}{} [{}] {:?} ({},{}:{}x{}px){contrast}",
            node.ref_id,
            node.role,
            node.label,
            node.bounds_px.x,
            node.bounds_px.y,
            node.bounds_px.width,
            node.bounds_px.height,
        ));
    }
    format!("{}\n", lines.join("\n"))
}

fn render_audit_text(report: &A11yAuditReport) -> String {
    let mut lines = vec![format!(
        "a11y audit passed={} checked={} errors={} warnings={}",
        report.passed, report.checked_nodes, report.error_count, report.warning_count
    )];
    for issue in &report.issues {
        let sev = match issue.severity {
            AuditSeverity::Error => "error",
            AuditSeverity::Warning => "warning",
        };
        lines.push(format!("[{sev}] {}: {}", issue.rule, issue.message));
    }
    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
mod geometry_tests {
    use super::DisplayGeometry;

    #[test]
    fn only_ready_frames_with_known_orientation_supply_tap_bounds() {
        let mut frame = DisplayGeometry {
            ok: true,
            frames_received: 1,
            width: 400,
            height: 800,
            orientation: "portrait".into(),
        };
        assert_eq!(frame.viewport(), Some((400, 800)));
        frame.orientation = "portrait-upside-down".into();
        assert_eq!(frame.viewport(), Some((400, 800)));
        for orientation in ["landscape-left", "landscape-right"] {
            frame.orientation = orientation.into();
            assert_eq!(frame.viewport(), Some((800, 400)));
        }
        frame.orientation = "unknown".into();
        assert_eq!(frame.viewport(), None);
        frame.orientation = "portrait".into();
        frame.frames_received = 0;
        assert_eq!(frame.viewport(), None);
        frame.frames_received = 1;
        frame.width = u32::MAX;
        assert_eq!(frame.viewport(), None);
        frame.width = 400;
        frame.ok = false;
        assert_eq!(frame.viewport(), None);
    }
}

#[cfg(test)]
mod wait_tests {
    use super::poll_ocr;

    fn png(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, png::EncodingError> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.write_header()?.write_image_data(pixels)?;
        Ok(bytes)
    }

    #[test]
    fn only_consecutive_identical_ocr_inputs_skip_recognition()
    -> Result<(), Box<dyn std::error::Error>> {
        let portrait = png(1, 2, &[0, 255])?;
        let changed = png(1, 2, &[0, 254])?;
        let landscape = png(2, 1, &[0, 254])?;
        let mut previous = None;
        let mut poll = |frame| poll_ocr("device", Ok(Some(frame)), &mut previous);
        assert!(poll(portrait.clone())?.is_some());
        assert!(poll(portrait.clone())?.is_none());
        assert!(poll(portrait.clone())?.is_none());
        assert!(poll(changed)?.is_some());
        assert!(poll(landscape)?.is_some());
        assert!(poll(portrait)?.is_some());
        Ok(())
    }

    #[test]
    fn failed_captures_and_decodes_invalidate_the_previous_miss()
    -> Result<(), Box<dyn std::error::Error>> {
        let frame = png(1, 2, &[0, 255])?;
        let mut previous = None;
        let mut poll = |capture| poll_ocr("device", capture, &mut previous);
        assert!(poll(Ok(Some(frame.clone())))?.is_some());
        for failure in [Err("disconnected".to_owned()), Ok(None), Ok(Some(vec![0]))] {
            assert!(poll(failure).is_err());
            assert!(poll(Ok(Some(frame.clone())))?.is_some());
        }
        Ok(())
    }
}
