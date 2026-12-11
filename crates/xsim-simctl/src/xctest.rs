//! Clean-room `XCTest` / `XCUITest` + Swift Testing harness, `.xcresult` / `JUnit` XML writers,
//! LLVM `.profdata` / LCOV coverage engine, and Stage G fleet-aligned pool test sharding.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use xsim_core::env::XsimPaths;

use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, load_reconciled_state};
use crate::store::resolve_device;
use crate::{EXIT_INVALID_DEVICE, EXIT_USAGE, SimctlCommand, SimctlParseError};

/// Subcommand action parsed under `simctl xctest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XctestAction {
    /// Parse `.xctestrun` plist into a structured target/filter plan.
    Parse { xctestrun: PathBuf, json: bool },
    /// Compute shards across devices/pool and inspect fleet lease allocation.
    Shard {
        devices_csv: String,
        xctestrun: PathBuf,
        shards: usize,
        suite_granularity: bool,
        json: bool,
    },
    /// Convert/summarize `.profdata` or merge `.profraw` files via `llvm-profdata`/`llvm-cov`.
    Coverage {
        profdata: Option<PathBuf>,
        profraws: Vec<PathBuf>,
        binaries: Vec<PathBuf>,
        lcov_out: Option<PathBuf>,
        min_line_pct: Option<u32>,
        json: bool,
    },
    /// Merge multiple LCOV `.info` files purely in Rust without external tools.
    MergeLcov {
        inputs: Vec<PathBuf>,
        output: PathBuf,
        min_line_pct: Option<u32>,
        json: bool,
    },
    /// Convert `XCTest`/Swift Testing output or JSON events to `.xcresult` and `JUnit` XML.
    Report {
        input: PathBuf,
        xcresult_dir: Option<PathBuf>,
        junit_xml: Option<PathBuf>,
        lcov_path: Option<PathBuf>,
        json: bool,
    },
    /// Execute or dry-run an `.xctestrun` plan against one or more simulator devices.
    Run {
        device_or_pool: String,
        xctestrun: PathBuf,
        result_bundle: Option<PathBuf>,
        junit_xml: Option<PathBuf>,
        lcov_out: Option<PathBuf>,
        only_testing: Vec<String>,
        skip_testing: Vec<String>,
        shards: usize,
        coverage: bool,
        dry_run: bool,
        xsim_bin: Option<PathBuf>,
        json: bool,
    },
}

/// Test execution framework flavor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TestFramework {
    Xctest,
    Xcuitest,
    SwiftTesting,
}

/// Status of an individual test case execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TestStatus {
    Passed,
    Failed,
    Skipped,
}

/// One target entry parsed from an Apple `.xctestrun` property list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XctestTargetPlan {
    pub target_name: String,
    pub framework: TestFramework,
    pub test_host_path: PathBuf,
    pub test_host_bundle_id: Option<String>,
    pub test_bundle_path: PathBuf,
    pub ui_target_app_path: Option<PathBuf>,
    pub command_line_args: Vec<String>,
    pub env_vars: BTreeMap<String, String>,
    pub only_identifiers: Vec<String>,
    pub skip_identifiers: Vec<String>,
    pub parallelization_enabled: bool,
}

/// Full parsed `.xctestrun` plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XctestRunPlan {
    pub format_version: u32,
    pub test_root: PathBuf,
    pub targets: Vec<XctestTargetPlan>,
}

/// Individual test identifier scheduled into a shard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCaseSpec {
    pub identifier: String,
    pub target: String,
    pub suite: String,
    pub name: String,
    pub framework: TestFramework,
    pub estimated_duration_ms: u64,
}

/// Recorded execution outcome of a single test case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCaseOutcome {
    pub identifier: String,
    pub target: String,
    pub suite: String,
    pub name: String,
    pub framework: TestFramework,
    pub status: TestStatus,
    pub duration_ms: u64,
    pub failure_message: Option<String>,
    pub failure_file: Option<String>,
    pub failure_line: Option<u32>,
    pub device_udid: String,
    pub shard_index: usize,
}

/// Coverage metrics for one source file in LCOV format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCoverage {
    pub source_file: String,
    pub line_hits: BTreeMap<u32, u64>,
    pub function_hits: BTreeMap<String, u64>,
    pub function_lines: BTreeMap<String, u32>,
}

/// Aggregated code coverage summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoverageSummary {
    pub files_count: usize,
    pub lines_found: u64,
    pub lines_hit: u64,
    pub line_coverage_pct: f64,
    pub functions_found: u64,
    pub functions_hit: u64,
    pub function_coverage_pct: f64,
}

/// Aggregated summary persisted into `.xcresult/summary.json` and `JUnit` XML.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestRunSummary {
    pub schema: String,
    pub run_id: String,
    pub started_at_epoch_ms: u64,
    pub finished_at_epoch_ms: u64,
    pub total_count: usize,
    pub passed_count: usize,
    pub failed_count: usize,
    pub skipped_count: usize,
    pub duration_ms: u64,
    pub cases: Vec<TestCaseOutcome>,
    pub coverage: Option<CoverageSummary>,
}

/// Balanced shard assignment produced by [`build_test_shards`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestShardPlan {
    pub shard_index: usize,
    pub device_udid: String,
    pub cases: Vec<TestCaseSpec>,
    pub estimated_duration_ms: u64,
}

/// Stage G-compatible device lease stored at `XSIM_STATE_DIR/fleet/leases/<udid>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetDeviceLease {
    pub version: u32,
    pub lease_id: String,
    pub udid: String,
    pub holder_id: String,
    pub holder_pid: u32,
    pub holder_start_ticks: u64,
    pub owner_kind: String,
    pub reset_policy: String,
    pub acquired_unix_ms: u64,
    pub expires_unix_ms: u64,
    pub pool_slot: Option<String>,
    pub cgroup_slice: Option<String>,
    pub vulkan_device_uuid: Option<String>,
}

/// Standby pool slot metadata matching Stage G `pool/<pool_key>/<slot_id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StandbyPoolSlot {
    pub slot_id: String,
    pub udid: String,
    pub state: String,
}

/// Guard representing an acquired Stage G shard lease.
#[derive(Debug)]
pub struct ShardLeaseHandle {
    pub lease: FleetDeviceLease,
    pub json_path: PathBuf,
    pub lock_path: PathBuf,
    lock_file: File,
}

/// Parse `simctl xctest ...` arguments.
///
/// # Errors
/// Returns [`SimctlParseError`] on missing subcommand, missing values, or unknown flags.
pub(crate) fn parse_xctest(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some(sub) = args.first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "<parse|shard|coverage|merge-lcov|report|run>",
        });
    };
    let rest = args.get(1..).unwrap_or_default();
    let action = match sub.as_str() {
        "parse" => parse_xctest_parse(rest)?,
        "shard" => parse_xctest_shard(rest)?,
        "coverage" => parse_xctest_coverage(rest)?,
        "merge-lcov" => parse_xctest_merge_lcov(rest)?,
        "report" => parse_xctest_report(rest)?,
        "run" => parse_xctest_run(rest)?,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "xctest",
                flag: sub.clone(),
            });
        }
    };
    Ok(SimctlCommand::XcTest { action })
}

fn parse_xctest_parse(args: &[String]) -> Result<XctestAction, SimctlParseError> {
    let mut path: Option<PathBuf> = None;
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "-j" | "--json" => json = true,
            _ if arg.starts_with('-') => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "xctest",
                    flag: arg.clone(),
                });
            }
            _ if path.is_none() => path = Some(PathBuf::from(arg)),
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "xctest",
                    flag: arg.clone(),
                });
            }
        }
    }
    let Some(xctestrun) = path else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "<xctestrun>",
        });
    };
    Ok(XctestAction::Parse { xctestrun, json })
}

