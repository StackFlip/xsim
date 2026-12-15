#![forbid(unsafe_code)]
//! Host/guest `perf_event_open` CPU profiler, `perf.data`/`perf script` parser,
//! folded-stack emitter, Darwin symbolicator, and interactive SVG flamegraph generator.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, resolve_booted_session};
use crate::{EXIT_INVALID_STATE, EXIT_USAGE, SimctlCommand, SimctlParseError};

/// Parsed `simctl profile` subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileAction {
    Record {
        device: String,
        pid: Option<u32>,
        duration_secs: u32,
        freq_hz: u32,
        folded_out: Option<PathBuf>,
        svg_out: Option<PathBuf>,
        json: bool,
    },
    Fold {
        input: PathBuf,
        output: Option<PathBuf>,
        symbols_json: Option<PathBuf>,
        json: bool,
    },
    Flamegraph {
        input: PathBuf,
        output: PathBuf,
        title: String,
        symbols_json: Option<PathBuf>,
        json: bool,
    },
    Inspect {
        input: PathBuf,
        top_n: usize,
        json: bool,
    },
}

/// Summary metadata parsed from a Linux `PERFILE2` (`perf.data`) header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerfDataHeader {
    pub magic: String,
    pub header_size: u64,
    pub attr_size: u64,
    pub attrs_offset: u64,
    pub attrs_size: u64,
    pub data_offset: u64,
    pub data_size: u64,
}

/// Ranked hot-leaf frame summary extracted from folded stacks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HotFrame {
    pub frame: String,
    pub self_samples: u64,
    pub total_samples: u64,
    pub pct: f64,
}

/// Full profile summary output JSON (`simctl profile ... --json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileSummary {
    pub total_samples: u64,
    pub unique_stacks: usize,
    pub top_frames: Vec<HotFrame>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folded_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub svg_path: Option<String>,
}

/// Parse `simctl profile <record|fold|flamegraph|inspect> ...`.
///
/// # Errors
/// Returns [`SimctlParseError`] on missing args or invalid flags.
pub fn parse_profile(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((action, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "profile",
            arg: "<record|fold|flamegraph|inspect>",
        });
    };
    let parsed = match action.as_str() {
        "record" => parse_record(rest)?,
        "fold" => parse_fold(rest)?,
        "flamegraph" => parse_flamegraph(rest)?,
        "inspect" => parse_inspect(rest)?,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "profile",
                flag: action.clone(),
            });
        }
    };
    Ok(SimctlCommand::Profile { action: parsed })
}

fn parse_record(args: &[String]) -> Result<ProfileAction, SimctlParseError> {
    let mut device: Option<String> = None;
    let mut pid = None;
    let mut duration_secs = 5_u32;
    let mut freq_hz = 99_u32;
    let mut folded_out = None;
    let mut svg_out = None;
    let mut json = false;
    let mut i = 0_usize;
    while i < args.len() {
        let tok = args.get(i).map_or_default(String::as_str);
        match tok {
            "--pid" => {
                i += 1;
                pid = Some(parse_u32_pos(args, i, "--pid")?);
            }
            "--duration" => {
                i += 1;
                duration_secs = parse_u32_pos(args, i, "--duration")?;
            }
            "--freq" => {
                i += 1;
                freq_hz = parse_u32_pos(args, i, "--freq")?;
            }
            "--folded" => {
                i += 1;
                folded_out = Some(PathBuf::from(req_arg(args, i, "--folded")?));
            }
            "--svg" => {
                i += 1;
                svg_out = Some(PathBuf::from(req_arg(args, i, "--svg")?));
            }
            "-j" | "--json" => json = true,
            _ if tok.starts_with('-') => return Err(bad_prof_flag(tok.to_owned())),
            _ if device.is_none() => device = Some(tok.to_owned()),
            _ => return Err(bad_prof_flag(tok.to_owned())),
        }
        i += 1;
    }
    Ok(ProfileAction::Record {
        device: device.ok_or(SimctlParseError::MissingArg {
            subcommand: "profile",
            arg: "<device>",
        })?,
        pid,
        duration_secs,
        freq_hz,
        folded_out,
        svg_out,
        json,
    })
}

