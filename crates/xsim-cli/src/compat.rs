//! CLI dispatcher for `xsim compat` (`catalog`, `audit`, and `matrix`).

use std::fmt::{Arguments, Write as _};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use xsim_core::compat::compat_catalog_entries;
use xsim_core::compat_audit::{AuditReport, audit_log_dir};
use xsim_core::compat_matrix::{
    CompatibilityMatrixInput, ContractSuiteReport, CorpusReport, NamedAuditSummary,
    StaticScanReport, render_compatibility_matrix_md,
};

use crate::{CliOutcome, EXIT_USAGE, json_ok};

const COMPAT_USAGE: &str = "usage: xsim compat <catalog [--json] | audit <logs-dir> [--json] [--strict] | matrix --scan <scan.json> --out-md <out.md> [...]>";

/// Dispatch `xsim compat` subcommands.
#[must_use]
pub fn handle_compat(args: &[String]) -> CliOutcome {
    let Some((sub, rest)) = args.split_first() else {
        return CliOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: format!("{COMPAT_USAGE}\n"),
        };
    };
    match sub.as_str() {
        "catalog" => handle_catalog(rest),
        "audit" => handle_audit(rest),
        "matrix" => handle_matrix(rest),
        "--help" | "-h" => CliOutcome {
            exit_code: 0,
            stdout: format!("{COMPAT_USAGE}\n"),
            stderr: String::new(),
        },
        other => CliOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: format!("unknown compat subcommand `{other}`\n{COMPAT_USAGE}\n"),
        },
    }
}

fn handle_catalog(args: &[String]) -> CliOutcome {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "--help" | "-h" => {
                return CliOutcome {
                    exit_code: 0,
                    stdout: "usage: xsim compat catalog [--json]\n".to_owned(),
                    stderr: String::new(),
                };
            }
            other => {
                return CliOutcome {
                    exit_code: EXIT_USAGE,
                    stdout: String::new(),
                    stderr: format!("unknown compat catalog flag `{other}`\n"),
                };
            }
        }
    }
    let entries = compat_catalog_entries();
    if json {
        return json_ok(&entries);
    }
    let mut out = String::new();
    push_fmt(
        &mut out,
        format_args!("xsim compatibility catalog ({} entries)\n", entries.len()),
    );
    for entry in &entries {
        let code = entry.code.map_or_else(|| "-".to_owned(), |c| c.to_string());
        push_fmt(
            &mut out,
            format_args!(
                "{:?}\t{code}\t{}\t{:?}\t{}\n",
                entry.kind, entry.symbol, entry.tier, entry.expected_errno
            ),
        );
    }
    CliOutcome {
        exit_code: 0,
        stdout: out,
        stderr: String::new(),
    }
}

fn handle_audit(args: &[String]) -> CliOutcome {
    let mut dir: Option<PathBuf> = None;
    let mut json = false;
    let mut strict = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "--strict" => strict = true,
            "--help" | "-h" => {
                return CliOutcome {
                    exit_code: 0,
                    stdout: "usage: xsim compat audit <logs-dir> [--json] [--strict]\n".to_owned(),
                    stderr: String::new(),
                };
            }
            val if val.starts_with('-') => {
                return CliOutcome {
                    exit_code: EXIT_USAGE,
                    stdout: String::new(),
                    stderr: format!("unknown compat audit flag `{val}`\n"),
                };
            }
            val => {
                if dir.is_some() {
                    return CliOutcome {
                        exit_code: EXIT_USAGE,
                        stdout: String::new(),
                        stderr: "expected exactly one <logs-dir> argument\n".to_owned(),
                    };
                }
                dir = Some(PathBuf::from(val));
            }
        }
    }
    let Some(logs_dir) = dir else {
        return CliOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: "usage: xsim compat audit <logs-dir> [--json] [--strict]\n".to_owned(),
        };
    };
    let report = match audit_log_dir(&logs_dir) {
        Ok(r) => r,
        Err(err) => {
            return CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("compat audit error: {err}\n"),
            };
        }
    };
    let mut outcome = if json {
        json_ok(&report)
    } else {
        CliOutcome {
            exit_code: 0,
            stdout: format_audit_text(&report),
            stderr: String::new(),
        }
    };
    if strict && !report.passed && outcome.exit_code == 0 {
        outcome.exit_code = 1;
    }
    // A wrong directory must not look like a clean simulator.
    if strict && report.logs_scanned == 0 {
        outcome.exit_code = 1;
        outcome.stderr = format!(
            "compat audit error: no logs in `{}`; pass a device's session or host-logs directory\n",
            logs_dir.display()
        );
    }
    outcome
}