fn parse_xctest_shard(args: &[String]) -> Result<XctestAction, SimctlParseError> {
    let mut devices_csv: Option<String> = None;
    let mut xctestrun: Option<PathBuf> = None;
    let mut shards = 2usize;
    let mut suite_granularity = true;
    let mut json = false;
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "-j" | "--json" => json = true,
            "--xctestrun" => {
                xctestrun = Some(PathBuf::from(next_val(args, idx, "<xctestrun>")?));
                idx += 1;
            }
            "--shards" => {
                let raw = next_val(args, idx, "<shards>")?;
                shards = raw
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| SimctlParseError::UnknownFlag {
                        subcommand: "xctest",
                        flag: format!("--shards {raw}"),
                    })?;
                idx += 1;
            }
            "--granularity" => {
                let g = next_val(args, idx, "<suite|case>")?;
                suite_granularity = match g {
                    "suite" => true,
                    "case" => false,
                    _ => {
                        return Err(SimctlParseError::UnknownFlag {
                            subcommand: "xctest",
                            flag: format!("--granularity {g}"),
                        });
                    }
                };
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "xctest",
                    flag: arg.clone(),
                });
            }
            _ if devices_csv.is_none() => devices_csv = Some(arg.clone()),
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "xctest",
                    flag: arg.clone(),
                });
            }
        }
        idx += 1;
    }
    Ok(XctestAction::Shard {
        devices_csv: devices_csv.ok_or(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "<devices_or_pool>",
        })?,
        xctestrun: xctestrun.ok_or(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "--xctestrun <path>",
        })?,
        shards,
        suite_granularity,
        json,
    })
}

fn parse_xctest_coverage(args: &[String]) -> Result<XctestAction, SimctlParseError> {
    let mut profdata = None;
    let mut profraws = Vec::new();
    let mut binaries = Vec::new();
    let mut lcov_out = None;
    let mut min_line_pct = None;
    let mut json = false;
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "-j" | "--json" => json = true,
            "--profdata" => {
                profdata = Some(PathBuf::from(next_val(args, idx, "<profdata>")?));
                idx += 1;
            }
            "--profraw" => {
                profraws.push(PathBuf::from(next_val(args, idx, "<profraw>")?));
                idx += 1;
            }
            "--binary" => {
                binaries.push(PathBuf::from(next_val(args, idx, "<binary>")?));
                idx += 1;
            }
            "--lcov" => {
                lcov_out = Some(PathBuf::from(next_val(args, idx, "<lcov>")?));
                idx += 1;
            }
            "--min-pct" => {
                let raw = next_val(args, idx, "<pct>")?;
                let pct = raw
                    .parse::<u32>()
                    .map_err(|_| SimctlParseError::UnknownFlag {
                        subcommand: "xctest",
                        flag: raw.to_owned(),
                    })?;
                min_line_pct = Some(pct);
                idx += 1;
            }
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "xctest",
                    flag: arg.clone(),
                });
            }
        }
        idx += 1;
    }
    if profdata.is_none() && profraws.is_empty() {
        return Err(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "--profdata or --profraw",
        });
    }
    Ok(XctestAction::Coverage {
        profdata,
        profraws,
        binaries,
        lcov_out,
        min_line_pct,
        json,
    })
}

fn parse_xctest_merge_lcov(args: &[String]) -> Result<XctestAction, SimctlParseError> {
    let mut inputs = Vec::new();
    let mut output = None;
    let mut min_line_pct = None;
    let mut json = false;
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "-j" | "--json" => json = true,
            "-o" | "--output" => {
                output = Some(PathBuf::from(next_val(args, idx, "<output>")?));
                idx += 1;
            }
            "--min-pct" => {
                let raw = next_val(args, idx, "<pct>")?;
                let pct = raw
                    .parse::<u32>()
                    .map_err(|_| SimctlParseError::UnknownFlag {
                        subcommand: "xctest",
                        flag: raw.to_owned(),
                    })?;
                min_line_pct = Some(pct);
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "xctest",
                    flag: arg.clone(),
                });
            }
            _ => inputs.push(PathBuf::from(arg)),
        }
        idx += 1;
    }
    if inputs.is_empty() {
        return Err(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "<lcov-inputs...>",
        });
    }
    Ok(XctestAction::MergeLcov {
        inputs,
        output: output.ok_or(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "-o <output>",
        })?,
        min_line_pct,
        json,
    })
}

fn parse_xctest_report(args: &[String]) -> Result<XctestAction, SimctlParseError> {
    let mut input = None;
    let mut xcresult_dir = None;
    let mut junit_xml = None;
    let mut lcov_path = None;
    let mut json = false;
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "-j" | "--json" => json = true,
            "--events" => {
                input = Some(PathBuf::from(next_val(args, idx, "<events>")?));
                idx += 1;
            }
            "--xcresult" => {
                xcresult_dir = Some(PathBuf::from(next_val(args, idx, "<xcresult>")?));
                idx += 1;
            }
            "--junit" => {
                junit_xml = Some(PathBuf::from(next_val(args, idx, "<junit>")?));
                idx += 1;
            }
            "--lcov" => {
                lcov_path = Some(PathBuf::from(next_val(args, idx, "<lcov>")?));
                idx += 1;
            }
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "xctest",
                    flag: arg.clone(),
                });
            }
        }
        idx += 1;
    }
    Ok(XctestAction::Report {
        input: input.ok_or(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "--events <path>",
        })?,
        xcresult_dir,
        junit_xml,
        lcov_path,
        json,
    })
}

#[derive(Default)]
struct RunCliBuilder {
    dev: Option<String>,
    xctestrun: Option<PathBuf>,
    result_bundle: Option<PathBuf>,
    junit_xml: Option<PathBuf>,
    lcov_out: Option<PathBuf>,
    only_testing: Vec<String>,
    skip_testing: Vec<String>,
    shards: usize,
    coverage: bool,
    dry_run: bool,
    xsim_bin: Option<PathBuf>,
    json: bool,
}

fn parse_xctest_run(args: &[String]) -> Result<XctestAction, SimctlParseError> {
    let mut b = RunCliBuilder {
        shards: 1,
        ..RunCliBuilder::default()
    };
    let mut idx = 0usize;
    while let Some(arg) = args.get(idx) {
        idx += step_run_flag(args, idx, arg, &mut b)?;
    }
    Ok(XctestAction::Run {
        device_or_pool: b.dev.ok_or(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "<device_or_pool>",
        })?,
        xctestrun: b.xctestrun.ok_or(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: "--xctestrun <path>",
        })?,
        result_bundle: b.result_bundle,
        junit_xml: b.junit_xml,
        lcov_out: b.lcov_out,
        only_testing: b.only_testing,
        skip_testing: b.skip_testing,
        shards: b.shards,
        coverage: b.coverage,
        dry_run: b.dry_run,
        xsim_bin: b.xsim_bin,
        json: b.json,
    })
}

fn step_run_flag(
    args: &[String],
    idx: usize,
    arg: &str,
    b: &mut RunCliBuilder,
) -> Result<usize, SimctlParseError> {
    match arg {
        "-j" | "--json" => {
            b.json = true;
            Ok(1)
        }
        "--coverage" => {
            b.coverage = true;
            Ok(1)
        }
        "--dry-run" => {
            b.dry_run = true;
            Ok(1)
        }
        "--xctestrun" => {
            b.xctestrun = Some(PathBuf::from(next_val(args, idx, "<xctestrun>")?));
            Ok(2)
        }
        "--result-bundle" => {
            b.result_bundle = Some(PathBuf::from(next_val(args, idx, "<dir>")?));
            Ok(2)
        }
        "--junit" => {
            b.junit_xml = Some(PathBuf::from(next_val(args, idx, "<xml>")?));
            Ok(2)
        }
        "--lcov" => {
            b.lcov_out = Some(PathBuf::from(next_val(args, idx, "<lcov>")?));
            Ok(2)
        }
        "--xsim-bin" => {
            b.xsim_bin = Some(PathBuf::from(next_val(args, idx, "<xsim_bin>")?));
            Ok(2)
        }
        "--only-testing" => {
            b.only_testing.push(next_val(args, idx, "<id>")?.to_owned());
            Ok(2)
        }
        "--skip-testing" => {
            b.skip_testing.push(next_val(args, idx, "<id>")?.to_owned());
            Ok(2)
        }
        "--shards" => {
            let raw = next_val(args, idx, "<shards>")?;
            b.shards = raw
                .parse::<usize>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| SimctlParseError::UnknownFlag {
                    subcommand: "xctest",
                    flag: format!("--shards {raw}"),
                })?;
            Ok(2)
        }
        _ if !arg.starts_with('-') && b.dev.is_none() => {
            b.dev = Some(arg.to_owned());
            Ok(1)
        }
        _ => Err(SimctlParseError::UnknownFlag {
            subcommand: "xctest",
            flag: arg.to_owned(),
        }),
    }
}

fn next_val<'a>(
    args: &'a [String],
    idx: usize,
    arg_name: &'static str,
) -> Result<&'a str, SimctlParseError> {
    args.get(idx + 1)
        .map(String::as_str)
        .ok_or(SimctlParseError::MissingArg {
            subcommand: "xctest",
            arg: arg_name,
        })
}