fn parse_fold(args: &[String]) -> Result<ProfileAction, SimctlParseError> {
    let mut input = None;
    let mut output = None;
    let mut symbols_json = None;
    let mut json = false;
    let mut i = 0_usize;
    while i < args.len() {
        let tok = args.get(i).map_or_default(String::as_str);
        match tok {
            "--input" | "-i" => {
                i += 1;
                input = Some(PathBuf::from(req_arg(args, i, "--input")?));
            }
            "--output" | "-o" => {
                i += 1;
                output = Some(PathBuf::from(req_arg(args, i, "-o")?));
            }
            "--symbols" => {
                i += 1;
                symbols_json = Some(PathBuf::from(req_arg(args, i, "--symbols")?));
            }
            "-j" | "--json" => json = true,
            _ if tok.starts_with('-') => return Err(bad_prof_flag(tok.to_owned())),
            _ if input.is_none() => input = Some(PathBuf::from(tok)),
            _ => return Err(bad_prof_flag(tok.to_owned())),
        }
        i += 1;
    }
    Ok(ProfileAction::Fold {
        input: input.ok_or(SimctlParseError::MissingArg {
            subcommand: "profile",
            arg: "<input>",
        })?,
        output,
        symbols_json,
        json,
    })
}

fn parse_flamegraph(args: &[String]) -> Result<ProfileAction, SimctlParseError> {
    let mut input = None;
    let mut output = None;
    let mut title = "xsim CPU Flamegraph".to_owned();
    let mut symbols_json = None;
    let mut json = false;
    let mut i = 0_usize;
    while i < args.len() {
        let tok = args.get(i).map_or_default(String::as_str);
        match tok {
            "--input" | "-i" => {
                i += 1;
                input = Some(PathBuf::from(req_arg(args, i, "--input")?));
            }
            "--output" | "-o" => {
                i += 1;
                output = Some(PathBuf::from(req_arg(args, i, "-o")?));
            }
            "--title" => {
                i += 1;
                req_arg(args, i, "--title")?.clone_into(&mut title);
            }
            "--symbols" => {
                i += 1;
                symbols_json = Some(PathBuf::from(req_arg(args, i, "--symbols")?));
            }
            "-j" | "--json" => json = true,
            _ if tok.starts_with('-') => return Err(bad_prof_flag(tok.to_owned())),
            _ if input.is_none() => input = Some(PathBuf::from(tok)),
            _ => return Err(bad_prof_flag(tok.to_owned())),
        }
        i += 1;
    }
    Ok(ProfileAction::Flamegraph {
        input: input.ok_or(SimctlParseError::MissingArg {
            subcommand: "profile",
            arg: "<input>",
        })?,
        output: output.ok_or(SimctlParseError::MissingArg {
            subcommand: "profile",
            arg: "-o <out.svg>",
        })?,
        title,
        symbols_json,
        json,
    })
}

fn parse_inspect(args: &[String]) -> Result<ProfileAction, SimctlParseError> {
    let mut input = None;
    let mut top_n = 10_usize;
    let mut json = false;
    let mut i = 0_usize;
    while i < args.len() {
        let tok = args.get(i).map_or_default(String::as_str);
        match tok {
            "--input" | "-i" => {
                i += 1;
                input = Some(PathBuf::from(req_arg(args, i, "--input")?));
            }
            "--top" => {
                i += 1;
                top_n = usize::try_from(parse_u32_pos(args, i, "--top")?).unwrap_or(10);
            }
            "-j" | "--json" => json = true,
            _ if tok.starts_with('-') => return Err(bad_prof_flag(tok.to_owned())),
            _ if input.is_none() => input = Some(PathBuf::from(tok)),
            _ => return Err(bad_prof_flag(tok.to_owned())),
        }
        i += 1;
    }
    Ok(ProfileAction::Inspect {
        input: input.ok_or(SimctlParseError::MissingArg {
            subcommand: "profile",
            arg: "<input>",
        })?,
        top_n,
        json,
    })
}

fn req_arg<'a>(
    args: &'a [String],
    idx: usize,
    arg: &'static str,
) -> Result<&'a str, SimctlParseError> {
    args.get(idx)
        .map(String::as_str)
        .ok_or(SimctlParseError::MissingArg {
            subcommand: "profile",
            arg,
        })
}

fn parse_u32_pos(args: &[String], idx: usize, arg: &'static str) -> Result<u32, SimctlParseError> {
    let raw = req_arg(args, idx, arg)?;
    raw.parse::<u32>()
        .ok()
        .filter(|&v| v >= 1)
        .ok_or_else(|| bad_prof_flag(format!("{arg} {raw}")))
}