fn format_audit_text(report: &AuditReport) -> String {
    let mut out = String::new();
    push_fmt(
        &mut out,
        format_args!(
            "compat audit: passed={} logs={} total_refusals={} fatal={} tier1={} tier2={} tier3={}\n",
            report.passed,
            report.logs_scanned,
            report.total_refusals,
            report.fatal_fault_count,
            report.tier1_blocking_count,
            report.tier2_blocking_count,
            report.tier3_expected_count
        ),
    );
    for b in &report.buckets {
        push_fmt(
            &mut out,
            format_args!(
                "  {:?} {:?} {} {} count={} ({})\n",
                b.tier, b.kind, b.symbol, b.errno_or_kern_ret, b.count, b.process_name
            ),
        );
    }
    out
}

#[derive(Default)]
struct MatrixArgs {
    scan_path: Option<PathBuf>,
    contract_paths: Vec<PathBuf>,
    corpus_path: Option<PathBuf>,
    audit_specs: Vec<(String, PathBuf)>,
    generated_at: Option<String>,
    milestone: Option<String>,
    out_md: Option<PathBuf>,
    out_json: Option<PathBuf>,
}

fn handle_matrix(args: &[String]) -> CliOutcome {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return CliOutcome {
            exit_code: 0,
            stdout: "usage: xsim compat matrix --scan <scan.json> [--contracts <c.json>...] [--corpus <corpus.json>] [--audit <label>=<audit.json>...] [--generated-at <iso>] [--milestone <label>] --out-md <out.md> [--out-json <out.json>]\n".to_owned(),
            stderr: String::new(),
        };
    }
    let parsed = match parse_matrix_args(args) {
        Ok(p) => p,
        Err(msg) => {
            return CliOutcome {
                exit_code: EXIT_USAGE,
                stdout: String::new(),
                stderr: format!("compat matrix error: {msg}\n"),
            };
        }
    };
    match execute_matrix(&parsed) {
        Ok(msg) => CliOutcome {
            exit_code: 0,
            stdout: msg,
            stderr: String::new(),
        },
        Err(err) => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("compat matrix error: {err}\n"),
        },
    }
}

fn parse_matrix_args(args: &[String]) -> Result<MatrixArgs, String> {
    let mut parsed = MatrixArgs::default();
    let mut idx = 0_usize;
    while let Some(arg) = args.get(idx) {
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (arg.as_str(), None),
        };
        apply_matrix_flag(
            flag,
            || take_flag_value(flag, inline_val, args, &mut idx),
            &mut parsed,
        )?;
        idx = idx.saturating_add(1);
    }
    if parsed.scan_path.is_none() || parsed.out_md.is_none() {
        return Err("matrix requires both --scan <scan.json> and --out-md <out.md>".to_owned());
    }
    Ok(parsed)
}

fn take_flag_value(
    flag: &str,
    inline_val: Option<&str>,
    args: &[String],
    idx: &mut usize,
) -> Result<String, String> {
    if let Some(v) = inline_val {
        return Ok(v.to_owned());
    }
    let next_idx = idx.saturating_add(1);
    let Some(val) = args.get(next_idx) else {
        return Err(format!("missing value after `{flag}`"));
    };
    *idx = next_idx;
    Ok(val.clone())
}

fn apply_matrix_flag(
    flag: &str,
    value: impl FnOnce() -> Result<String, String>,
    out: &mut MatrixArgs,
) -> Result<(), String> {
    match flag {
        "--scan" => out.scan_path = Some(PathBuf::from(value()?)),
        "--contracts" => out.contract_paths.push(PathBuf::from(value()?)),
        "--corpus" => out.corpus_path = Some(PathBuf::from(value()?)),
        "--audit" => {
            let val = value()?;
            let Some((label, path)) = val.split_once('=') else {
                return Err(format!(
                    "expected <label>=<path> after --audit, got `{val}`"
                ));
            };
            if label.trim().is_empty() || path.trim().is_empty() {
                return Err(format!("invalid --audit `<label>=<path>`: `{val}`"));
            }
            out.audit_specs
                .push((label.trim().to_owned(), PathBuf::from(path.trim())));
        }
        "--generated-at" => out.generated_at = Some(value()?),
        "--milestone" => out.milestone = Some(value()?),
        "--out-md" => out.out_md = Some(PathBuf::from(value()?)),
        "--out-json" => out.out_json = Some(PathBuf::from(value()?)),
        other => return Err(format!("unknown compat matrix flag `{other}`")),
    }
    Ok(())
}