/// Execute `simctl xctest <subcommand>`.
pub(crate) fn exec_xctest(ctx: &SimctlContext, action: &XctestAction) -> SimctlOutcome {
    match action {
        XctestAction::Parse { xctestrun, json } => exec_parse(xctestrun, *json),
        XctestAction::Shard {
            devices_csv,
            xctestrun,
            shards,
            suite_granularity,
            json,
        } => exec_shard(
            ctx,
            devices_csv,
            xctestrun,
            *shards,
            *suite_granularity,
            *json,
        ),
        XctestAction::Coverage {
            profdata,
            profraws,
            binaries,
            lcov_out,
            min_line_pct,
            json,
        } => exec_coverage(
            profdata.as_deref(),
            profraws,
            binaries,
            lcov_out.as_deref(),
            *min_line_pct,
            *json,
        ),
        XctestAction::MergeLcov {
            inputs,
            output,
            min_line_pct,
            json,
        } => exec_merge_lcov(inputs, output, *min_line_pct, *json),
        XctestAction::Report { .. } | XctestAction::Run { .. } => {
            exec_xctest_run_or_report(ctx, action)
        }
    }
}

fn exec_xctest_run_or_report(ctx: &SimctlContext, action: &XctestAction) -> SimctlOutcome {
    match action {
        XctestAction::Report {
            input,
            xcresult_dir,
            junit_xml,
            lcov_path,
            json,
        } => exec_report(
            input,
            xcresult_dir.as_deref(),
            junit_xml.as_deref(),
            lcov_path.as_deref(),
            *json,
        ),
        XctestAction::Run {
            device_or_pool,
            xctestrun,
            result_bundle,
            junit_xml,
            lcov_out,
            only_testing,
            skip_testing,
            shards,
            coverage,
            dry_run,
            xsim_bin,
            json,
        } => exec_run(
            ctx,
            device_or_pool,
            xctestrun,
            result_bundle.as_deref(),
            junit_xml.as_deref(),
            lcov_out.as_deref(),
            only_testing,
            skip_testing,
            *shards,
            *coverage,
            *dry_run,
            xsim_bin.as_deref(),
            *json,
        ),
        _ => SimctlOutcome::err(1, "unreachable xctest action"),
    }
}