fn bad_prof_flag(flag: String) -> SimctlParseError {
    SimctlParseError::UnknownFlag {
        subcommand: "profile",
        flag,
    }
}

/// Execute [`ProfileAction`].
#[must_use]
pub fn exec_profile(ctx: &SimctlContext, action: &ProfileAction) -> SimctlOutcome {
    match action {
        ProfileAction::Record {
            device,
            pid,
            duration_secs,
            freq_hz,
            folded_out,
            svg_out,
            json,
        } => exec_record(
            ctx,
            device,
            *pid,
            *duration_secs,
            *freq_hz,
            folded_out.as_deref(),
            svg_out.as_deref(),
            *json,
        ),
        ProfileAction::Fold {
            input,
            output,
            symbols_json,
            json,
        } => exec_fold(input, output.as_deref(), symbols_json.as_deref(), *json),
        ProfileAction::Flamegraph {
            input,
            output,
            title,
            symbols_json,
            json,
        } => exec_flamegraph(input, output, title, symbols_json.as_deref(), *json),
        ProfileAction::Inspect { input, top_n, json } => exec_inspect(input, *top_n, *json),
    }
}

fn profile_target_pid(explicit_pid: Option<u32>, rec: &crate::store::SessionRecord) -> Option<u32> {
    #[derive(Deserialize)]
    struct FleetBinding {
        gpud_pid: u32,
    }

    explicit_pid
        .or(rec.container_pid)
        .or(rec.gpud_pid)
        .or_else(|| {
            let path = rec.session_dir.join("fleet-gpud.json");
            let binding: FleetBinding = xsim_runtime::supervisor::read_json_file(&path).ok()?;
            (binding.gpud_pid > 0).then_some(binding.gpud_pid)
        })
}

#[expect(clippy::too_many_arguments, reason = "CLI profile record parameters")]
fn exec_record(
    ctx: &SimctlContext,
    device: &str,
    explicit_pid: Option<u32>,
    duration_secs: u32,
    freq_hz: u32,
    folded_out: Option<&Path>,
    svg_out: Option<&Path>,
    json: bool,
) -> SimctlOutcome {
    let (_dev, rec, _rts) = match resolve_booted_session(ctx, device) {
        Ok(t) => t,
        Err(out) => return out,
    };
    let Some(target_pid) = profile_target_pid(explicit_pid, &rec) else {
        return SimctlOutcome::err(
            EXIT_INVALID_STATE,
            "no target container or GPU daemon PID found to profile",
        );
    };
    let perf_bin = find_perf_binary();
    let Some(perf) = perf_bin else {
        return SimctlOutcome::err(EXIT_USAGE, "linux `perf` binary not found in PATH");
    };
    let perf_data = rec.session_dir.join("profile.perf.data");
    let record_out = Command::new(&perf)
        .args([
            "record",
            "-F",
            &freq_hz.to_string(),
            "-g",
            "-p",
            &target_pid.to_string(),
            "-o",
            &perf_data.display().to_string(),
            "--",
            "sleep",
            &duration_secs.to_string(),
        ])
        .output();
    match record_out {
        Ok(o) if o.status.success() => {}
        Ok(o) => {
            return SimctlOutcome::err(
                EXIT_INVALID_STATE,
                format!(
                    "perf record failed: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
            );
        }
        Err(err) => return SimctlOutcome::err(1, format!("spawn perf record: {err}")),
    }
    let script_out = Command::new(&perf)
        .args(["script", "-i", &perf_data.display().to_string()])
        .output();
    let script_text = match script_out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => {
            return SimctlOutcome::err(
                1,
                format!(
                    "perf script failed: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
            );
        }
        Err(err) => return SimctlOutcome::err(1, format!("spawn perf script: {err}")),
    };
    let stacks = match parse_perf_script_stacks(&script_text, &BTreeMap::new()) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    write_profile_outputs(&stacks, folded_out, svg_out, "xsim Guest Profile", json)
}

fn exec_fold(
    input: &Path,
    output: Option<&Path>,
    symbols_json: Option<&Path>,
    json: bool,
) -> SimctlOutcome {
    let raw = match fs::read_to_string(input) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, format!("read {}: {err}", input.display())),
    };
    let syms = match load_symbol_map(symbols_json) {
        Ok(m) => m,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let stacks = match parse_stacks_auto(&raw, &syms) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let folded_text = render_folded_stacks(&stacks);
    if let Some(dest) = output
        && let Err(err) = fs::write(dest, &folded_text)
    {
        return SimctlOutcome::err(1, format!("write {}: {err}", dest.display()));
    }
    if json {
        let mut summary = summarize_stacks(&stacks, 10);
        summary.folded_path = output.map(|p| p.display().to_string());
        return json_outcome(&summary);
    }
    SimctlOutcome::ok_text(folded_text)
}