fn execute_matrix(args: &MatrixArgs) -> Result<String, String> {
    let scan_path = args
        .scan_path
        .as_deref()
        .ok_or_else(|| "missing --scan".to_owned())?;
    let out_md = args
        .out_md
        .as_deref()
        .ok_or_else(|| "missing --out-md".to_owned())?;
    let scan: StaticScanReport = read_json_file(scan_path)?;
    let mut contracts = Vec::with_capacity(args.contract_paths.len());
    for path in &args.contract_paths {
        contracts.push(read_json_file::<ContractSuiteReport>(path)?);
    }
    let corpus = match args.corpus_path.as_deref() {
        Some(path) => Some(read_json_file::<CorpusReport>(path)?),
        None => None,
    };
    let mut audits = Vec::with_capacity(args.audit_specs.len());
    for (label, path) in &args.audit_specs {
        let report: AuditReport = read_json_file(path)?;
        audits.push(NamedAuditSummary {
            label: label.clone(),
            report,
        });
    }
    let matrix_input = CompatibilityMatrixInput {
        generated_at: match &args.generated_at {
            Some(timestamp) => timestamp.clone(),
            None => matrix_timestamp(SystemTime::now())?,
        },
        milestone: args
            .milestone
            .clone()
            .unwrap_or_else(|| "Stage 4.3".to_owned()),
        scan,
        contracts,
        corpus,
        audits,
    };
    let markdown = render_compatibility_matrix_md(&matrix_input);
    write_parent_and_bytes(out_md, markdown.as_bytes())?;
    if let Some(json_path) = args.out_json.as_deref() {
        let json_body = serde_json::to_string_pretty(&matrix_input)
            .map_err(|err| format!("serialize matrix JSON failed: {err}"))?;
        write_parent_and_bytes(json_path, format!("{json_body}\n").as_bytes())?;
    }
    Ok(format!(
        "wrote compatibility matrix `{}`\n",
        out_md.display()
    ))
}

fn matrix_timestamp(now: SystemTime) -> Result<String, String> {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_err(|err| format!("system clock predates the Unix epoch: {err}"))?
        .as_secs();
    if seconds == 0 {
        return Err("system clock is at the Unix epoch".to_owned());
    }
    let mut days = seconds / 86_400;
    let hour = seconds / 3_600 % 24;
    let minute = seconds / 60 % 60;
    let second = seconds % 60;

    // Bound the calendar walk to four-digit Gregorian years.
    for year in 1970_u64..=9999 {
        let leap =
            year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
        let year_days = 365 + u64::from(leap);
        if days >= year_days {
            days -= year_days;
            continue;
        }
        let february = 28 + u64::from(leap);
        let months = [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        for (month, length) in (1..=12).zip(months) {
            if days < length {
                let day = days + 1;
                return Ok(format!(
                    "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
                ));
            }
            days -= length;
        }
    }
    Err("system clock exceeds year 9999".to_owned())
}

fn read_json_file<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = fs::read_to_string(path)
        .map_err(|err| format!("read `{}` failed: {err}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|err| format!("parse JSON `{}` failed: {err}", path.display()))
}

fn write_parent_and_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("create_dir_all `{}` failed: {err}", parent.display()))?;
    }
    fs::write(path, bytes).map_err(|err| format!("write `{}` failed: {err}", path.display()))
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "in-memory String fmt::Write is infallible"
)]
fn push_fmt(out: &mut String, args: Arguments<'_>) {
    let _ = out.write_fmt(args);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{PathBuf, UNIX_EPOCH, handle_audit, matrix_timestamp, parse_matrix_args};

    #[test]
    fn strict_audit_fails_when_it_finds_no_logs() {
        let dir = PathBuf::from(format!("/tmp/xsim-audit-empty-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("session/logs")).unwrap();
        let args = |dir: &std::path::Path, strict: bool| {
            let mut args = vec![dir.display().to_string()];
            args.extend(strict.then(|| "--strict".to_owned()));
            args
        };

        let strict = handle_audit(&args(&dir, true));
        assert_eq!(strict.exit_code, 1);
        assert!(strict.stdout.contains("logs=0"));
        assert!(strict.stderr.contains("no logs in"));
        assert_eq!(handle_audit(&args(&dir, false)).exit_code, 0);

        std::fs::write(dir.join("session/logs/a.stdout.log"), "ready\n").unwrap();
        let found = handle_audit(&args(&dir.join("session"), true));
        assert_eq!((found.exit_code, found.stderr.as_str()), (0, ""));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn matrix_distinguishes_unknown_flags_from_missing_values() {
        for arg in ["--unknown", "--unknown=value"] {
            assert_eq!(
                parse_matrix_args(&[arg.to_owned()]).err().as_deref(),
                Some("unknown compat matrix flag `--unknown`")
            );
        }
        assert_eq!(
            parse_matrix_args(&["--scan".to_owned()]).err().as_deref(),
            Some("missing value after `--scan`")
        );
    }

    #[test]
    fn formats_matrix_time_in_utc_across_calendar_boundaries() {
        for (seconds, expected) in [
            (1, "1970-01-01T00:00:01Z"),
            (951_868_799, "2000-02-29T23:59:59Z"),
            (1_797_078_896, "2026-12-12T12:34:56Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
            (253_402_300_799, "9999-12-31T23:59:59Z"),
        ] {
            let time = UNIX_EPOCH + Duration::from_secs(seconds);
            assert_eq!(matrix_timestamp(time).as_deref(), Ok(expected));
        }
    }

    #[test]
    fn rejects_unset_or_out_of_range_matrix_clocks() {
        assert!(matrix_timestamp(UNIX_EPOCH - Duration::from_secs(1)).is_err());
        for seconds in [0, 253_402_300_800] {
            assert!(matrix_timestamp(UNIX_EPOCH + Duration::from_secs(seconds)).is_err());
        }
    }
}