fn exec_parse(xctestrun: &Path, json: bool) -> SimctlOutcome {
    let plan = match parse_xctestrun_plist(xctestrun) {
        Ok(p) => p,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if json {
        return json_outcome(&plan);
    }
    let mut lines = vec![
        format!("FormatVersion: {}", plan.format_version),
        "Targets:".to_owned(),
    ];
    for t in &plan.targets {
        lines.push(format!(
            "  - {} ({:?}) -> {}",
            t.target_name,
            t.framework,
            t.test_bundle_path.display()
        ));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    SimctlOutcome::ok_text(out)
}

fn exec_shard(
    ctx: &SimctlContext,
    devices_csv: &str,
    xctestrun: &Path,
    shards: usize,
    suite_granularity: bool,
    json: bool,
) -> SimctlOutcome {
    let plan = match parse_xctestrun_plist(xctestrun) {
        Ok(p) => p,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let udids = match resolve_shard_devices(ctx, devices_csv, shards) {
        Ok(u) => u,
        Err(outcome) => return outcome,
    };
    let cases = expand_plan_cases(&plan, &[], &[]);
    let shard_plans = build_test_shards(&cases, &udids, suite_granularity);
    if json {
        return json_outcome(&shard_plans);
    }
    let mut lines = Vec::with_capacity(shard_plans.len());
    for s in &shard_plans {
        lines.push(format!(
            "shard={} device={} cases={}",
            s.shard_index,
            s.device_udid,
            s.cases.len()
        ));
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    SimctlOutcome::ok_text(out)
}

fn exec_coverage(
    profdata: Option<&Path>,
    profraws: &[PathBuf],
    binaries: &[PathBuf],
    lcov_out: Option<&Path>,
    min_line_pct: Option<u32>,
    json: bool,
) -> SimctlOutcome {
    let resolved_profdata = if let Some(pd) = profdata {
        pd.to_path_buf()
    } else {
        let out_pd = profraws
            .first()
            .and_then(|p| p.parent())
            .unwrap_or_else(|| Path::new("."))
            .join("merged.profdata");
        if let Err(err) = merge_profraw_to_profdata(profraws, &out_pd) {
            return SimctlOutcome::err(1, err);
        }
        out_pd
    };
    let summary = match export_profdata_to_lcov(&resolved_profdata, binaries, lcov_out) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if let Some(min) = min_line_pct
        && summary.line_coverage_pct < f64::from(min)
    {
        return SimctlOutcome::err(
            1,
            format!(
                "line coverage {:.2}% below threshold {min}%",
                summary.line_coverage_pct
            ),
        );
    }
    if json {
        return json_outcome(&summary);
    }
    SimctlOutcome::ok_text(format!(
        "files={} lines={}/{} ({:.2}%)\n",
        summary.files_count, summary.lines_hit, summary.lines_found, summary.line_coverage_pct
    ))
}

fn exec_merge_lcov(
    inputs: &[PathBuf],
    output: &Path,
    min_line_pct: Option<u32>,
    json: bool,
) -> SimctlOutcome {
    let mut parsed = Vec::with_capacity(inputs.len());
    for path in inputs {
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(err) => return SimctlOutcome::err(1, format!("read {}: {err}", path.display())),
        };
        match parse_lcov(&raw) {
            Ok(cov) => parsed.push(cov),
            Err(err) => return SimctlOutcome::err(1, format!("parse {}: {err}", path.display())),
        }
    }
    let merged = merge_lcov_reports(&parsed);
    let rendered = render_lcov(&merged);
    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
        && let Err(err) = fs::create_dir_all(parent)
    {
        return SimctlOutcome::err(1, format!("create lcov parent dir: {err}"));
    }
    if let Err(err) = fs::write(output, rendered) {
        return SimctlOutcome::err(1, format!("write {}: {err}", output.display()));
    }
    let summary = summarize_coverage(&merged);
    if let Some(min) = min_line_pct
        && summary.line_coverage_pct < f64::from(min)
    {
        return SimctlOutcome::err(
            1,
            format!(
                "merged line coverage {:.2}% below threshold {min}%",
                summary.line_coverage_pct
            ),
        );
    }
    if json {
        return json_outcome(&summary);
    }
    SimctlOutcome::ok_text(format!(
        "merged={} files={} lines={}/{} ({:.2}%)\n",
        output.display(),
        summary.files_count,
        summary.lines_hit,
        summary.lines_found,
        summary.line_coverage_pct
    ))
}

fn exec_report(
    input: &Path,
    xcresult_dir: Option<&Path>,
    junit_xml: Option<&Path>,
    lcov_path: Option<&Path>,
    json: bool,
) -> SimctlOutcome {
    let raw = match fs::read_to_string(input) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, format!("read {}: {err}", input.display())),
    };
    let coverage = match lcov_path {
        Some(lp) => match fs::read_to_string(lp)
            .and_then(|s| parse_lcov(&s).map_err(std::io::Error::other))
        {
            Ok(cov) => Some(summarize_coverage(&cov)),
            Err(err) => return SimctlOutcome::err(1, format!("read lcov {}: {err}", lp.display())),
        },
        None => None,
    };
    let cases = parse_mixed_test_events(&raw, "local", 0);
    let summary = build_run_summary("report", 0, now_unix_ms(), cases, coverage);
    if let Some(dir) = xcresult_dir
        && let Err(err) = write_xcresult_bundle(dir, &summary)
    {
        return SimctlOutcome::err(1, err);
    }
    if let Some(xml) = junit_xml
        && let Err(err) = write_junit_xml(xml, &summary)
    {
        return SimctlOutcome::err(1, err);
    }
    if json {
        return json_outcome(&summary);
    }
    SimctlOutcome::ok_text(format!(
        "total={} passed={} failed={} skipped={}\n",
        summary.total_count, summary.passed_count, summary.failed_count, summary.skipped_count
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI dispatch unpacks validated Run flags directly"
)]
fn exec_run(
    ctx: &SimctlContext,
    device_or_pool: &str,
    xctestrun: &Path,
    result_bundle: Option<&Path>,
    junit_xml: Option<&Path>,
    lcov_out: Option<&Path>,
    only_testing: &[String],
    skip_testing: &[String],
    shards: usize,
    coverage: bool,
    dry_run: bool,
    xsim_bin: Option<&Path>,
    json: bool,
) -> SimctlOutcome {
    let plan = match parse_xctestrun_plist(xctestrun) {
        Ok(p) => p,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let mut udids = match resolve_shard_devices(ctx, device_or_pool, shards) {
        Ok(u) => u,
        Err(outcome) => return outcome,
    };
    udids.truncate(shards.max(1));
    let cases = expand_plan_cases(&plan, only_testing, skip_testing);
    let shard_plans = build_test_shards(&cases, &udids, true);
    let run_id = format!("run-{}", now_unix_ms());
    let leases = match acquire_xctest_shard_leases(&ctx.paths, &run_id, &udids, 60_000, "warm") {
        Ok(l) => l,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if !dry_run {
        let res = invoke_xctest_runner_py(
            ctx,
            xctestrun,
            &run_id,
            &udids,
            result_bundle,
            junit_xml,
            lcov_out,
            only_testing,
            skip_testing,
            coverage,
            xsim_bin,
        );
        release_all_leases(&ctx.paths, &leases);
        return res;
    }
    let outcome = emit_dry_run_plan(&shard_plans, &leases, result_bundle, junit_xml, json);
    release_all_leases(&ctx.paths, &leases);
    outcome
}

fn emit_dry_run_plan(
    shard_plans: &[TestShardPlan],
    leases: &[ShardLeaseHandle],
    result_bundle: Option<&Path>,
    junit_xml: Option<&Path>,
    json: bool,
) -> SimctlOutcome {
    let now = now_unix_ms();
    let cases: Vec<TestCaseOutcome> = shard_plans
        .iter()
        .flat_map(|sp| {
            sp.cases.iter().map(|c| TestCaseOutcome {
                identifier: c.identifier.clone(),
                target: c.target.clone(),
                suite: c.suite.clone(),
                name: c.name.clone(),
                framework: c.framework,
                status: TestStatus::Skipped,
                duration_ms: 0,
                failure_message: None,
                failure_file: None,
                failure_line: None,
                device_udid: sp.device_udid.clone(),
                shard_index: sp.shard_index,
            })
        })
        .collect();
    let summary = build_run_summary("dry-run", now, now, cases, None);
    if let Some(dir) = result_bundle
        && let Err(err) = write_xcresult_bundle(dir, &summary)
    {
        return SimctlOutcome::err(1, err);
    }
    if let Some(xml) = junit_xml
        && let Err(err) = write_junit_xml(xml, &summary)
    {
        return SimctlOutcome::err(1, err);
    }
    let payload = serde_json::json!({
        "dry_run": true,
        "shards": shard_plans,
        "leases": leases.iter().map(|l| &l.lease).collect::<Vec<_>>(),
        "summary": summary,
    });
    if json {
        return json_outcome(&payload);
    }
    SimctlOutcome::ok_text(format!(
        "dry-run shards={} scheduled_cases={}\n",
        shard_plans.len(),
        summary.total_count
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "forwards CLI runner arguments to runtime/xctest_runner.py"
)]
fn invoke_xctest_runner_py(
    ctx: &SimctlContext,
    xctestrun: &Path,
    run_id: &str,
    udids: &[String],
    result_bundle: Option<&Path>,
    junit_xml: Option<&Path>,
    lcov_out: Option<&Path>,
    only_testing: &[String],
    skip_testing: &[String],
    coverage: bool,
    xsim_bin: Option<&Path>,
) -> SimctlOutcome {
    let runner_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime/xctest_runner.py");
    if !runner_path.is_file() {
        return SimctlOutcome::err(
            EXIT_USAGE,
            format!(
                "missing runtime/xctest_runner.py at {}",
                runner_path.display()
            ),
        );
    }
    let resolved_bin = xsim_bin
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("xsim"));
    let mut cmd = Command::new("python3");
    cmd.arg(runner_path)
        .arg("--xctestrun")
        .arg(xctestrun)
        .arg("--devices")
        .arg(udids.join(","))
        .arg("--shards")
        .arg(udids.len().max(1).to_string())
        .arg("--state-dir")
        .arg(&ctx.paths.state_dir)
        .arg("--runtimes-dir")
        .arg(&ctx.paths.runtimes_dir)
        .arg("--xsim-bin")
        .arg(resolved_bin)
        .arg("--run-id")
        .arg(run_id)
        .arg("--leases-held");
    append_runner_opt_args(
        &mut cmd,
        result_bundle,
        junit_xml,
        lcov_out,
        only_testing,
        skip_testing,
        coverage,
    );
    match cmd.output() {
        Ok(out) => SimctlOutcome {
            exit_code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            raw_stdout: None,
        },
        Err(err) => SimctlOutcome::err(1, format!("spawn xctest_runner.py: {err}")),
    }
}

fn append_runner_opt_args(
    cmd: &mut Command,
    result_bundle: Option<&Path>,
    junit_xml: Option<&Path>,
    lcov_out: Option<&Path>,
    only_testing: &[String],
    skip_testing: &[String],
    coverage: bool,
) {
    if let Some(rb) = result_bundle {
        cmd.arg("--result-bundle").arg(rb);
    }
    if let Some(xml) = junit_xml {
        cmd.arg("--junit").arg(xml);
    }
    if let Some(lc) = lcov_out {
        cmd.arg("--lcov").arg(lc);
    }
    if coverage {
        cmd.arg("--coverage");
    }
    for o in only_testing {
        cmd.arg("--only-testing").arg(o);
    }
    for s in skip_testing {
        cmd.arg("--skip-testing").arg(s);
    }
}

/// Parse an Apple `.xctestrun` XML or binary plist into [`XctestRunPlan`].
///
/// # Errors
/// Returns an error string when the file is unreadable, not a valid plist dictionary,
/// or defines zero test targets.
pub fn parse_xctestrun_plist(path: &Path) -> Result<XctestRunPlan, String> {
    let val = plist::Value::from_file(path)
        .map_err(|e| format!("read xctestrun {}: {e}", path.display()))?;
    let dict = val
        .as_dictionary()
        .ok_or_else(|| "xctestrun root must be a plist dictionary".to_owned())?;
    let test_root = path
        .parent()
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let format_version = dict
        .get("__xctestrun_metadata__")
        .and_then(plist::Value::as_dictionary)
        .and_then(|m| m.get("FormatVersion"))
        .and_then(plist::Value::as_unsigned_integer)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(1);

    let mut targets = Vec::new();
    if let Some(configs) = dict
        .get("TestConfigurations")
        .and_then(plist::Value::as_array)
    {
        collect_v2_targets(configs, &test_root, &mut targets);
    } else {
        for (key, item) in dict {
            if key == "__xctestrun_metadata__" {
                continue;
            }
            if let Some(td) = item.as_dictionary()
                && (td.contains_key("TestBundlePath") || td.contains_key("TestHostPath"))
            {
                targets.push(parse_target_dict(key, td, &test_root));
            }
        }
    }
    if targets.is_empty() {
        return Err("xctestrun defines zero test targets".to_owned());
    }
    Ok(XctestRunPlan {
        format_version,
        test_root,
        targets,
    })
}

fn collect_v2_targets(configs: &[plist::Value], test_root: &Path, out: &mut Vec<XctestTargetPlan>) {
    for cfg in configs {
        let Some(arr) = cfg
            .as_dictionary()
            .and_then(|d| d.get("TestTargets"))
            .and_then(plist::Value::as_array)
        else {
            continue;
        };
        for item in arr {
            if let Some(td) = item.as_dictionary() {
                let name = dict_str(td, "BlueprintName")
                    .or_else(|| dict_str(td, "TargetName"))
                    .unwrap_or_else(|| format!("Target{}", out.len() + 1));
                out.push(parse_target_dict(&name, td, test_root));
            }
        }
    }
}

fn parse_target_dict(name: &str, td: &plist::Dictionary, test_root: &Path) -> XctestTargetPlan {
    let raw_host = dict_str(td, "TestHostPath").unwrap_or_default();
    let test_host_path = expand_macro_path(&raw_host, test_root, None);
    let raw_bundle = dict_str(td, "TestBundlePath").unwrap_or_default();
    let test_bundle_path = expand_macro_path(&raw_bundle, test_root, Some(&test_host_path));
    let ui_target_app_path = dict_str(td, "UITargetAppPath")
        .map(|p| expand_macro_path(&p, test_root, Some(&test_host_path)));

    let is_ui = td
        .get("IsUITestBundle")
        .and_then(plist::Value::as_boolean)
        .unwrap_or(false)
        || ui_target_app_path.is_some();
    let is_swift_testing = td
        .get("IsSwiftTesting")
        .and_then(plist::Value::as_boolean)
        .unwrap_or(false)
        || dict_str(td, "TestingLibrary").as_deref() == Some("swift-testing");
    let framework = if is_swift_testing {
        TestFramework::SwiftTesting
    } else if is_ui {
        TestFramework::Xcuitest
    } else {
        TestFramework::Xctest
    };

    let mut env_vars = BTreeMap::new();
    collect_env_dict(
        td.get("EnvironmentVariables"),
        test_root,
        &test_host_path,
        &mut env_vars,
    );
    collect_env_dict(
        td.get("TestingEnvironmentVariables"),
        test_root,
        &test_host_path,
        &mut env_vars,
    );

    XctestTargetPlan {
        target_name: dict_str(td, "BlueprintName").unwrap_or_else(|| name.to_owned()),
        framework,
        test_host_path,
        test_host_bundle_id: dict_str(td, "TestHostBundleIdentifier"),
        test_bundle_path,
        ui_target_app_path,
        command_line_args: collect_string_array(td.get("CommandLineArguments")),
        env_vars,
        only_identifiers: collect_string_array(td.get("OnlyTestIdentifiers")),
        skip_identifiers: collect_string_array(td.get("SkipTestIdentifiers")),
        parallelization_enabled: td
            .get("ParallelizationEnabled")
            .and_then(plist::Value::as_boolean)
            .unwrap_or(true),
    }
}

fn expand_macro_path(raw: &str, test_root: &Path, test_host: Option<&Path>) -> PathBuf {
    let mut s = raw.replace("__TESTROOT__", &test_root.display().to_string());
    if let Some(host) = test_host {
        s = s.replace("__TESTHOST__", &host.display().to_string());
    }
    let candidate = PathBuf::from(&s);
    if candidate.is_relative() && !s.is_empty() {
        test_root.join(candidate)
    } else {
        candidate
    }
}

fn collect_env_dict(
    maybe_val: Option<&plist::Value>,
    test_root: &Path,
    test_host: &Path,
    out: &mut BTreeMap<String, String>,
) {
    let Some(dict) = maybe_val.and_then(plist::Value::as_dictionary) else {
        return;
    };
    for (k, v) in dict {
        if let Some(raw) = v.as_string() {
            let expanded = raw
                .replace("__TESTROOT__", &test_root.display().to_string())
                .replace("__TESTHOST__", &test_host.display().to_string());
            out.insert(k.clone(), expanded);
        }
    }
}

fn collect_string_array(maybe_val: Option<&plist::Value>) -> Vec<String> {
    maybe_val
        .and_then(plist::Value::as_array)
        .map_or_default(|arr| {
            arr.iter()
                .filter_map(plist::Value::as_string)
                .map(str::to_owned)
                .collect()
        })
}

fn dict_str(dict: &plist::Dictionary, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(plist::Value::as_string)
        .map(str::to_owned)
}

/// Filter whether a hierarchical test identifier passes `--only-testing` / `--skip-testing`.
#[must_use]
pub fn should_run_identifier(id: &str, only: &[String], skip: &[String]) -> bool {
    let matches_only = only.is_empty() || only.iter().any(|rule| id_matches_rule(id, rule));
    if !matches_only {
        return false;
    }
    !skip.iter().any(|rule| id_matches_rule(id, rule))
}

fn id_matches_rule(id: &str, rule: &str) -> bool {
    let norm_id = id.trim_matches('/');
    let norm_rule = rule.trim_matches('/');
    if norm_id == norm_rule {
        return true;
    }
    norm_id
        .strip_prefix(norm_rule)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Expand parsed `.xctestrun` targets into concrete filtered [`TestCaseSpec`] items.
#[must_use]
pub fn expand_plan_cases(
    plan: &XctestRunPlan,
    cli_only: &[String],
    cli_skip: &[String],
) -> Vec<TestCaseSpec> {
    let mut out = Vec::new();
    for target in &plan.targets {
        let combined_only: Vec<String> = if cli_only.is_empty() {
            target.only_identifiers.clone()
        } else {
            cli_only.to_vec()
        };
        let mut combined_skip = target.skip_identifiers.clone();
        combined_skip.extend(cli_skip.iter().cloned());

        let candidates: Vec<String> = if combined_only.is_empty() {
            vec![format!("{}/AllTests/run", target.target_name)]
        } else {
            combined_only
                .iter()
                .map(|id| {
                    if id.contains('/') {
                        id.clone()
                    } else {
                        format!("{}/{id}", target.target_name)
                    }
                })
                .collect()
        };
        for id in candidates {
            if should_run_identifier(&id, &combined_only, &combined_skip) {
                let (suite, name) = split_suite_and_name(&id);
                out.push(TestCaseSpec {
                    identifier: id,
                    target: target.target_name.clone(),
                    suite,
                    name,
                    framework: target.framework,
                    estimated_duration_ms: 100,
                });
            }
        }
    }
    out
}

fn split_suite_and_name(id: &str) -> (String, String) {
    let parts: Vec<&str> = id.split('/').filter(|s| !s.is_empty()).collect();
    match parts.as_slice() {
        [suite] => ((*suite).to_owned(), "all".to_owned()),
        [_target, suite] => ((*suite).to_owned(), "all".to_owned()),
        [.., suite, name] => ((*suite).to_owned(), (*name).to_owned()),
        [] => ("DefaultSuite".to_owned(), "run".to_owned()),
    }
}

/// Partition test cases across `device_udids` using longest-processing-time balancing.
#[must_use]
pub fn build_test_shards(
    cases: &[TestCaseSpec],
    device_udids: &[String],
    suite_granularity: bool,
) -> Vec<TestShardPlan> {
    if device_udids.is_empty() {
        return Vec::new();
    }
    let mut shards: Vec<TestShardPlan> = device_udids
        .iter()
        .enumerate()
        .map(|(idx, udid)| TestShardPlan {
            shard_index: idx,
            device_udid: udid.clone(),
            cases: Vec::new(),
            estimated_duration_ms: 0,
        })
        .collect();

    if suite_granularity {
        let mut groups: BTreeMap<String, Vec<TestCaseSpec>> = BTreeMap::new();
        for c in cases {
            groups.entry(c.suite.clone()).or_default().push(c.clone());
        }
        let mut sorted_groups: Vec<Vec<TestCaseSpec>> = groups.into_values().collect();
        sorted_groups.sort_by_key(|g| {
            std::cmp::Reverse(g.iter().map(|c| c.estimated_duration_ms).sum::<u64>())
        });
        for group in sorted_groups {
            if let Some(lightest) = shards
                .iter_mut()
                .min_by_key(|s| (s.estimated_duration_ms, s.cases.len()))
            {
                let dur: u64 = group.iter().map(|c| c.estimated_duration_ms).sum();
                lightest.estimated_duration_ms = lightest.estimated_duration_ms.saturating_add(dur);
                lightest.cases.extend(group);
            }
        }
    } else {
        let mut sorted_cases = cases.to_vec();
        sorted_cases.sort_by_key(|c| std::cmp::Reverse(c.estimated_duration_ms));
        for c in sorted_cases {
            if let Some(lightest) = shards
                .iter_mut()
                .min_by_key(|s| (s.estimated_duration_ms, s.cases.len()))
            {
                lightest.estimated_duration_ms = lightest
                    .estimated_duration_ms
                    .saturating_add(c.estimated_duration_ms);
                lightest.cases.push(c);
            }
        }
    }
    shards
}

/// Re-assign uncompleted test cases from a failed shard onto remaining healthy devices.
#[must_use]
pub fn plan_recovery_shards(
    failed_cases: &[TestCaseSpec],
    healthy_udids: &[String],
) -> Vec<TestShardPlan> {
    build_test_shards(failed_cases, healthy_udids, false)
}

fn resolve_shard_devices(
    ctx: &SimctlContext,
    selector: &str,
    requested_shards: usize,
) -> Result<Vec<String>, SimctlOutcome> {
    if selector == "pool" {
        let now = now_unix_ms();
        let ready = discover_ready_pool_udids(&ctx.paths, now);
        if !ready.is_empty() {
            return Ok(ready.into_iter().take(requested_shards).collect());
        }
        let state = load_reconciled_state(ctx).map_err(|e| SimctlOutcome::err(1, e))?;
        let all: Vec<String> = state
            .set
            .devices
            .iter()
            .filter(|d| !is_device_lease_active(&ctx.paths, &d.udid, now))
            .take(requested_shards)
            .map(|d| d.udid.clone())
            .collect();
        if all.is_empty() {
            return Err(SimctlOutcome::err(
                EXIT_INVALID_DEVICE,
                "No unleased devices available in pool or device set",
            ));
        }
        return Ok(all);
    }
    let state = load_reconciled_state(ctx).map_err(|e| SimctlOutcome::err(1, e))?;
    let mut udids = Vec::new();
    for tok in selector.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let dev = resolve_device(&state.set.devices, &state.booted_flags, tok)
            .map_err(|(code, msg)| SimctlOutcome::err(code, msg))?;
        if !udids.contains(&dev.udid) {
            udids.push(dev.udid.clone());
        }
    }
    if udids.is_empty() {
        return Err(SimctlOutcome::err(
            EXIT_INVALID_DEVICE,
            "No matching simulator devices found",
        ));
    }
    Ok(udids)
}

fn discover_ready_pool_udids(paths: &XsimPaths, now_ms: u64) -> Vec<String> {
    let pool_root = paths.state_dir.join("fleet").join("pool");
    let mut udids = Vec::new();
    let Ok(groups) = fs::read_dir(&pool_root) else {
        return udids;
    };
    for grp in groups.flatten() {
        let Ok(slots) = fs::read_dir(grp.path()) else {
            continue;
        };
        for entry in slots.flatten() {
            let Ok(raw) = fs::read_to_string(entry.path()) else {
                continue;
            };
            if let Ok(slot) = serde_json::from_str::<StandbyPoolSlot>(&raw)
                && slot.state == "ready"
                && !is_device_lease_active(paths, &slot.udid, now_ms)
                && !udids.contains(&slot.udid)
            {
                udids.push(slot.udid);
            }
        }
    }
    udids.sort();
    udids
}

fn is_device_lease_active(paths: &XsimPaths, udid: &str, now_ms: u64) -> bool {
    let leases_dir = paths.state_dir.join("fleet").join("leases");
    let json_path = leases_dir.join(format!("{udid}.json"));
    if let Ok(raw) = fs::read_to_string(&json_path)
        && let Ok(existing) = serde_json::from_str::<FleetDeviceLease>(&raw)
        && existing.expires_unix_ms > now_ms
        && proc_alive(existing.holder_pid)
    {
        return true;
    }
    let lock_path = leases_dir.join(format!("{udid}.lock"));
    if lock_path.exists()
        && let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path)
    {
        if file.try_lock().is_err() {
            return true;
        }
        drop(file.unlock());
    }
    false
}

/// Acquire Stage G-aligned fleet leases under `XSIM_STATE_DIR/fleet/leases/<udid>.{lock,json}`.
///
/// # Errors
/// Returns an error string if a requested device already holds an active unexpired lease
/// or advisory `flock`, or if writing the lease artifacts fails.
pub fn acquire_xctest_shard_leases(
    paths: &XsimPaths,
    run_id: &str,
    udids: &[String],
    ttl_ms: u64,
    reset_policy: &str,
) -> Result<Vec<ShardLeaseHandle>, String> {
    let leases_dir = paths.state_dir.join("fleet").join("leases");
    fs::create_dir_all(&leases_dir).map_err(|e| format!("create fleet leases dir: {e}"))?;
    let mut handles = Vec::with_capacity(udids.len());
    let now = now_unix_ms();
    for (idx, udid) in udids.iter().enumerate() {
        match acquire_single_lease(&leases_dir, udid, run_id, idx, ttl_ms, reset_policy, now) {
            Ok(handle) => handles.push(handle),
            Err(err) => {
                release_all_leases(paths, &handles);
                return Err(err);
            }
        }
    }
    Ok(handles)
}

fn acquire_single_lease(
    leases_dir: &Path,
    udid: &str,
    run_id: &str,
    idx: usize,
    ttl_ms: u64,
    reset_policy: &str,
    now: u64,
) -> Result<ShardLeaseHandle, String> {
    let pid = std::process::id();
    let lock_path = leases_dir.join(format!("{udid}.lock"));
    let json_path = leases_dir.join(format!("{udid}.json"));
    let mut lock_file = open_and_flock(&lock_path, udid)?;
    if let Ok(raw) = fs::read_to_string(&json_path)
        && let Ok(existing) = serde_json::from_str::<FleetDeviceLease>(&raw)
        && existing.expires_unix_ms > now
        && proc_alive(existing.holder_pid)
    {
        drop(lock_file.unlock());
        return Err(format!(
            "device {udid} already leased by {} (pid {})",
            existing.holder_id, existing.holder_pid
        ));
    }
    drop(lock_file.set_len(0));
    lock_file
        .write_all(format!("{pid}\n").as_bytes())
        .map_err(|e| format!("write lease lock: {e}"))?;
    let lease = FleetDeviceLease {
        version: 1,
        lease_id: format!("lease-{run_id}-{idx}"),
        udid: udid.to_owned(),
        holder_id: format!("xctest-{run_id}-shard-{idx}"),
        holder_pid: pid,
        holder_start_ticks: crate::session::read_proc_starttime(pid).unwrap_or(0),
        owner_kind: "xctest".to_owned(),
        reset_policy: reset_policy.to_owned(),
        acquired_unix_ms: now,
        expires_unix_ms: now.saturating_add(ttl_ms),
        pool_slot: None,
        cgroup_slice: None,
        vulkan_device_uuid: None,
    };
    let encoded = serde_json::to_string_pretty(&lease).map_err(|e| format!("encode lease: {e}"))?;
    fs::write(&json_path, encoded)
        .map_err(|e| format!("write lease {}: {e}", json_path.display()))?;
    Ok(ShardLeaseHandle {
        lease,
        json_path,
        lock_path,
        lock_file,
    })
}

fn open_and_flock(lock_path: &Path, udid: &str) -> Result<File, String> {
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|e| format!("open lease lock {}: {e}", lock_path.display()))?;
    lock_file.try_lock().map_err(|e| {
        format!(
            "device {udid} advisory lock busy ({}): {e}",
            lock_path.display()
        )
    })?;
    Ok(lock_file)
}

/// Release acquired shard leases owned by the current holder without unlinking `.lock` inodes.
pub fn release_all_leases(_paths: &XsimPaths, handles: &[ShardLeaseHandle]) {
    for handle in handles {
        if let Ok(raw) = fs::read_to_string(&handle.json_path)
            && let Ok(existing) = serde_json::from_str::<FleetDeviceLease>(&raw)
            && existing.lease_id == handle.lease.lease_id
        {
            drop(fs::remove_file(&handle.json_path));
        }
        drop(handle.lock_file.unlock());
    }
}

fn proc_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}/stat")).is_file()
}