fn exec_flamegraph(
    input: &Path,
    output: &Path,
    title: &str,
    symbols_json: Option<&Path>,
    json: bool,
) -> SimctlOutcome {
    let raw = match fs::read_to_string(input) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, format!("read {}: {err}", input.display())),
    };
    let syms = match load_symbol_map(symbols_json) {
        Ok(m) => m,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let stacks = match parse_stacks_auto(&raw, &syms) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    write_profile_outputs(&stacks, None, Some(output), title, json)
}

fn exec_inspect(input: &Path, top_n: usize, json: bool) -> SimctlOutcome {
    let bytes = match fs::read(input) {
        Ok(b) => b,
        Err(err) => return SimctlOutcome::err(1, format!("read {}: {err}", input.display())),
    };
    if bytes.starts_with(b"PERFILE2") {
        let hdr = match parse_perf_data_header(&bytes) {
            Ok(h) => h,
            Err(err) => return SimctlOutcome::err(1, err),
        };
        return if json {
            json_outcome(&hdr)
        } else {
            SimctlOutcome::ok_text(format!(
                "magic={} header={} data_offset={} data_size={}\n",
                hdr.magic, hdr.header_size, hdr.data_offset, hdr.data_size
            ))
        };
    }
    let raw = String::from_utf8_lossy(&bytes);
    let stacks = match parse_stacks_auto(&raw, &BTreeMap::new()) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let summary = summarize_stacks(&stacks, top_n);
    if json {
        return json_outcome(&summary);
    }
    let lines: Vec<String> = summary
        .top_frames
        .iter()
        .map(|f| format!("{:>6} ({:>5.1}%) {}", f.total_samples, f.pct, f.frame))
        .collect();
    SimctlOutcome::ok_text(format!("{}\n", lines.join("\n")))
}

fn write_profile_outputs(
    stacks: &BTreeMap<String, u64>,
    folded_out: Option<&Path>,
    svg_out: Option<&Path>,
    title: &str,
    json: bool,
) -> SimctlOutcome {
    if let Some(dest) = folded_out
        && let Err(err) = fs::write(dest, render_folded_stacks(stacks))
    {
        return SimctlOutcome::err(1, format!("write {}: {err}", dest.display()));
    }
    if let Some(dest) = svg_out {
        let svg = generate_flamegraph_svg(stacks, title);
        if let Err(err) = fs::write(dest, svg) {
            return SimctlOutcome::err(1, format!("write {}: {err}", dest.display()));
        }
    }
    let mut summary = summarize_stacks(stacks, 10);
    summary.folded_path = folded_out.map(|p| p.display().to_string());
    summary.svg_path = svg_out.map(|p| p.display().to_string());
    if json {
        return json_outcome(&summary);
    }
    SimctlOutcome::ok_text(format!(
        "samples={} unique_stacks={}\n",
        summary.total_samples, summary.unique_stacks
    ))
}