/// Parse mixed `XCTest` stdout lines (`Test Case '...' passed/failed`) and Swift Testing
/// JSON event lines into [`TestCaseOutcome`] records.
#[must_use]
pub fn parse_mixed_test_events(
    raw: &str,
    device_udid: &str,
    shard_index: usize,
) -> Vec<TestCaseOutcome> {
    let mut out = Vec::new();
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with('{')
            && let Some(outcome) = parse_swift_testing_json_line(line, device_udid, shard_index)
        {
            out.push(outcome);
            continue;
        }
        if let Some(outcome) = parse_xctest_line(line, device_udid, shard_index) {
            out.push(outcome);
        }
    }
    out
}

fn parse_swift_testing_json_line(
    line: &str,
    device_udid: &str,
    shard_index: usize,
) -> Option<TestCaseOutcome> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let payload = v.get("payload")?;
    let event_kind = payload.get("kind").and_then(serde_json::Value::as_str)?;
    let status = match event_kind {
        "testEnded" | "passed" | "pass" => TestStatus::Passed,
        "issueRecorded" | "failed" | "fail" => TestStatus::Failed,
        "testSkipped" | "skipped" | "skip" => TestStatus::Skipped,
        _ => return None,
    };
    let id = payload
        .get("testID")
        .or_else(|| payload.get("identifier"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("SwiftTesting/Unknown")
        .to_owned();
    let (suite, name) = split_suite_and_name(&id);
    let dur_ms = payload
        .get("durationMs")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    let msg = payload
        .get("message")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some(TestCaseOutcome {
        identifier: id,
        target: "SwiftTesting".to_owned(),
        suite,
        name,
        framework: TestFramework::SwiftTesting,
        status,
        duration_ms: dur_ms,
        failure_message: msg,
        failure_file: None,
        failure_line: None,
        device_udid: device_udid.to_owned(),
        shard_index,
    })
}

fn parse_xctest_line(line: &str, device_udid: &str, shard_index: usize) -> Option<TestCaseOutcome> {
    let after = line.strip_prefix("Test Case '")?;
    let end_quote = after.find('\'')?;
    let raw_name = after.get(..end_quote)?;
    let rest = after.get(end_quote + 1..)?.trim();
    let status = if rest.starts_with("passed") {
        TestStatus::Passed
    } else if rest.starts_with("failed") {
        TestStatus::Failed
    } else if rest.starts_with("skipped") {
        TestStatus::Skipped
    } else {
        return None;
    };
    let trimmed = raw_name.trim_start_matches("-[").trim_end_matches(']');
    let (suite, name) = match trimmed.split_once(' ') {
        Some((s, m)) => (s.to_owned(), m.to_owned()),
        None => ("DefaultSuite".to_owned(), trimmed.to_owned()),
    };
    let duration_ms = extract_paren_seconds_ms(rest).unwrap_or(1);
    Some(TestCaseOutcome {
        identifier: format!("{suite}/{name}"),
        target: suite.clone(),
        suite,
        name,
        framework: TestFramework::Xctest,
        status,
        duration_ms,
        failure_message: (status == TestStatus::Failed).then(|| rest.to_owned()),
        failure_file: None,
        failure_line: None,
        device_udid: device_udid.to_owned(),
        shard_index,
    })
}

fn extract_paren_seconds_ms(rest: &str) -> Option<u64> {
    let open = rest.find('(')?;
    let close = rest.get(open + 1..)?.find(" seconds)")?;
    let secs_str = rest.get(open + 1..open + 1 + close)?.trim();
    let secs: f64 = secs_str.parse().ok()?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "bounded test duration >= 0"
    )]
    #[expect(clippy::cast_sign_loss, reason = "duration clamped non-negative")]
    let ms = (secs.max(0.0) * 1000.0).round() as u64;
    Some(ms)
}

/// Build an aggregated [`TestRunSummary`] from individual test outcomes.
#[must_use]
pub fn build_run_summary(
    run_id: &str,
    started_at_epoch_ms: u64,
    finished_at_epoch_ms: u64,
    cases: Vec<TestCaseOutcome>,
    coverage: Option<CoverageSummary>,
) -> TestRunSummary {
    let passed_count = cases
        .iter()
        .filter(|c| c.status == TestStatus::Passed)
        .count();
    let failed_count = cases
        .iter()
        .filter(|c| c.status == TestStatus::Failed)
        .count();
    let skipped_count = cases
        .iter()
        .filter(|c| c.status == TestStatus::Skipped)
        .count();
    let sum_ms: u64 = cases.iter().map(|c| c.duration_ms).sum();
    let duration_ms = finished_at_epoch_ms
        .saturating_sub(started_at_epoch_ms)
        .max(sum_ms);
    TestRunSummary {
        schema: "xsim.xcresult.v1".to_owned(),
        run_id: run_id.to_owned(),
        started_at_epoch_ms,
        finished_at_epoch_ms,
        total_count: cases.len(),
        passed_count,
        failed_count,
        skipped_count,
        duration_ms,
        cases,
        coverage,
    }
}

/// Write an Apple-structured `.xcresult` directory bundle (`Info.plist` + `summary.json`).
///
/// # Errors
/// Returns an error string if creating directories or writing files fails.
pub fn write_xcresult_bundle(bundle_dir: &Path, summary: &TestRunSummary) -> Result<(), String> {
    fs::create_dir_all(bundle_dir.join("Data"))
        .map_err(|e| format!("create xcresult dir {}: {e}", bundle_dir.display()))?;
    let mut version_dict = plist::Dictionary::new();
    version_dict.insert("major".to_owned(), plist::Value::Integer(3.into()));
    version_dict.insert("minor".to_owned(), plist::Value::Integer(53.into()));
    let mut storage_dict = plist::Dictionary::new();
    storage_dict.insert(
        "backend".to_owned(),
        plist::Value::String("fileBacked2".to_owned()),
    );
    let mut root_dict = plist::Dictionary::new();
    root_dict.insert("version".to_owned(), plist::Value::Dictionary(version_dict));
    root_dict.insert("storage".to_owned(), plist::Value::Dictionary(storage_dict));
    root_dict.insert(
        "externalLocations".to_owned(),
        plist::Value::Array(Vec::new()),
    );
    plist::Value::Dictionary(root_dict)
        .to_file_xml(bundle_dir.join("Info.plist"))
        .map_err(|e| format!("write Info.plist: {e}"))?;
    let summary_json = serde_json::to_string_pretty(summary)
        .map_err(|e| format!("serialize xcresult summary: {e}"))?;
    fs::write(bundle_dir.join("summary.json"), summary_json)
        .map_err(|e| format!("write summary.json: {e}"))
}