fn find_perf_binary() -> Option<PathBuf> {
    for candidate in ["/usr/bin/perf", "/bin/perf"] {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

fn load_symbol_map(path: Option<&Path>) -> Result<BTreeMap<String, String>, String> {
    let Some(p) = path else {
        return Ok(BTreeMap::new());
    };
    let raw = fs::read_to_string(p).map_err(|e| format!("read symbols {}: {e}", p.display()))?;
    serde_json::from_str::<BTreeMap<String, String>>(&raw)
        .map_err(|e| format!("parse symbol map JSON: {e}"))
}

/// Parse a `PERFILE2` binary `perf.data` header purely in Rust.
///
/// # Errors
/// Returns an error string when the header is shorter than 104 bytes or lacks `PERFILE2`.
pub fn parse_perf_data_header(bytes: &[u8]) -> Result<PerfDataHeader, String> {
    let hdr = bytes
        .get(..104)
        .ok_or_else(|| "truncated perf.data header (< 104 bytes)".to_owned())?;
    let magic = hdr.get(..8).unwrap_or(&[]);
    if magic != b"PERFILE2" {
        return Err("invalid perf.data header: missing PERFILE2 magic".to_owned());
    }
    Ok(PerfDataHeader {
        magic: "PERFILE2".to_owned(),
        header_size: read_u64_le(hdr, 8),
        attr_size: read_u64_le(hdr, 16),
        attrs_offset: read_u64_le(hdr, 24),
        attrs_size: read_u64_le(hdr, 32),
        data_offset: read_u64_le(hdr, 40),
        data_size: read_u64_le(hdr, 48),
    })
}

fn read_u64_le(bytes: &[u8], off: usize) -> u64 {
    let slice = bytes.get(off..off + 8).unwrap_or(&[]);
    let Ok(arr) = <[u8; 8]>::try_from(slice) else {
        return 0;
    };
    u64::from_le_bytes(arr)
}

/// Parse either `perf script` or collapsed `.folded` stack lines into `BTreeMap<stack, count>`.
///
/// # Errors
/// Returns an error string when no valid samples are present.
pub fn parse_stacks_auto(
    raw: &str,
    symbols: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, u64>, String> {
    if let Ok(folded) = parse_folded_stacks(raw, symbols)
        && !folded.is_empty()
    {
        return Ok(folded);
    }
    parse_perf_script_stacks(raw, symbols)
}

/// Parse collapsed flamegraph lines (`a;b;c <count>`).
///
/// # Errors
/// Returns an error string when no valid folded lines are found.
pub fn parse_folded_stacks(
    raw: &str,
    symbols: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, u64>, String> {
    let mut out: BTreeMap<String, u64> = BTreeMap::new();
    for line in raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let Some((stack_part, count_str)) = line.rsplit_once(' ') else {
            continue;
        };
        let Ok(cnt) = count_str.trim().parse::<u64>() else {
            continue;
        };
        let resolved: Vec<String> = stack_part
            .split(';')
            .map(|f| resolve_frame_name(f.trim(), symbols))
            .collect();
        let entry = out.entry(resolved.join(";")).or_insert(0);
        *entry = entry.saturating_add(cnt);
    }
    if out.is_empty() {
        return Err("no collapsed stack lines found".to_owned());
    }
    Ok(out)
}

/// Parse `perf script` text output (`comm pid ...` headers followed by indented call frames).
///
/// # Errors
/// Returns an error string when zero call-stack samples are found.
pub fn parse_perf_script_stacks(
    raw: &str,
    symbols: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, u64>, String> {
    let mut out: BTreeMap<String, u64> = BTreeMap::new();
    let mut cur_comm: Option<String> = None;
    let mut cur_frames: Vec<String> = Vec::new();
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            flush_perf_sample(&mut cur_comm, &mut cur_frames, &mut out);
            continue;
        }
        if !raw_line.starts_with(char::is_whitespace) {
            flush_perf_sample(&mut cur_comm, &mut cur_frames, &mut out);
            cur_comm = trimmed.split_whitespace().next().map(str::to_owned);
            continue;
        }
        if let Some(frame) = parse_perf_frame_line(trimmed, symbols) {
            cur_frames.push(frame);
        }
    }
    flush_perf_sample(&mut cur_comm, &mut cur_frames, &mut out);
    if out.is_empty() {
        return Err("no perf script stack samples found".to_owned());
    }
    Ok(out)
}

fn flush_perf_sample(
    comm: &mut Option<String>,
    frames: &mut Vec<String>,
    out: &mut BTreeMap<String, u64>,
) {
    let Some(proc_name) = comm.take() else {
        frames.clear();
        return;
    };
    if !frames.is_empty() {
        frames.reverse();
        let stack = format!("{proc_name};{}", frames.join(";"));
        let entry = out.entry(stack).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    frames.clear();
}

fn parse_perf_frame_line(line: &str, symbols: &BTreeMap<String, String>) -> Option<String> {
    let mut parts = line.split_whitespace();
    let addr = parts.next()?;
    let rest = parts.collect::<Vec<_>>().join(" ");
    let raw_sym = rest
        .rsplit_once(" (")
        .map_or(rest.as_str(), |(sym, _dso)| sym)
        .split('+')
        .next()
        .unwrap_or("")
        .trim();
    if raw_sym.is_empty() || raw_sym == "[unknown]" {
        Some(resolve_frame_name(addr, symbols))
    } else {
        Some(resolve_frame_name(raw_sym, symbols))
    }
}

fn resolve_frame_name(raw: &str, symbols: &BTreeMap<String, String>) -> String {
    if let Some(mapped) = symbols.get(raw) {
        return mapped.clone();
    }
    let normalized = raw.strip_prefix("0x").unwrap_or(raw);
    let prefixed = format!("0x{normalized}");
    symbols
        .get(&prefixed)
        .cloned()
        .unwrap_or_else(|| raw.to_owned())
}

/// Render folded stack lines sorted deterministically.
#[must_use]
pub fn render_folded_stacks(stacks: &BTreeMap<String, u64>) -> String {
    let lines: Vec<String> = stacks.iter().map(|(s, c)| format!("{s} {c}")).collect();
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

/// Aggregate total samples and top hot frames.
#[must_use]
pub fn summarize_stacks(stacks: &BTreeMap<String, u64>, top_n: usize) -> ProfileSummary {
    let total_samples: u64 = stacks.values().sum();
    let mut inclusive: BTreeMap<String, u64> = BTreeMap::new();
    let mut self_cnt: BTreeMap<String, u64> = BTreeMap::new();
    for (stack, &cnt) in stacks {
        let frames: Vec<&str> = stack.split(';').collect();
        for &f in &frames {
            let entry = inclusive.entry(f.to_owned()).or_insert(0);
            *entry = entry.saturating_add(cnt);
        }
        if let Some(&leaf) = frames.last() {
            let entry = self_cnt.entry(leaf.to_owned()).or_insert(0);
            *entry = entry.saturating_add(cnt);
        }
    }
    let denom = u32::try_from(total_samples).unwrap_or(u32::MAX).max(1);
    let mut ranked: Vec<HotFrame> = inclusive
        .into_iter()
        .map(|(frame, total)| HotFrame {
            frame: frame.clone(),
            self_samples: self_cnt.get(&frame).copied().unwrap_or(0),
            total_samples: total,
            pct: (f64::from(u32::try_from(total).unwrap_or(u32::MAX)) * 100.0) / f64::from(denom),
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.total_samples
            .cmp(&a.total_samples)
            .then_with(|| a.frame.cmp(&b.frame))
    });
    ranked.truncate(top_n);
    ProfileSummary {
        total_samples,
        unique_stacks: stacks.len(),
        top_frames: ranked,
        folded_path: None,
        svg_path: None,
    }
}

/// Generate a standalone interactive SVG flamegraph purely in Rust.
#[must_use]
pub fn generate_flamegraph_svg(stacks: &BTreeMap<String, u64>, title: &str) -> String {
    let total: u64 = stacks.values().sum();
    if total == 0 {
        return format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 1200 120\"><text x=\"20\" y=\"60\">{}: empty profile</text></svg>\n",
            escape_svg(title)
        );
    }
    let max_depth = stacks
        .keys()
        .map(|s| s.split(';').count())
        .max()
        .unwrap_or(1);
    let box_h = 18_usize;
    let margin_top = 46_usize;
    let margin_bot = 24_usize;
    let height = margin_top + (max_depth * box_h) + margin_bot;
    let width = 1200.0_f64;
    let total_f = f64::from(u32::try_from(total).unwrap_or(u32::MAX).max(1));

    let spans = collect_flame_spans(stacks);
    let mut rects = Vec::with_capacity(spans.len());
    for span in spans {
        let xf = f64::from(u32::try_from(span.x_start).unwrap_or(u32::MAX)) / total_f;
        let wf = f64::from(u32::try_from(span.samples).unwrap_or(u32::MAX)) / total_f;
        let px_x = 10.0 + xf * (width - 20.0);
        let px_w = (wf * (width - 20.0)).max(0.5);
        if px_w < 1.0 {
            continue;
        }
        let px_y = margin_top + (max_depth.saturating_sub(span.depth + 1)) * box_h;
        let pct = wf * 100.0;
        let fill = flame_color(&span.label);
        let esc = escape_svg(&span.label);
        let text_el = if px_w >= 42.0 {
            let max_chars = ((px_w - 6.0) / 7.0).floor();
            let short = truncate_label(&span.label, max_chars);
            format!(
                "<text x=\"{:.1}\" y=\"{}\" font-size=\"11\" fill=\"#111\">{}</text>",
                px_x + 3.0,
                px_y + 13,
                escape_svg(&short)
            )
        } else {
            String::new()
        };
        rects.push(format!(
            "<g><title>{esc} ({} samples, {pct:.1}%)</title><rect x=\"{px_x:.1}\" y=\"{px_y}\" width=\"{px_w:.1}\" height=\"{}\" fill=\"{fill}\" rx=\"2\" stroke=\"#fff\" stroke-width=\"0.5\"/>{text_el}</g>",
            span.samples,
            box_h - 1
        ));
    }
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 1200 {height}\" font-family=\"monospace\">\n\
         <rect width=\"1200\" height=\"{height}\" fill=\"#fafafa\"/>\n\
         <text x=\"600\" y=\"26\" text-anchor=\"middle\" font-size=\"16\" font-weight=\"bold\" fill=\"#111\">{} ({total} samples)</text>\n\
         {}\n</svg>\n",
        escape_svg(title),
        rects.join("\n")
    )
}

struct FlameSpan {
    depth: usize,
    x_start: u64,
    samples: u64,
    label: String,
}

fn collect_flame_spans(stacks: &BTreeMap<String, u64>) -> Vec<FlameSpan> {
    let mut active: Vec<(String, u64, u64)> = Vec::new();
    let mut done = Vec::new();
    let mut cursor = 0_u64;
    for (stack, &cnt) in stacks {
        let frames: Vec<&str> = stack.split(';').collect();
        let common = active
            .iter()
            .zip(frames.iter())
            .take_while(|((lbl, _, _), frame)| lbl == *frame)
            .count();
        while active.len() > common {
            if let Some((label, x_start, samples)) = active.pop() {
                done.push(FlameSpan {
                    depth: active.len(),
                    x_start,
                    samples,
                    label,
                });
            }
        }
        for (_, _, samples) in &mut active {
            *samples = samples.saturating_add(cnt);
        }
        for &frame in frames.get(common..).unwrap_or(&[]) {
            active.push((frame.to_owned(), cursor, cnt));
        }
        cursor = cursor.saturating_add(cnt);
    }
    while let Some((label, x_start, samples)) = active.pop() {
        done.push(FlameSpan {
            depth: active.len(),
            x_start,
            samples,
            label,
        });
    }
    done
}

fn flame_color(label: &str) -> String {
    let mut hash = 2_166_136_261_u32;
    for b in label.bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(16_777_619);
    }
    let red = 205 + (hash % 48);
    let green = 80 + ((hash >> 8) % 130);
    let blue = 25 + ((hash >> 16) % 55);
    format!("rgb({red},{green},{blue})")
}

fn truncate_label(label: &str, max_chars: f64) -> String {
    if max_chars <= 1.0 {
        return String::new();
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "max_chars checked > 1.0 and clamped"
    )]
    let limit = (max_chars.min(200.0)) as usize;
    let chars: Vec<char> = label.chars().collect();
    if chars.len() <= limit {
        label.to_owned()
    } else if limit <= 2 {
        chars.into_iter().take(limit).collect()
    } else {
        let mut s: String = chars.into_iter().take(limit - 1).collect();
        s.push('~');
        s
    }
}

fn escape_svg(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiler_only_uses_valid_fleet_pid_as_last_resort() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(format!("/tmp/xsim-profile-{}-{stamp}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut rec = serde_json::from_value(serde_json::json!({
            "udid": "D1", "engine": "podman", "container_name": "test",
            "socket_dir": root, "session_dir": root,
        }))
        .unwrap();
        let path = root.join("fleet-gpud.json");
        assert_eq!(profile_target_pid(None, &rec), None);
        for invalid in ["{", "{}", r#"{"gpud_pid":0}"#, r#"{"gpud_pid":-1}"#] {
            fs::write(&path, invalid).unwrap();
            assert_eq!(profile_target_pid(None, &rec), None);
        }
        fs::write(path, r#"{"shared":true,"gpud_pid":44}"#).unwrap();
        assert_eq!(profile_target_pid(None, &rec), Some(44));
        rec.gpud_pid = Some(33);
        assert_eq!(profile_target_pid(None, &rec), Some(33));
        rec.container_pid = Some(22);
        assert_eq!(profile_target_pid(None, &rec), Some(22));
        assert_eq!(profile_target_pid(Some(11), &rec), Some(11));
        fs::remove_dir_all(root).unwrap();
    }
}