/// Render standard `JUnit` XML from a [`TestRunSummary`].
#[must_use]
pub fn render_junit_xml(summary: &TestRunSummary) -> String {
    let mut suites: BTreeMap<&str, Vec<&TestCaseOutcome>> = BTreeMap::new();
    for case in &summary.cases {
        suites.entry(case.suite.as_str()).or_default().push(case);
    }
    let total_secs = format!("{:.3}", millis_to_secs(summary.duration_ms));
    let mut lines = vec![
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>".to_owned(),
        format!(
            "<testsuites tests=\"{}\" failures=\"{}\" skipped=\"{}\" time=\"{total_secs}\">",
            summary.total_count, summary.failed_count, summary.skipped_count
        ),
    ];
    for (suite_name, cases) in suites {
        let fails = cases
            .iter()
            .filter(|c| c.status == TestStatus::Failed)
            .count();
        let skips = cases
            .iter()
            .filter(|c| c.status == TestStatus::Skipped)
            .count();
        let suite_ms: u64 = cases.iter().map(|c| c.duration_ms).sum();
        let suite_secs = format!("{:.3}", millis_to_secs(suite_ms));
        lines.push(format!(
            "  <testsuite name=\"{}\" tests=\"{}\" failures=\"{fails}\" skipped=\"{skips}\" time=\"{suite_secs}\">",
            escape_xml(suite_name),
            cases.len()
        ));
        for c in cases {
            append_junit_case(&mut lines, c);
        }
        lines.push("  </testsuite>".to_owned());
    }
    lines.push("</testsuites>".to_owned());
    let mut xml = lines.join("\n");
    xml.push('\n');
    xml
}

fn append_junit_case(lines: &mut Vec<String>, c: &TestCaseOutcome) {
    let secs = format!("{:.3}", millis_to_secs(c.duration_ms));
    let head = format!(
        "    <testcase classname=\"{}\" name=\"{}\" time=\"{secs}\"",
        escape_xml(&c.suite),
        escape_xml(&c.name)
    );
    match c.status {
        TestStatus::Passed => lines.push(format!("{head}/>")),
        TestStatus::Skipped => {
            lines.push(format!("{head}>"));
            lines.push("      <skipped/>".to_owned());
            lines.push("    </testcase>".to_owned());
        }
        TestStatus::Failed => {
            let msg = c.failure_message.as_deref().unwrap_or("test failed");
            let esc = escape_xml(msg);
            lines.push(format!("{head}>"));
            lines.push(format!("      <failure message=\"{esc}\">{esc}</failure>"));
            lines.push("    </testcase>".to_owned());
        }
    }
}

/// Write `JUnit` XML report to disk cleanly.
///
/// # Errors
/// Returns an error string when parent dir creation or file write fails.
pub fn write_junit_xml(path: &Path, summary: &TestRunSummary) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create junit parent: {e}"))?;
    }
    fs::write(path, render_junit_xml(summary)).map_err(|e| format!("write junit xml: {e}"))
}

fn millis_to_secs(ms: u64) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "millisecond counter fits f64")]
    {
        (ms as f64) / 1000.0
    }
}

fn escape_xml(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Parse an LCOV `.info` tracefile purely in Rust.
///
/// # Errors
/// Returns an error string on malformed `DA:` / `FN:` / `FNDA:` records.
pub fn parse_lcov(raw: &str) -> Result<Vec<FileCoverage>, String> {
    let mut files = Vec::new();
    let mut current: Option<FileCoverage> = None;
    for line in raw.lines().map(str::trim) {
        if line.is_empty() || line.starts_with("TN:") {
            continue;
        }
        if let Some(sf) = line.strip_prefix("SF:") {
            if sf.is_empty() {
                return Err("malformed LCOV SF record: empty source path".to_owned());
            }
            if let Some(prev) = current.replace(FileCoverage {
                source_file: sf.to_owned(),
                line_hits: BTreeMap::new(),
                function_hits: BTreeMap::new(),
                function_lines: BTreeMap::new(),
            }) {
                files.push(prev);
            }
        } else if line == "end_of_record" {
            let Some(fc) = current.take() else {
                return Err("malformed LCOV: end_of_record without active SF".to_owned());
            };
            files.push(fc);
        } else if let Some(fc) = current.as_mut() {
            apply_lcov_record(line, fc)?;
        } else {
            return Err(format!("malformed LCOV record outside SF block: {line}"));
        }
    }
    if let Some(fc) = current {
        files.push(fc);
    }
    if files.is_empty() {
        return Err("invalid LCOV tracefile: no SF records found".to_owned());
    }
    Ok(files)
}

fn apply_lcov_record(line: &str, fc: &mut FileCoverage) -> Result<(), String> {
    if let Some(rest) = line.strip_prefix("DA:") {
        let mut parts = rest.split(',');
        let line_no = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| format!("malformed LCOV DA line number: {line}"))?;
        let hits = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| format!("malformed LCOV DA hit count: {line}"))?;
        let entry = fc.line_hits.entry(line_no).or_insert(0);
        *entry = entry.saturating_add(hits);
    } else if let Some(rest) = line.strip_prefix("FN:") {
        let (ln_raw, name) = rest
            .split_once(',')
            .ok_or_else(|| format!("malformed LCOV FN line: {line}"))?;
        let line_no = ln_raw
            .parse::<u32>()
            .map_err(|_| format!("malformed LCOV FN line number: {line}"))?;
        fc.function_lines.insert(name.to_owned(), line_no);
        fc.function_hits.entry(name.to_owned()).or_insert(0);
    } else if let Some(rest) = line.strip_prefix("FNDA:") {
        let (hits_raw, name) = rest
            .split_once(',')
            .ok_or_else(|| format!("malformed LCOV FNDA line: {line}"))?;
        let hits = hits_raw
            .parse::<u64>()
            .map_err(|_| format!("malformed LCOV FNDA hits: {line}"))?;
        let entry = fc.function_hits.entry(name.to_owned()).or_insert(0);
        *entry = entry.saturating_add(hits);
    }
    Ok(())
}

/// Merge multiple shard [`FileCoverage`] lists, summing execution counts cleanly.
#[must_use]
pub fn merge_lcov_reports(reports: &[Vec<FileCoverage>]) -> Vec<FileCoverage> {
    let mut by_file: BTreeMap<String, FileCoverage> = BTreeMap::new();
    for report in reports {
        for fc in report {
            let entry = by_file
                .entry(fc.source_file.clone())
                .or_insert_with(|| FileCoverage {
                    source_file: fc.source_file.clone(),
                    line_hits: BTreeMap::new(),
                    function_hits: BTreeMap::new(),
                    function_lines: BTreeMap::new(),
                });
            for (&ln, &hits) in &fc.line_hits {
                let slot = entry.line_hits.entry(ln).or_insert(0);
                *slot = slot.saturating_add(hits);
            }
            for (name, &ln) in &fc.function_lines {
                entry.function_lines.insert(name.clone(), ln);
            }
            for (name, &hits) in &fc.function_hits {
                let slot = entry.function_hits.entry(name.clone()).or_insert(0);
                *slot = slot.saturating_add(hits);
            }
        }
    }
    by_file.into_values().collect()
}

/// Render [`FileCoverage`] entries back to standard LCOV `.info` text.
#[must_use]
pub fn render_lcov(files: &[FileCoverage]) -> String {
    let mut lines = Vec::new();
    for fc in files {
        lines.push(format!("SF:{}", fc.source_file));
        for (name, ln) in &fc.function_lines {
            lines.push(format!("FN:{ln},{name}"));
        }
        for (name, hits) in &fc.function_hits {
            lines.push(format!("FNDA:{hits},{name}"));
        }
        let fnf = fc.function_hits.len();
        let fnh = fc.function_hits.values().filter(|&&h| h > 0).count();
        if fnf > 0 {
            lines.push(format!("FNF:{fnf}"));
            lines.push(format!("FNH:{fnh}"));
        }
        for (ln, hits) in &fc.line_hits {
            lines.push(format!("DA:{ln},{hits}"));
        }
        let lf = fc.line_hits.len();
        let lh = fc.line_hits.values().filter(|&&h| h > 0).count();
        lines.push(format!("LF:{lf}"));
        lines.push(format!("LH:{lh}"));
        lines.push("end_of_record".to_owned());
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// Compute aggregate line and function coverage percentages.
#[must_use]
pub fn summarize_coverage(files: &[FileCoverage]) -> CoverageSummary {
    let mut lines_found = 0u64;
    let mut lines_hit = 0u64;
    let mut functions_found = 0u64;
    let mut functions_hit = 0u64;
    for fc in files {
        lines_found = lines_found.saturating_add(u64::try_from(fc.line_hits.len()).unwrap_or(0));
        lines_hit = lines_hit.saturating_add(
            u64::try_from(fc.line_hits.values().filter(|&&h| h > 0).count()).unwrap_or(0),
        );
        functions_found =
            functions_found.saturating_add(u64::try_from(fc.function_hits.len()).unwrap_or(0));
        functions_hit = functions_hit.saturating_add(
            u64::try_from(fc.function_hits.values().filter(|&&h| h > 0).count()).unwrap_or(0),
        );
    }
    #[expect(clippy::cast_precision_loss, reason = "line counts fit f64")]
    let line_coverage_pct = if lines_found == 0 {
        0.0
    } else {
        (lines_hit as f64) * 100.0 / (lines_found as f64)
    };
    #[expect(clippy::cast_precision_loss, reason = "function counts fit f64")]
    let function_coverage_pct = if functions_found == 0 {
        0.0
    } else {
        (functions_hit as f64) * 100.0 / (functions_found as f64)
    };
    CoverageSummary {
        files_count: files.len(),
        lines_found,
        lines_hit,
        line_coverage_pct,
        functions_found,
        functions_hit,
        function_coverage_pct,
    }
}

/// Merge `.profraw` profile files into `.profdata` via `llvm-profdata`.
///
/// # Errors
/// Returns an error string when `llvm-profdata` is missing or exits non-zero.
pub fn merge_profraw_to_profdata(
    profraws: &[PathBuf],
    out_profdata: &Path,
) -> Result<PathBuf, String> {
    if profraws.is_empty() {
        return Err("no .profraw files specified".to_owned());
    }
    let tool = find_llvm_tool(&["llvm-profdata", "llvm-profdata-19", "llvm-profdata-18"])
        .ok_or_else(|| "llvm-profdata binary not found on host".to_owned())?;
    let mut cmd = Command::new(tool);
    cmd.args(["merge", "-sparse"]);
    for p in profraws {
        cmd.arg(p);
    }
    cmd.arg("-o").arg(out_profdata);
    let out = cmd
        .output()
        .map_err(|e| format!("run llvm-profdata: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "llvm-profdata failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out_profdata.to_path_buf())
}

/// Export an `.profdata` file to LCOV format via `llvm-cov` and summarize coverage.
///
/// # Errors
/// Returns an error string when `llvm-cov` is absent, binaries are omitted, or export fails.
pub fn export_profdata_to_lcov(
    profdata: &Path,
    binaries: &[PathBuf],
    lcov_out: Option<&Path>,
) -> Result<CoverageSummary, String> {
    let Some(first_bin) = binaries.first() else {
        return Err("at least one --binary path is required for llvm-cov export".to_owned());
    };
    let tool = find_llvm_tool(&["llvm-cov", "llvm-cov-19", "llvm-cov-18"])
        .ok_or_else(|| "llvm-cov binary not found on host".to_owned())?;
    let mut cmd = Command::new(tool);
    cmd.args(["export", "-format=lcov", "-instr-profile"])
        .arg(profdata)
        .arg(first_bin);
    for extra in binaries.iter().skip(1) {
        cmd.arg("-object").arg(extra);
    }
    let out = cmd.output().map_err(|e| format!("run llvm-cov: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "llvm-cov export failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if let Some(dest) = lcov_out {
        fs::write(dest, &text).map_err(|e| format!("write lcov {}: {e}", dest.display()))?;
    }
    let parsed = parse_lcov(&text)?;
    Ok(summarize_coverage(&parsed))
}

fn find_llvm_tool(names: &[&str]) -> Option<PathBuf> {
    let dirs = ["/usr/lib/llvm-19/bin", "/usr/lib/llvm-18/bin", "/usr/bin"];
    for name in names {
        for dir in dirs {
            let candidate = Path::new(dir).join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn now_unix_ms() -> u64 {
    #[expect(clippy::cast_possible_truncation, reason = "epoch ms fits u64")]
    {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }
}
