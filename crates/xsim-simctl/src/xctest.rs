//! Clean-room `XCTest` / `XCUITest` + Swift Testing harness, `.xcresult` / `JUnit` XML writers,
//! LLVM `.profdata` / LCOV coverage engine, and Stage G fleet-aligned pool test sharding.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use plist::Value as Plist;
use serde::{Deserialize, Serialize};
use xsim_core::env::XsimPaths;
use xsim_runtime::ContainerEngine;
use xsim_runtime::pool::StandbyPool;
use xsim_runtime::supervisor::{
    FleetSupervisor, HostAdmissionPolicy, LeaseOwnerKind, validate_safe_token, write_json_atomic,
};

use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, load_reconciled_state};
use crate::store::resolve_device;
use crate::{EXIT_INVALID_DEVICE, SimctlCommand, SimctlParseError};

/// Failure handling and reporting options for a live run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    pub retries: u8,
    pub artifacts_dir: Option<PathBuf>,
    pub html_report: Option<PathBuf>,
    pub replace_dead: bool,
    pub watchdog_timeout: Duration,
    #[cfg(test)]
    hosted_grace: Option<Duration>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            retries: 0,
            artifacts_dir: None,
            html_report: None,
            replace_dead: false,
            watchdog_timeout: Duration::from_secs(10),
            #[cfg(test)]
            hosted_grace: None,
        }
    }
}

impl RunOptions {
    /// Ordinary runs have no deadline. Recovery bounds each command unless
    /// the caller supplies a positive timeout in seconds.
    #[must_use]
    pub fn hosted_timeout(&self, env: &BTreeMap<String, String>) -> Option<Duration> {
        const HOSTED: &str = "XSIM_XCTEST_HOSTED_TIMEOUT_SECS";
        const LEGACY: &str = "XSIM_XCTEST_TIMEOUT_SECS";
        let mut selected = None;
        for key in [HOSTED, LEGACY] {
            let Some(raw) = env.get(key) else { continue };
            let raw = raw.trim();
            if raw.bytes().all(|b| b.is_ascii_digit())
                && let Ok(secs) = raw.parse::<u64>()
                && secs > 0
            {
                selected.get_or_insert_with(|| Duration::from_secs(secs));
                continue;
            }
            let action = if key == HOSTED {
                "trying XSIM_XCTEST_TIMEOUT_SECS"
            } else {
                "ignoring it"
            };
            drop(writeln!(
                std::io::stderr(),
                "xsim: warning: invalid {key} (expected positive seconds), {action}"
            ));
        }
        selected.or_else(|| self.replace_dead.then_some(Duration::from_secs(120)))
    }
}

/// Subcommand action parsed under `simctl xctest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XctestAction {
    /// Parse `.xctestrun` plist into a structured target/filter plan.
    Parse { xctestrun: PathBuf, json: bool },
    /// Compute shards across devices/pool and inspect fleet lease allocation.
    Shard {
        devices_csv: String,
        xctestrun: PathBuf,
        shards: Option<usize>,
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
        shards: Option<usize>,
        coverage: bool,
        dry_run: bool,
        sdk_root: Option<PathBuf>,
        xsim_bin: Option<PathBuf>,
        options: Box<RunOptions>,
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
    #[serde(default)]
    pub flaky: bool,
    #[serde(default = "first_attempt")]
    pub attempts: usize,
    #[serde(default)]
    pub artifacts: Vec<PathBuf>,
    pub failure_file: Option<String>,
    pub failure_line: Option<u32>,
    pub device_udid: String,
    pub shard_index: usize,
}

const fn first_attempt() -> usize {
    1
}

/// Successful failover within a shard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceReplacement {
    pub failed_udid: String,
    pub replacement_udid: String,
    pub reason: String,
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
    pub status: TestStatus,
    pub total_count: usize,
    pub passed_count: usize,
    pub failed_count: usize,
    #[serde(default)]
    pub flaky_count: usize,
    #[serde(default)]
    pub device_replacements: Vec<DeviceReplacement>,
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub external_process_lease: bool,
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
    released: std::sync::atomic::AtomicBool,
}

impl Drop for ShardLeaseHandle {
    fn drop(&mut self) {
        self.release();
    }
}

impl ShardLeaseHandle {
    fn release(&self) {
        if self
            .released
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        if self.lease.owner_kind == "xctest"
            && let Ok(raw) = fs::read_to_string(&self.json_path)
            && let Ok(existing) = serde_json::from_str::<FleetDeviceLease>(&raw)
            && existing.lease_id == self.lease.lease_id
        {
            drop(fs::remove_file(&self.json_path));
        }
        drop(self.lock_file.unlock());
    }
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

fn parse_shard_count(raw: &str) -> Result<usize, SimctlParseError> {
    raw.parse::<usize>()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| SimctlParseError::UnknownFlag {
            subcommand: "xctest",
            flag: format!("--shards {raw}"),
        })
}

fn parse_xctest_shard(args: &[String]) -> Result<XctestAction, SimctlParseError> {
    let mut devices_csv: Option<String> = None;
    let mut xctestrun: Option<PathBuf> = None;
    let mut shards = None;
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
                shards = Some(parse_shard_count(raw)?);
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
            "--junit" | "--junit-xml" => {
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
    options: RunOptions,
    dev: Option<String>,
    xctestrun: Option<PathBuf>,
    result_bundle: Option<PathBuf>,
    junit_xml: Option<PathBuf>,
    lcov_out: Option<PathBuf>,
    only_testing: Vec<String>,
    skip_testing: Vec<String>,
    shards: Option<usize>,
    coverage: bool,
    dry_run: bool,
    sdk_root: Option<PathBuf>,
    xsim_bin: Option<PathBuf>,
    json: bool,
}

fn parse_xctest_run(args: &[String]) -> Result<XctestAction, SimctlParseError> {
    let mut b = RunCliBuilder::default();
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
        sdk_root: b.sdk_root,
        xsim_bin: b.xsim_bin,
        options: Box::new(b.options),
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
        "--junit" | "--junit-xml" => {
            b.junit_xml = Some(PathBuf::from(next_val(args, idx, "<xml>")?));
            Ok(2)
        }
        "--lcov" => {
            b.lcov_out = Some(PathBuf::from(next_val(args, idx, "<lcov>")?));
            Ok(2)
        }
        "--sdk-root" => {
            b.sdk_root = Some(PathBuf::from(next_val(args, idx, "<sdk_root>")?));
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
            b.shards = Some(parse_shard_count(raw)?);
            Ok(2)
        }
        "--replace-dead" => {
            b.options.replace_dead = true;
            Ok(1)
        }
        "--retries" | "--watchdog-timeout" | "--artifacts-dir" | "--html-report" => {
            run_option(&mut b.options, arg, next_val(args, idx, "<value>")?)?;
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

fn run_option(opts: &mut RunOptions, flag: &str, value: &str) -> Result<(), SimctlParseError> {
    let invalid = || SimctlParseError::UnknownFlag {
        subcommand: "xctest",
        flag: format!("{flag} {value}"),
    };
    match flag {
        "--retries" => {
            opts.retries = value
                .parse()
                .ok()
                .filter(|n: &u8| *n <= 5)
                .ok_or_else(invalid)?;
        }
        "--watchdog-timeout" => {
            opts.watchdog_timeout = Duration::from_secs(
                value
                    .parse()
                    .ok()
                    .filter(|n| (1..=120).contains(n))
                    .ok_or_else(invalid)?,
            );
        }
        "--artifacts-dir" if !value.is_empty() => opts.artifacts_dir = Some(value.into()),
        "--html-report" if !value.is_empty() => opts.html_report = Some(value.into()),
        _ => return Err(invalid()),
    }
    Ok(())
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
            sdk_root,
            xsim_bin,
            options,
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
            sdk_root.as_deref(),
            xsim_bin.as_deref(),
            options,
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
    shards: Option<usize>,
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
    shards: Option<usize>,
    coverage: bool,
    dry_run: bool,
    sdk_root: Option<&Path>,
    xsim_bin: Option<&Path>,
    options: &RunOptions,
    json: bool,
) -> SimctlOutcome {
    let mut plan = match read_plan(xctestrun, !dry_run) {
        Ok(p) => p,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let mut udids = match resolve_shard_devices(ctx, device_or_pool, shards) {
        Ok(u) => u,
        Err(outcome) => return outcome,
    };
    let cases = expand_plan_cases(&plan, only_testing, skip_testing);
    udids.truncate(shards.unwrap_or(udids.len()).min(cases.len().max(1)));
    let shard_plans = build_test_shards(&cases, &udids, false);
    let run_id = format!("run-{}-{}", std::process::id(), now_unix_ms());
    let leases = match acquire_xctest_shard_leases(&ctx.paths, &run_id, &udids, 60_000, "warm") {
        Ok(l) => l,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if !dry_run {
        for target in &mut plan.targets {
            target.skip_identifiers.extend_from_slice(skip_testing);
        }
        let run = LiveRun {
            ctx,
            options,
            command_timeout: options.hosted_timeout(&ctx.env_vars),
            recovery: (device_or_pool == "pool" && options.replace_dead)
                .then(|| Mutex::new(udids.into_iter().collect())),
            plan: &plan,
            stub: xsim_bin,
            sdk: sdk_root,
            profiles: (coverage || lcov_out.is_some())
                .then(|| ctx.paths.state_dir.join("fleet/profraw").join(&run_id)),
        };
        return live_report(
            run.execute(&shard_plans, &run_id, lcov_out, leases),
            result_bundle,
            junit_xml,
            options,
            json,
        );
    }
    let outcome = emit_dry_run_plan(
        &shard_plans,
        &leases,
        result_bundle,
        junit_xml,
        options,
        json,
    );
    release_all_leases(&ctx.paths, &leases);
    outcome
}

fn emit_dry_run_plan(
    shard_plans: &[TestShardPlan],
    leases: &[ShardLeaseHandle],
    result_bundle: Option<&Path>,
    junit_xml: Option<&Path>,
    options: &RunOptions,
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
                flaky: false,
                attempts: 1,
                artifacts: Vec::new(),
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
    if let Err(e) = write_html(options, &summary) {
        return SimctlOutcome::err(1, e);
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

const GUEST_TMP: &str = "/Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp";
const PLATFORM: &str = "Platforms/iPhoneSimulator.platform/Developer";
const ZERO_EVENTS: &str = "zero test events emitted; refusing silent pass";
// Allow engine startup and delivery of the guest's exit 124 before the watchdog fires.
const HOSTED_WAIT_OUTER_GRACE: Duration = Duration::from_secs(15);

fn hosted_wait_limit(timeout: Option<Duration>, grace: Duration) -> Option<Duration> {
    timeout.map(|limit| limit.saturating_add(grace))
}

const HOSTED_WAIT_SCRIPT: &str = r#"
import os, sys, time
from pathlib import Path
mode, needle, secs, *logs = sys.argv[1:]
me, pre = os.getpid(), needle.rstrip("/") + "/"
alt = needle if needle.startswith("/Volumes/SystemRoot") else "/Volumes/SystemRoot" + needle
markers = (
    "Test Suite 'All tests' passed",
    "Test Suite 'All tests' failed",
    "Test Suite 'Selected tests' passed",
    "Test Suite 'Selected tests' failed",
    "Executed ",
)
def alive():
    # Check all command lines before slower maps reads can hide short-lived apps.
    candidates = []
    for p in Path("/proc").iterdir():
        if not p.name.isdigit() or int(p.name) == me:
            continue
        try:
            args = [a.decode("utf-8", "replace") for a in (p / "cmdline").read_bytes().split(b"\0") if a]
            if not args or Path(args[0]).name.startswith("python"):
                continue
            if any(pre in a or a in (needle, alt) for a in args):
                return True
            candidates.append(p)
        except OSError:
            continue
    for p in candidates:
        try:
            if pre.encode() in (p / "maps").read_bytes():
                return True
        except OSError:
            continue
    return False
def done():
    for lp in logs:
        try:
            txt = Path(lp).read_text("utf-8", "replace")
            if any(m in txt for m in markers):
                return True
        except OSError:
            pass
    return False
start = time.monotonic()
deadline = start + float(secs)
if mode == "gone":
    while alive() and time.monotonic() < deadline:
        time.sleep(0.05)
    sys.exit(0)
appear = start + min(15.0, float(secs))
seen = False
while True:
    if alive():
        seen = True
        if time.monotonic() >= deadline:
            sys.exit(124)
    elif seen or done() or time.monotonic() >= appear:
        time.sleep(0.15)
        sys.exit(0)
    time.sleep(0.05)
"#;

struct SimulatorDevtools {
    runner: Option<PathBuf>,
    frameworks: Vec<PathBuf>,
    libraries: Vec<PathBuf>,
}

fn discover_simulator_devtools(
    ctx: &SimctlContext,
    sdk: Option<&Path>,
    standalone: bool,
) -> Result<SimulatorDevtools, String> {
    let required = if standalone { "Testing" } else { "XCTest" };
    let mut roots = Vec::new();
    if let Some(root) = sdk {
        roots.push(root.to_path_buf());
    } else {
        if let Some(root) = ctx
            .env_vars
            .get("XSIM_IOS_SDK_ROOT")
            .filter(|s| !s.is_empty())
        {
            roots.push(PathBuf::from(root));
        }
        roots.push(ctx.paths.apple_store.clone());
        if let Some(home) = ctx.env_vars.get("HOME") {
            roots.push(Path::new(home).join(".swiftpm/swift-sdks/darwin.artifactbundle"));
        }
    }
    for root in &roots {
        let base = if root.extension().is_some_and(|e| e == "sdk") {
            root.ancestors().nth(2).unwrap_or(root)
        } else {
            root
        };
        for dev in [
            base.to_path_buf(),
            base.join("Developer"),
            base.join(PLATFORM),
            base.join("Developer").join(PLATFORM),
            base.join("Contents/Developer").join(PLATFORM),
            base.join("Xcode.app/Contents/Developer").join(PLATFORM),
            base.join("darwin.artifactbundle/Developer").join(PLATFORM),
        ] {
            if dev
                .join(format!("Library/Frameworks/{required}.framework"))
                .is_dir()
            {
                return platform_tools(&dev, standalone);
            }
        }
    }
    Err(format!(
        "Missing Apple iPhoneSimulator {required}.framework under {roots:?}. Specify --sdk-root"
    ))
}

fn platform_runner(dev: &Path) -> Result<PathBuf, String> {
    let mut platforms = vec![dev.to_path_buf()];
    if let Some(root) = dev.ancestors().nth(4) {
        platforms.push(root.join("Xcode.app/Contents/Developer").join(PLATFORM));
    }
    platforms
        .iter()
        .flat_map(|p| {
            [
                p.join("Library/Xcode/Agents/xctest"),
                p.join("usr/bin/xctest"),
            ]
        })
        .find(|p| p.is_file())
        .ok_or_else(|| format!("Missing Apple xctest runner for {}", dev.display()))
}

fn platform_tools(dev: &Path, standalone: bool) -> Result<SimulatorDevtools, String> {
    let runner = (!standalone).then(|| platform_runner(dev)).transpose()?;
    let public = dev.join("Library/Frameworks");
    let private = dev.join("Library/PrivateFrameworks");
    let mut frameworks = vec![public.join("Testing.framework")];
    let mut libraries = vec![dev.join("usr/lib/lib_TestingInterop.dylib")];
    for entry in fs::read_dir(&public).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("_Testing_") && n.ends_with(".framework"))
        {
            frameworks.push(path);
        }
    }
    if !standalone {
        frameworks.push(public.join("XCTest.framework"));
        frameworks.push(public.join("XCUIAutomation.framework"));
        libraries.push(dev.join("usr/lib/libXCTestBundleInject.dylib"));
        libraries.push(dev.join("usr/lib/libXCTestSwiftSupport.dylib"));
        for name in [
            "XCTestCore",
            "XCTAutomationSupport",
            "XCTestSupport",
            "XCUnit",
            "ResultDataPublisher",
        ] {
            frameworks.push(private.join(format!("{name}.framework")));
        }
    }
    for fw in &frameworks {
        if !fw.is_dir() {
            return Err(format!("Missing Apple framework {}", fw.display()));
        }
    }
    for path in &libraries {
        if !path.is_file() {
            return Err(format!("Missing Apple support library {}", path.display()));
        }
    }
    Ok(SimulatorDevtools {
        runner,
        frameworks,
        libraries,
    })
}

fn plist_dict<const N: usize>(fields: [(&str, Plist); N]) -> Plist {
    Plist::Dictionary(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

fn uid(n: u64) -> Plist {
    Plist::Uid(plist::Uid::new(n))
}

struct Archive(Vec<Plist>);

impl Archive {
    fn add(&mut self, value: Plist) -> Plist {
        self.0.push(value);
        uid(self.0.len() as u64)
    }

    fn class(&mut self, name: &str) -> Plist {
        self.add(plist_dict([
            ("$classname", name.to_owned().into()),
            (
                "$classes",
                Plist::Array(vec![name.to_owned().into(), "NSObject".to_owned().into()]),
            ),
        ]))
    }

    fn identifiers(&mut self, ids: &[String]) -> Plist {
        if ids.is_empty() {
            return uid(0);
        }
        let ident_class = self.class("XCTTestIdentifier");
        let mut values = Vec::with_capacity(ids.len());
        for raw in ids {
            let (cls, method) = split_test_identifier(raw);
            let cls_uid = self.add(cls.to_owned().into());
            let method_uid = method.map_or_else(|| uid(0), |m| self.add(m.to_owned().into()));
            values.push(self.add(plist_dict([
                ("$class", ident_class.clone()),
                ("className", cls_uid),
                ("methodName", method_uid),
            ])));
        }
        let arr_class = self.class("NSArray");
        let arr = self.add(plist_dict([
            ("$class", arr_class),
            ("NS.objects", Plist::Array(values)),
        ]));
        let set_class = self.class("XCTTestIdentifierSet");
        self.add(plist_dict([("$class", set_class), ("identifiers", arr)]))
    }
}

fn split_test_identifier(raw: &str) -> (&str, Option<&str>) {
    let mut rev = raw
        .trim()
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .rev();
    match (rev.next(), rev.next()) {
        (Some(method_raw), Some(cls)) => {
            let method = method_raw.trim_end_matches("()");
            (cls, (!method.is_empty()).then_some(method))
        }
        (Some(cls), None) => (cls, None),
        (None, _) => ("", None),
    }
}

fn file_url(path: &Path) -> String {
    let mut url = "file://".to_owned();
    for byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(byte) {
            url.push(char::from(*byte));
        } else {
            write!(url, "%{byte:02X}").ok();
        }
    }
    url
}

fn xctest_configuration(
    module: &str,
    bundle: &Path,
    only: &[String],
    skip: &[String],
    session: &str,
    ui: Option<&UiTarget>,
) -> Result<Plist, String> {
    // UID 0 is nil. Reserve UID 1 for the root configuration.
    let mut objects = Archive(vec!["$null".to_owned().into()]);
    let url_class = objects.class("NSURL");
    let url = objects.add(file_url(bundle).into());
    let uuid_class = objects.class("NSUUID");
    let uuid = session.replace('-', "");
    let bytes = u128::from_str_radix(&uuid, 16)
        .map_err(|e| e.to_string())?
        .to_be_bytes();
    let mut config = plist_dict([
        ("$class", objects.class("XCTestConfiguration")),
        ("productModuleName", objects.add(module.to_owned().into())),
        (
            "testBundleURL",
            objects.add(plist_dict([
                ("$class", url_class),
                ("NS.base", uid(0)),
                ("NS.relative", url),
            ])),
        ),
        ("testIdentifiersToRun", objects.identifiers(only)),
        ("testIdentifiersToSkip", objects.identifiers(skip)),
        (
            "sessionIdentifier",
            objects.add(plist_dict([
                ("$class", uuid_class),
                ("NS.uuidbytes", Plist::Data(bytes.to_vec())),
            ])),
        ),
        ("treatMissingBaselinesAsFailures", false.into()),
        ("reportResultsToIDE", false.into()),
        ("disablePerformanceMetrics", false.into()),
    ]);
    if let (Some(ui), Plist::Dictionary(dict)) = (ui, &mut config) {
        dict.insert("initializeForUITesting".into(), true.into());
        if let Some(app) = &ui.app {
            dict.insert(
                "targetApplicationPath".into(),
                objects.add(app.display().to_string().into()),
            );
        }
        if let Some(id) = &ui.id {
            dict.insert(
                "targetApplicationBundleID".into(),
                objects.add(id.clone().into()),
            );
        }
    }
    objects.0.insert(1, config);
    Ok(plist_dict([
        ("$archiver", "NSKeyedArchiver".to_owned().into()),
        ("$version", 100_000.into()),
        ("$top", plist_dict([("root", uid(1))])),
        ("$objects", Plist::Array(objects.0)),
    ]))
}

fn optional_bundle_info(path: &Path, key: &str) -> Option<String> {
    bundle_info(path, key).ok()
}

fn bundle_info(path: &Path, key: &str) -> Result<String, String> {
    let info = path.join("Info.plist");
    Plist::from_file(&info)
        .map_err(|e| format!("read {}: {e}", info.display()))?
        .as_dictionary()
        .and_then(|d| dict_str(d, key))
        .filter(|v| !v.is_empty() && !v.contains('/') && v != "." && v != "..")
        .ok_or_else(|| format!("Missing or invalid {key} in {}", info.display()))
}

fn basename(path: &Path) -> Result<&str, String> {
    path.file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("Invalid path {}", path.display()))
}

// Clear stale directories from interrupted runs while refusing symlinks. All paths are positional arguments.
const STAGE: &str = r#"
set -eu
tmp=$1; engine=$2; shift 2
test ! -L "$tmp" || exit 1
mkdir -p -- "$tmp"
dev=$tmp/xsim-devtools
tests=$tmp/xsim-tests
test ! -L "$dev" || exit 1
test ! -L "$tests" || exit 1
rm -rf -- "$dev" "$tests"
mkdir -- "$dev"
trap 'rm -rf -- "$dev"' EXIT
mkdir -- "$tests"
trap 'rm -rf -- "$dev" "$tests"' EXIT
mkdir -p "$dev/Frameworks" "$dev/usr/lib" "$tests/output"
touch "$tests/output/host.stdout.log" "$tests/output/host.stderr.log"
while [ "$#" -gt 0 ]; do
    cp -aH -- "$1" "$tmp/$2"
    shift 2
done
chmod -R a+rX "$dev" "$tests"
if [ -f "$dev/xctest" ]; then chmod 755 "$dev/xctest"; fi
chmod 1777 "$tests/output"
chmod 666 "$tests/output/host.stdout.log" "$tests/output/host.stderr.log"
if [ "$engine" = podman ]; then chown -R 1000:1000 "$dev" "$tests"; fi
trap - EXIT
"#;

struct Stage {
    engine: ContainerEngine,
    tmp: PathBuf,
    copies: Vec<PathBuf>,
    work: PathBuf,
    staged: bool,
    device_lock: Option<File>,
}

impl Stage {
    fn new(ctx: &SimctlContext, udid: &str) -> Result<Self, String> {
        validate_safe_token("udid", udid)?;
        let lock_path = ctx.paths.state_dir.join(format!(".xctest-{udid}.lock"));
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("open test device lock `{}`: {e}", lock_path.display()))?;
        lock.lock()
            .map_err(|e| format!("lock test device `{udid}`: {e}"))?;
        let layout = crate::store::device_layout(&ctx.paths, udid);
        let work = ctx.paths.state_dir.join(format!(
            "xctest-{udid}-{}",
            crate::store::generate_uuid_v4_upper()?
        ));
        fs::create_dir(&work).map_err(|e| format!("create test staging directory: {e}"))?;
        Ok(Self {
            engine: ctx.engine,
            tmp: layout.data_dir.join("tmp"),
            copies: Vec::new(),
            work,
            staged: false,
            device_lock: Some(lock),
        })
    }

    fn copy(&mut self, src: &Path, dest: impl AsRef<Path>) {
        self.copies.push(src.to_path_buf());
        self.copies.push(dest.as_ref().to_path_buf());
    }

    fn shell(&self, script: &str, args: &[PathBuf]) -> Result<(), String> {
        let mut cmd = match self.engine {
            ContainerEngine::Podman => {
                let mut c = Command::new("podman");
                c.args(["unshare", "sh"]);
                c
            }
            ContainerEngine::Docker => Command::new("sh"),
        };
        let out = crate::session::bounded_output(
            cmd.args(["-c", script, "_"])
                .arg(&self.tmp)
                .arg(self.engine.as_str())
                .args(args),
            crate::session::STAGE_TIMEOUT,
        )
        .map_err(|e| format!("run test staging: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "test staging {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        Ok(())
    }

    fn install(&mut self, dev: &SimulatorDevtools) -> Result<(), String> {
        if !self.tmp.parent().is_some_and(Path::is_dir) {
            return Err(format!(
                "Missing booted simulator data for {}",
                self.tmp.display()
            ));
        }
        if let Some(runner) = &dev.runner {
            self.copy(runner, "xsim-devtools/xctest");
        }
        for fw in &dev.frameworks {
            self.copy(fw, format!("xsim-devtools/Frameworks/{}", basename(fw)?));
        }
        for lib in &dev.libraries {
            self.copy(lib, format!("xsim-devtools/usr/lib/{}", basename(lib)?));
        }
        self.shell(STAGE, &self.copies)?;
        self.staged = true;
        Ok(())
    }

    fn finish(
        &mut self,
        result: Result<(bool, String), RunFailure>,
    ) -> Result<(bool, String), RunFailure> {
        // Preserve the primary diagnosis and partial output even if cleanup also failed.
        match (result, self.cleanup()) {
            (result, Ok(())) => result,
            (Err(RunFailure(kind, raw)), Err(err)) => {
                Err(RunFailure(kind, format!("{raw}\ncleanup: {err}")))
            }
            (Ok((_, raw)), Err(err)) => Err(RunFailure(
                FailureKind::Artifact,
                format!("{raw}\ncleanup: {err}"),
            )),
        }
    }

    fn cleanup(&mut self) -> Result<(), String> {
        if std::mem::take(&mut self.staged) {
            self.shell(r#"rm -rf -- "$1/xsim-devtools" "$1/xsim-tests""#, &[])?;
        }
        self.device_lock = None;
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        drop(self.cleanup());
        drop(fs::remove_dir_all(&self.work));
    }
}

const UI_BRIDGE: &str = "XsimXCUITestBridge.dylib";

struct UiTarget {
    app: Option<PathBuf>,
    id: Option<String>,
}

fn ui_bridge(paths: &XsimPaths, udid: &str) -> Result<Option<PathBuf>, String> {
    let root = &paths.runtimes_dir;
    let devices = crate::store::load_device_set(paths)?;
    let runtimes = xsim_runtime::discover_prepared_runtimes(root)?;
    let device = devices.devices.iter().find(|d| d.udid == udid);
    let prepared = device.and_then(|d| crate::execute::find_device_runtime(&runtimes, d));
    let dir = match (prepared, device, runtimes.as_slice()) {
        (Some(runtime), _, _) | (None, None, [runtime]) => &runtime.prepared_dir,
        _ => root,
    };
    let path = dir.join("bridges").join(UI_BRIDGE);
    Ok(path.is_file().then_some(path))
}

fn stage_ui(
    cmd: &mut Command,
    stage: &mut Stage,
    target: &XctestTargetPlan,
) -> Result<Option<UiTarget>, String> {
    if target.framework != TestFramework::Xcuitest {
        return Ok(None);
    }
    let mut ui = UiTarget {
        app: None,
        id: target.env_vars.get("XSIM_UI_TARGET_BUNDLE_ID").cloned(),
    };
    if let Some(app) = &target.ui_target_app_path {
        let dest = format!("xsim-tests/{}", basename(app)?);
        ui.id = Some(bundle_info(app, "CFBundleIdentifier")?);
        ui.app = Some(Path::new(GUEST_TMP).join(&dest));
        stage.copy(app, dest);
    }
    if let Some(id) = &ui.id {
        cmd.env("SIMCTL_CHILD_XSIM_UI_TARGET_BUNDLE_ID", id);
    }
    cmd.env("SIMCTL_CHILD_XSIM_XCUITEST_BRIDGE", "1").env(
        "SIMCTL_CHILD_XSIM_SERVE_SOCKET",
        "/Volumes/SystemRoot/run/xsim/serve.sock",
    );
    Ok(Some(ui))
}

fn inject_ui_bridge(cmd: &mut Command, stage: &mut Stage, bridge: &Path) {
    let dest = format!("xsim-devtools/usr/lib/{UI_BRIDGE}");
    stage.copy(bridge, &dest);
    let key = "SIMCTL_CHILD_DYLD_INSERT_LIBRARIES";
    let mut libs = format!("{GUEST_TMP}/{dest}");
    if let Some((_, Some(value))) = cmd.get_envs().find(|(k, _)| *k == key)
        && !value.is_empty()
    {
        libs.push(':');
        libs.push_str(&value.to_string_lossy());
    }
    cmd.env(key, libs);
}

fn hosted_command(
    cmd: &mut Command,
    stage: &mut Stage,
    target: &XctestTargetPlan,
    only: &[String],
    skip: &[String],
    ui: Option<&UiTarget>,
    installed_host: Option<&Path>,
) -> Result<String, String> {
    let host = &target.test_host_path;
    let bundle = &target.test_bundle_path;
    let guest_host = if let Some(path) = installed_host {
        path.display().to_string()
    } else {
        let dest = format!("xsim-tests/{}", basename(host)?);
        stage.copy(host, &dest);
        format!("{GUEST_TMP}/{dest}")
    };
    let binary = format!("{guest_host}/{}", bundle_info(host, "CFBundleExecutable")?);
    let guest_bundle = if let Ok(relative) = bundle.strip_prefix(host) {
        Path::new(&guest_host).join(relative)
    } else {
        let dest = format!("xsim-tests/{}", basename(bundle)?);
        stage.copy(bundle, &dest);
        Path::new(GUEST_TMP).join(dest)
    };
    let session = crate::store::generate_uuid_v4_upper()?;
    let config = stage.work.join("session.xctestconfiguration");
    xctest_configuration(&target.target_name, &guest_bundle, only, skip, &session, ui)?
        .to_file_binary(&config)
        .map_err(|e| format!("write XCTest configuration: {e}"))?;
    let dest = "xsim-tests/session.xctestconfiguration";
    stage.copy(&config, dest);
    if installed_host.is_none() {
        cmd.arg(&binary);
    }
    // Leave XCTestSessionIdentifier unset in env so XCTestDriver loads
    // XCTestConfigurationFilePath directly with reportResultsToIDE = false instead
    // of requiring an IDE testmanagerd XPC session.
    cmd.args(&target.command_line_args)
        .env(
            "SIMCTL_CHILD_XCTestConfigurationFilePath",
            format!("{GUEST_TMP}/{dest}"),
        )
        .env("SIMCTL_CHILD_IDEInjectionDisableCheckForMainThread", "YES")
        .env("SIMCTL_CHILD_XCInjectBundleInto", binary)
        .env(
            "SIMCTL_CHILD_DYLD_INSERT_LIBRARIES",
            format!("{GUEST_TMP}/xsim-devtools/usr/lib/libXCTestBundleInject.dylib"),
        );
    Ok(guest_host)
}

fn standalone_swift(target: &XctestTargetPlan) -> Result<bool, String> {
    let host = &target.test_host_path;
    if target.framework != TestFramework::SwiftTesting
        || !host.is_file()
        || matches!(
            host.extension().and_then(|v| v.to_str()),
            Some("app" | "xctest")
        )
    {
        return Ok(false);
    }
    let mut header = [0; 16];
    File::open(host)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(|e| format!("read Swift test executable {}: {e}", host.display()))?;
    // Universal binaries are sliced by dyld. A thin 64-bit host must be MH_EXECUTE.
    Ok(matches!(
        header,
        [0xca, 0xfe, 0xba, 0xbe | 0xbf, ..]
            | [0xcf, 0xfa, 0xed, 0xfe, _, _, _, _, _, _, _, _, 2, 0, 0, 0]
    ))
}

fn swift_args(cmd: &mut Command, output: &Path, target: &XctestTargetPlan, ident: &str) {
    cmd.arg("--event-stream-output-path")
        .arg(output.join("events.jsonl"))
        .args(["--event-stream-version", "0"]);
    let prefix = format!("{}/", target.target_name);
    if ident != target.target_name && ident != format!("{prefix}AllTests/run") {
        cmd.args(["--filter", ident.strip_prefix(&prefix).unwrap_or(ident)]);
    }
    for skip in &target.skip_identifiers {
        cmd.args(["--skip", skip.strip_prefix(&prefix).unwrap_or(skip)]);
    }
}

#[derive(Clone, Copy)]
struct Selection<'a> {
    first: &'a str,
    additional: &'a [TestCaseSpec],
}

impl Selection<'_> {
    fn identifiers(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.first).chain(self.additional.iter().map(|s| s.identifier.as_str()))
    }

    fn selectors(&self, target: &str) -> Vec<String> {
        let prefix = format!("{target}/");
        self.identifiers()
            .filter(|&id| id != target && id != format!("{prefix}AllTests/run"))
            .map(|id| xctest_selector(&prefix, id))
            .collect()
    }
}

fn guest_command(
    cmd: &mut Command,
    stage: &mut Stage,
    target: &XctestTargetPlan,
    selection: Selection<'_>,
    standalone: bool,
) -> Result<(), String> {
    let bundle = &target.test_bundle_path;
    let host = &target.test_host_path;
    if !standalone && (!bundle.is_dir() || bundle.extension().is_none_or(|v| v != "xctest")) {
        return Err(format!("Missing .xctest bundle {}", bundle.display()));
    }
    let prefix = format!("{}/", target.target_name);
    let filter = |id: &str| xctest_selector(&prefix, id);
    let only = selection.selectors(&target.target_name);
    let skip: Vec<_> = target.skip_identifiers.iter().map(|s| filter(s)).collect();
    let hosted = host.extension().is_some_and(|v| v == "app");
    let ui = stage_ui(cmd, stage, target)?;
    let guest_host = if standalone {
        let staged = stage.work.join("swift-runner");
        fs::copy(host, &staged)
            .and_then(|_| fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)))
            .map_err(|e| format!("stage Swift executable: {e}"))?;
        let dest = format!("xsim-tests/{}", basename(host)?);
        stage.copy(&staged, &dest);
        let binary = format!("{GUEST_TMP}/{dest}");
        cmd.arg(&binary).args(&target.command_line_args);
        binary
    } else if hosted {
        hosted_command(cmd, stage, target, &only, &skip, ui.as_ref(), None)?
    } else {
        let runner = format!("{GUEST_TMP}/xsim-devtools/xctest");
        cmd.arg(&runner).args(&target.command_line_args);
        if target.framework != TestFramework::SwiftTesting {
            if !only.is_empty() {
                cmd.arg("-XCTest").arg(only.join(","));
            }
            if !skip.is_empty() {
                cmd.arg("-XCTestSkip").arg(skip.join(","));
            }
        }
        runner
    };
    if target.framework == TestFramework::SwiftTesting {
        swift_args(
            cmd,
            &Path::new(GUEST_TMP).join("xsim-tests/output"),
            target,
            selection.first,
        );
    }
    if !hosted && !standalone {
        let dest = format!("xsim-tests/{}", basename(bundle)?);
        stage.copy(bundle, &dest);
        cmd.arg(format!("{GUEST_TMP}/{dest}"));
    }
    guest_environment(cmd, target, &guest_host);
    Ok(())
}

fn xctest_selector(prefix: &str, ident: &str) -> String {
    if let Some(rest) = ident.strip_prefix(prefix)
        && (rest.contains('/') || !rest.starts_with("test"))
    {
        return rest.to_owned();
    }
    ident.to_owned()
}

fn guest_environment(cmd: &mut Command, target: &XctestTargetPlan, guest_host: &str) {
    let mut env = target.env_vars.clone();
    for value in env.values_mut() {
        *value = value
            .replace("__TESTHOST__", guest_host)
            .replace("__TESTROOT__", &format!("{GUEST_TMP}/xsim-tests"));
    }
    for (key, dir) in [
        ("DYLD_FRAMEWORK_PATH", "Frameworks"),
        ("DYLD_LIBRARY_PATH", "usr/lib"),
    ] {
        let mut path = format!("{GUEST_TMP}/xsim-devtools/{dir}");
        if dir == "Frameworks" && target.test_host_path.join("Frameworks").is_dir() {
            path = format!("{guest_host}/Frameworks:{path}");
        }
        if let Some(extra) = env.get(key).filter(|v| !v.is_empty()) {
            path.push(':');
            path.push_str(extra);
        }
        env.insert(key.to_owned(), path);
    }
    for (k, v) in env {
        let key = format!("SIMCTL_CHILD_{k}");
        if !cmd.get_envs().any(|(n, _)| n == key.as_str()) {
            cmd.env(key, v);
        }
    }
}

struct LiveRun<'a> {
    ctx: &'a SimctlContext,
    options: &'a RunOptions,
    command_timeout: Option<Duration>,
    recovery: Option<Mutex<BTreeSet<String>>>,
    plan: &'a XctestRunPlan,
    stub: Option<&'a Path>,
    sdk: Option<&'a Path>,
    profiles: Option<PathBuf>,
}

fn stub_command(
    cmd: &mut Command,
    target: &XctestTargetPlan,
    selection: Selection<'_>,
    output: &Path,
    root: &Path,
) {
    cmd.arg(&target.test_host_path)
        .args(&target.command_line_args);
    for (k, v) in &target.env_vars {
        let value = v
            .replace("__TESTROOT__", &root.to_string_lossy())
            .replace("__TESTHOST__", &target.test_host_path.to_string_lossy());
        cmd.env(format!("SIMCTL_CHILD_{k}"), value);
    }
    if target.framework == TestFramework::SwiftTesting {
        swift_args(cmd, output, target, selection.first);
    } else {
        for ident in selection.identifiers() {
            cmd.arg(format!("--only-testing:{ident}"));
        }
    }
}

fn append_file_text(raw: &mut String, path: &Path) -> Result<(), String> {
    if path.is_file() && !path.is_symlink() {
        let text =
            fs::read_to_string(path).map_err(|e| format!("read `{}`: {e}", path.display()))?;
        if !text.is_empty() {
            if !raw.is_empty() && !raw.ends_with('\n') {
                raw.push('\n');
            }
            raw.push_str(&text);
        }
    }
    Ok(())
}

fn collect_output(
    out: &std::process::Output,
    output: &Path,
    profiles: Option<&Path>,
) -> Result<(bool, String), String> {
    let mut raw = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    append_file_text(&mut raw, &output.join("host.stdout.log"))?;
    append_file_text(&mut raw, &output.join("host.stderr.log"))?;
    let events = output.join("events.jsonl");
    if events.is_file() && !events.is_symlink() {
        // Console display names need not equal ABI identifiers. The event file
        // is authoritative for Swift, while mixed XCTest cases remain visible.
        raw = raw
            .lines()
            .filter(|s| !s.trim_start().starts_with(['✔', '✘', '◇']))
            .collect::<Vec<_>>()
            .join("\n");
        raw.push('\n');
        raw.push_str(&fs::read_to_string(&events).map_err(|e| format!("read Swift events: {e}"))?);
    }
    copy_profraw_files(output, profiles).map_err(|err| format!("{raw}\n{err}"))?;
    if !out.status.success() {
        write!(raw, "\ntest runner {}", out.status).ok();
    }
    Ok((out.status.success(), raw))
}

fn copy_profraw_files(output: &Path, profiles: Option<&Path>) -> Result<(), String> {
    let Some(dest) = profiles else {
        return Ok(());
    };
    for item in fs::read_dir(output).map_err(|e| e.to_string())? {
        let path = item.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|e| e == "profraw") && !path.is_symlink() {
            let name = format!("{}.profraw", crate::store::generate_uuid_v4_upper()?);
            fs::copy(path, dest.join(name)).map_err(|e| format!("copy profile: {e}"))?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    DeviceLoss,
    GuestUnresponsive,
    RunnerTimeout,
    Config,
    Staging,
    Test,
    Artifact,
}

#[derive(Debug)]
struct RunFailure(FailureKind, String);

impl From<String> for RunFailure {
    fn from(message: String) -> Self {
        Self(FailureKind::Config, message)
    }
}

impl From<crate::session::WatchdogFailure> for RunFailure {
    fn from(error: crate::session::WatchdogFailure) -> Self {
        use crate::session::WatchdogKind;
        let kind = match error.kind {
            WatchdogKind::Configuration => FailureKind::Config,
            WatchdogKind::Lost => FailureKind::DeviceLoss,
            WatchdogKind::Unresponsive => FailureKind::GuestUnresponsive,
        };
        Self(kind, error.message)
    }
}

fn staging(message: String) -> RunFailure {
    RunFailure(FailureKind::Staging, message)
}

impl LiveRun<'_> {
    fn output(&self, cmd: &mut Command, udid: &str) -> Result<std::process::Output, RunFailure> {
        self.output_with_timeout(cmd, udid, self.command_timeout)
    }

    fn output_with_timeout(
        &self,
        cmd: &mut Command,
        udid: &str,
        limit: Option<Duration>,
    ) -> Result<std::process::Output, RunFailure> {
        let Some(limit) = limit else {
            return cmd.output().map_err(|e| format!("run command: {e}").into());
        };
        let start = std::time::Instant::now();
        let remaining = || limit.saturating_sub(start.elapsed());
        let interval = || self.options.watchdog_timeout.min(remaining());
        // Only the watchdog can report device loss. Never classify runner-supplied text.
        let kind = Mutex::new(FailureKind::Config);
        xsim_runtime::supervisor::monitored_output_with_interval(cmd, interval, || {
            let budget = interval();
            let failure = if budget.is_zero() {
                RunFailure(
                    FailureKind::RunnerTimeout,
                    format!("runner on {udid} timed out"),
                )
            } else if self.options.replace_dead {
                match crate::session::watchdog(&self.ctx.paths, udid, budget) {
                    Ok(()) => return Ok(()),
                    Err(e) => e.into(),
                }
            } else {
                return Ok(());
            };
            *kind.lock().map_err(|e| e.to_string())? = failure.0;
            Err(failure.1)
        })
        .map_err(|msg| RunFailure(kind.into_inner().unwrap_or(FailureKind::Config), msg))
    }

    fn simctl(&self) -> Result<Command, String> {
        let exe = if let Some(bin) = self.stub {
            bin.to_path_buf()
        } else {
            std::env::current_exe().map_err(|e| format!("resolve xsim binary: {e}"))?
        };
        let mut cmd = Command::new(exe);
        if self.stub.is_none() {
            cmd.args(["--engine", self.ctx.engine.as_str()]);
        }
        cmd.arg("simctl")
            .env("XSIM_ENGINE", self.ctx.engine.as_str())
            .env("XSIM_STATE_DIR", &self.ctx.paths.state_dir)
            .env("XSIM_RUNTIMES_DIR", &self.ctx.paths.runtimes_dir)
            .env("XSIM_APPLE_STORE", &self.ctx.paths.apple_store);
        Ok(cmd)
    }

    fn install_app(&self, app: &Path, udid: &str, label: &str) -> Result<(), RunFailure> {
        let out = self.output(self.simctl()?.args(["install", udid]).arg(app), udid)?;
        if !out.status.success() {
            return Err(staging(format!(
                "{label} install failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        Ok(())
    }

    fn resolve_installed_darwin_app(
        &self,
        udid: &str,
        bundle_id: &str,
    ) -> Result<PathBuf, RunFailure> {
        let out = self.output(
            self.simctl()?
                .args(["get_app_container", udid, bundle_id, "app"]),
            udid,
        )?;
        if !out.status.success() {
            return Err(staging(format!(
                "get_app_container {bundle_id} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if raw.starts_with("/Volumes/SystemRoot/") {
            return Ok(PathBuf::from(raw));
        }
        let data_dir = crate::store::device_layout(&self.ctx.paths, udid).data_dir;
        let path = PathBuf::from(&raw);
        let rel = path
            .strip_prefix(&data_dir)
            .or_else(|_| {
                let canon_data = fs::canonicalize(&data_dir).unwrap_or(data_dir);
                path.strip_prefix(&canon_data)
            })
            .map_err(|_| format!("app container `{raw}` outside device data dir"))?;
        Ok(PathBuf::from("/Volumes/SystemRoot/var/lib/xsim/session/device/data").join(rel))
    }

    fn container_path(darwin_path: &Path) -> String {
        let s = darwin_path.to_string_lossy();
        s.strip_prefix("/Volumes/SystemRoot")
            .unwrap_or(&s)
            .to_owned()
    }

    fn wait_hosted_app(
        &self,
        udid: &str,
        bundle_id: &str,
        installed_app: &Path,
        mode: &str,
        timeout: Option<Duration>,
    ) -> Result<Option<String>, RunFailure> {
        let Ok(Some(record)) = crate::store::load_session_record(&self.ctx.paths, udid) else {
            return Ok(None);
        };
        let Ok(engine) = ContainerEngine::parse_name(&record.engine) else {
            return Ok(None);
        };
        let grace = HOSTED_WAIT_OUTER_GRACE;
        #[cfg(test)]
        let grace = self.options.hosted_grace.unwrap_or(grace);
        let needle = Self::container_path(installed_app);
        let out_dir = format!(
            "{}/xsim-tests/output",
            GUEST_TMP
                .strip_prefix("/Volumes/SystemRoot")
                .unwrap_or(GUEST_TMP)
        );
        let out = self.output_with_timeout(
            Command::new(engine.binary_name()).args([
                "exec",
                &record.container_name,
                "python3",
                "-I",
                "-c",
                HOSTED_WAIT_SCRIPT,
                mode,
                &needle,
                &timeout.map_or_else(|| "inf".to_owned(), |d| d.as_secs().to_string()),
                &format!("{out_dir}/host.stdout.log"),
                &format!("{out_dir}/host.stderr.log"),
            ]),
            udid,
            hosted_wait_limit(timeout, grace),
        );
        let mut diagnosis = match out {
            Ok(out) if mode == "exit" && out.status.code() == Some(124) => String::new(),
            Err(RunFailure(FailureKind::RunnerTimeout, message)) => {
                format!("hosted wait watchdog: {message}\n")
            }
            Err(err) => return Err(err),
            Ok(_) => return Ok(None),
        };
        // A failed termination must not skip collection of the staged output.
        let terminate = self.simctl().map_err(RunFailure::from).and_then(|mut cmd| {
            self.output_with_timeout(
                cmd.args(["terminate", udid, bundle_id]),
                udid,
                self.command_timeout.or(timeout),
            )
        });
        match terminate {
            Err(RunFailure(_, err)) => writeln!(diagnosis, "terminate: {err}").ok(),
            Ok(out) if !out.status.success() => writeln!(
                diagnosis,
                "terminate {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
            .ok(),
            Ok(_) => None,
        };
        Ok(Some(diagnosis))
    }

    fn launch_and_collect_hosted_app(
        &self,
        cmd: &mut Command,
        udid: &str,
        bundle_id: &str,
        installed_app: &Path,
        output: &Path,
    ) -> Result<(bool, String), RunFailure> {
        drop(self.output(self.simctl()?.args(["terminate", udid, bundle_id]), udid));
        let mut timeout = self.wait_hosted_app(
            udid,
            bundle_id,
            installed_app,
            "gone",
            Some(Duration::from_secs(2)),
        )?;
        let mut raw = String::new();
        let mut launched = false;
        if timeout.is_none() {
            let out = self.output(cmd, udid)?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            raw = format!("{stdout}\n{stderr}\n");
            launched = out.status.success();
            if launched {
                timeout = self.wait_hosted_app(
                    udid,
                    bundle_id,
                    installed_app,
                    "exit",
                    self.command_timeout,
                )?;
            } else {
                writeln!(
                    raw,
                    "launch `{bundle_id}` failed ({}): {} {}",
                    out.status,
                    stdout.trim(),
                    stderr.trim()
                )
                .ok();
            }
        }
        let mut errors = Vec::new();
        for name in ["host.stdout.log", "host.stderr.log", "events.jsonl"] {
            if let Err(err) = append_file_text(&mut raw, &output.join(name)) {
                errors.push(err);
            }
        }
        if let Err(err) = copy_profraw_files(output, self.profiles.as_deref()) {
            errors.push(err);
        }
        for err in &errors {
            writeln!(raw, "\n{err}").ok();
        }
        if let Some(diagnosis) = timeout {
            writeln!(raw, "\n{diagnosis}hosted test app `{bundle_id}` timed out").ok();
            return Err(RunFailure(FailureKind::RunnerTimeout, raw));
        }
        if !errors.is_empty() {
            return Err(RunFailure(FailureKind::Artifact, raw));
        }
        Ok((launched, raw))
    }

    fn invoke_hosted_app(
        &self,
        shard: &TestShardPlan,
        selection: Selection<'_>,
        target: &XctestTargetPlan,
        bundle_id: &str,
        stage: &mut Stage,
    ) -> Result<(bool, String), RunFailure> {
        let udid = &shard.device_udid;
        self.install_app(&target.test_host_path, udid, "hosted test app")?;
        let installed_app = self.resolve_installed_darwin_app(udid, bundle_id)?;
        if let Some(record) = crate::store::load_session_record(&self.ctx.paths, udid)? {
            stage.engine =
                ContainerEngine::parse_name(&record.engine).map_err(|e| e.to_string())?;
        }
        let dev = discover_simulator_devtools(self.ctx, self.sdk, false)?;
        let mut cmd = self.simctl()?;
        cmd.args(["launch", udid, bundle_id])
            .env(
                "SIMCTL_CHILD_XSIM_SHARD_INDEX",
                shard.shard_index.to_string(),
            )
            .env("SIMCTL_CHILD_XSIM_SHARD_TEST_ID", selection.first);
        let prefix = format!("{}/", target.target_name);
        let only = selection.selectors(&target.target_name);
        let skip: Vec<_> = target
            .skip_identifiers
            .iter()
            .map(|s| xctest_selector(&prefix, s))
            .collect();
        let guest_host = hosted_command(
            &mut cmd,
            stage,
            target,
            &only,
            &skip,
            None,
            Some(&installed_app),
        )?;
        cmd.env(
            "SIMCTL_CHILD_XSIM_SPAWN_STDOUT_PATH",
            format!("{GUEST_TMP}/xsim-tests/output/host.stdout.log"),
        )
        .env(
            "SIMCTL_CHILD_XSIM_SPAWN_STDERR_PATH",
            format!("{GUEST_TMP}/xsim-tests/output/host.stderr.log"),
        );
        if self.profiles.is_some() {
            cmd.env(
                "SIMCTL_CHILD_LLVM_PROFILE_FILE",
                format!("{GUEST_TMP}/xsim-tests/output/test-%p-%m.profraw"),
            );
        }
        guest_environment(&mut cmd, target, &guest_host);
        stage.install(&dev).map_err(staging)?;
        let output = stage.tmp.join("xsim-tests/output");
        let result =
            self.launch_and_collect_hosted_app(&mut cmd, udid, bundle_id, &installed_app, &output);
        stage.finish(result)
    }

    fn hosted_bundle_id(stub: bool, target: &XctestTargetPlan) -> Result<Option<String>, String> {
        if stub
            || target.framework == TestFramework::Xcuitest
            || standalone_swift(target)?
            || target.test_host_path.extension().is_none_or(|v| v != "app")
        {
            return Ok(None);
        }
        Ok(optional_bundle_info(
            &target.test_host_path,
            "CFBundleIdentifier",
        ))
    }

    fn invoke(
        &self,
        shard: &TestShardPlan,
        case: &TestCaseSpec,
        additional: &[TestCaseSpec],
    ) -> Result<(bool, String), RunFailure> {
        let selection = Selection {
            first: &case.identifier,
            additional,
        };
        let target = self
            .plan
            .targets
            .iter()
            .find(|t| t.target_name == case.target)
            .ok_or_else(|| format!("missing target {}", case.target))?;
        let udid = &shard.device_udid;
        let mut stage = Stage::new(self.ctx, udid).map_err(staging)?;
        let stub = self.stub.is_some()
            && (self.sdk.is_none() || !stage.tmp.parent().is_some_and(Path::is_dir));
        if let Some(bundle_id) = Self::hosted_bundle_id(stub, target)? {
            return self.invoke_hosted_app(shard, selection, target, &bundle_id, &mut stage);
        }
        let mut cmd = self.simctl()?;
        cmd.args(["spawn", udid])
            .env(
                "SIMCTL_CHILD_XSIM_SHARD_INDEX",
                shard.shard_index.to_string(),
            )
            .env("SIMCTL_CHILD_XSIM_SHARD_TEST_ID", selection.first);
        // A caller-supplied runner can also be used without device state for offline replay.
        let output = if stub {
            stub_command(
                &mut cmd,
                target,
                selection,
                &stage.work,
                &self.plan.test_root,
            );
            stage.work.clone()
        } else {
            let standalone = standalone_swift(target)?;
            let dev = discover_simulator_devtools(self.ctx, self.sdk, standalone)?;
            if let Some(record) = crate::store::load_session_record(&self.ctx.paths, udid)? {
                stage.engine =
                    ContainerEngine::parse_name(&record.engine).map_err(|e| e.to_string())?;
            }
            guest_command(&mut cmd, &mut stage, target, selection, standalone)?;
            if target.framework == TestFramework::Xcuitest
                && let Some(path) = ui_bridge(&self.ctx.paths, udid)?
            {
                inject_ui_bridge(&mut cmd, &mut stage, &path);
            }
            stage.install(&dev).map_err(staging)?;
            stage.tmp.join("xsim-tests/output")
        };
        if target.framework == TestFramework::Xcuitest
            && let Some(app) = target.ui_target_app_path.as_deref().filter(|p| p.is_dir())
        {
            self.install_app(app, udid, "UI target")?;
        }
        if self.profiles.is_some() {
            let guest = Path::new(GUEST_TMP).join("xsim-tests/output");
            let dir = if stub {
                output.as_path()
            } else {
                guest.as_path()
            };
            cmd.env(
                "SIMCTL_CHILD_LLVM_PROFILE_FILE",
                dir.join("test-%p-%m.profraw"),
            );
        }
        stage.finish(self.run_and_collect(&mut cmd, udid, &output))
    }

    fn run_and_collect(
        &self,
        cmd: &mut Command,
        udid: &str,
        output: &Path,
    ) -> Result<(bool, String), RunFailure> {
        let out = self.output(cmd, udid)?;
        let result = collect_output(&out, output, self.profiles.as_deref())
            .map_err(|e| RunFailure(FailureKind::Artifact, e))?;
        match out.status.code() {
            None => Err(RunFailure(FailureKind::GuestUnresponsive, result.1)),
            Some(124) => Err(RunFailure(FailureKind::RunnerTimeout, result.1)),
            Some(_) => Ok(result),
        }
    }

    fn coverage(&self, lcov: Option<&Path>) -> Result<Option<CoverageSummary>, String> {
        let Some(dir) = &self.profiles else {
            return Ok(None);
        };
        let mut files = Vec::new();
        for item in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let path = item.map_err(|e| e.to_string())?.path();
            if path.extension().is_some_and(|e| e == "profraw") {
                files.push(path);
            }
        }
        if files.is_empty() {
            return Ok(None);
        }
        let mut bins = Vec::new();
        for t in &self.plan.targets {
            if t.test_host_path.is_file() {
                bins.push(t.test_host_path.clone());
            }
            for path in [&t.test_host_path, &t.test_bundle_path] {
                if path.is_dir()
                    && let Ok(name) = bundle_info(path, "CFBundleExecutable")
                {
                    bins.push(path.join(name));
                }
            }
        }
        let profile = merge_profraw_to_profdata(&files, &dir.join("merged.profdata"))?;
        export_profdata_to_lcov(&profile, &bins, lcov).map(Some)
    }

    fn execute(
        &self,
        shards: &[TestShardPlan],
        run_id: &str,
        lcov: Option<&Path>,
        leases: Vec<ShardLeaseHandle>,
    ) -> Result<(TestRunSummary, String), String> {
        let start = now_unix_ms();
        if let Some(dir) = &self.profiles {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let mut diagnostics = String::new();
        let mut replacements = Vec::new();
        let mut cases = std::thread::scope(|scope| {
            let jobs: Vec<_> = shards
                .iter()
                .zip(leases)
                .map(|(s, lease)| {
                    scope.spawn(move || {
                        ShardWorker {
                            run: self,
                            shard: s.clone(),
                            lease: Some(lease),
                            run_id,
                            result: ShardResult::default(),
                        }
                        .work()
                    })
                })
                .collect();
            let mut results = Vec::new();
            for job in jobs {
                let result = job
                    .join()
                    .map_err(|_| "test shard worker failed".to_owned())??;
                results.extend(result.cases);
                diagnostics.push_str(&result.diagnostics);
                replacements.extend(result.replacements);
            }
            Ok::<_, String>(results)
        })?;
        if cases.is_empty() {
            let target = self.plan.targets.first().ok_or("missing test target")?;
            let shard = shards.first().ok_or("missing test shard")?;
            cases.push(synthetic_failure(
                shard,
                &target.target_name,
                target.framework,
                "__zero_events__",
                ZERO_EVENTS,
            ));
        }
        let coverage = match self.coverage(lcov) {
            Ok(summary) => summary,
            Err(err) => {
                let shard = shards.first().ok_or("missing test shard")?;
                cases.push(synthetic_failure(
                    shard,
                    "Coverage",
                    TestFramework::Xctest,
                    "__coverage_error__",
                    &err,
                ));
                None
            }
        };
        let mut summary = build_run_summary(run_id, start, now_unix_ms(), cases, coverage);
        summary.duration_ms = summary.finished_at_epoch_ms.saturating_sub(start);
        summary.device_replacements = replacements;
        Ok((summary, diagnostics))
    }
}

#[derive(Default)]
struct ShardResult {
    cases: Vec<TestCaseOutcome>,
    replacements: Vec<DeviceReplacement>,
    diagnostics: String,
}

struct ShardWorker<'a> {
    run: &'a LiveRun<'a>,
    shard: TestShardPlan,
    lease: Option<ShardLeaseHandle>,
    run_id: &'a str,
    result: ShardResult,
}

fn cleanup_faulted_device(paths: &XsimPaths, udid: &str) {
    if let Ok(Some(record)) = crate::store::load_session_record(paths, udid)
        && record.udid == udid
    {
        drop(crate::session::shutdown_device(paths, &record));
    }
    let supervisor = FleetSupervisor::new(&paths.state_dir, HostAdmissionPolicy::default());
    drop(supervisor.release_session_lease(udid, LeaseOwnerKind::Simctl));
}

// Batch only concrete XCTest methods. Suite filters, parameterized tests and
// repeated selectors must retain their separate invocations.
fn method_selector(spec: &TestCaseSpec) -> Option<String> {
    if spec.framework != TestFramework::Xctest {
        return None;
    }
    let id = xctest_selector(&format!("{}/", spec.target), &spec.identifier);
    let (suite, method) = id.split_once('/')?;
    let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_');
    (plain(suite) && plain(method) && method.starts_with("test")).then_some(id)
}

fn batch_len(first: &TestCaseSpec, rest: &[TestCaseSpec]) -> usize {
    // The logic runner receives one comma-delimited argument. Leave room
    // below Linux's per-argument limit even for large generated test plans.
    const MAX_FILTER_BYTES: usize = 64 * 1024;
    let Some(id) = method_selector(first) else {
        return 0;
    };
    let mut bytes = first.identifier.len();
    let mut seen = BTreeSet::from([id]);
    rest.iter()
        .take_while(|case| {
            bytes = bytes.saturating_add(case.identifier.len() + 1);
            bytes <= MAX_FILTER_BYTES
                && case.target == first.target
                && method_selector(case).is_some_and(|id| seen.insert(id))
        })
        .count()
}

impl ShardWorker<'_> {
    fn work(mut self) -> Result<ShardResult, String> {
        let cases = std::mem::take(&mut self.shard.cases);
        let mut pending = cases.as_slice();
        while let Some((spec, rest)) = pending.split_first() {
            pending = rest;
            if self.lease.is_none() {
                self.result.cases.push(runner_failure(
                    &self.shard,
                    spec,
                    "__runner_error__",
                    "no healthy replacement available",
                ));
                continue;
            }
            // A command deadline or watchdog belongs to one selector.
            let count = if self.run.command_timeout.is_some() || self.run.recovery.is_some() {
                0
            } else {
                batch_len(spec, rest)
            };
            let (additional, remaining) = rest.split_at(count);
            pending = remaining;
            let items = self.attempt(spec, additional, 1)?;
            if additional.is_empty() {
                self.record(spec, items)?;
            } else {
                self.record_batch(spec, additional, items)?;
            }
        }
        Ok(self.result)
    }

    fn record_batch(
        &mut self,
        first: &TestCaseSpec,
        additional: &[TestCaseSpec],
        items: Vec<TestCaseOutcome>,
    ) -> Result<(), String> {
        let mut by_method = BTreeMap::<String, Vec<TestCaseOutcome>>::new();
        for item in items {
            let key = item
                .identifier
                .strip_prefix(&format!("{}.", first.target))
                .unwrap_or(&item.identifier);
            by_method.entry(key.to_owned()).or_default().push(item);
        }
        // XCTest may execute in a different order. Only terminal events count:
        // isolate absent selectors after a crash or a partial filter match.
        for spec in std::iter::once(first).chain(additional) {
            let key = xctest_selector(&format!("{}/", spec.target), &spec.identifier);
            let outcomes = match by_method.remove(&key) {
                Some(found) => found,
                None => self.attempt(spec, &[], 1)?,
            };
            self.record(spec, outcomes)?;
        }
        for other in by_method.into_values() {
            self.record(first, other)?;
        }
        Ok(())
    }

    fn record(&mut self, spec: &TestCaseSpec, items: Vec<TestCaseOutcome>) -> Result<(), String> {
        for mut item in items {
            if item.status == TestStatus::Failed && !item.name.starts_with("__") {
                self.retry(spec, &mut item)?;
            }
            self.result.cases.push(item);
        }
        Ok(())
    }

    fn retry(&mut self, spec: &TestCaseSpec, item: &mut TestCaseOutcome) -> Result<(), String> {
        let mut retry = spec.clone();
        retry.identifier.clone_from(&item.identifier);
        for _ in 0..self.run.options.retries {
            if self.lease.is_none() {
                break;
            }
            let results = self.attempt(&retry, &[], item.attempts + 1)?;
            let mut matching = None;
            for result in results {
                if result.identifier == item.identifier && matching.is_none() {
                    matching = Some(result);
                } else if result.status == TestStatus::Failed {
                    self.result.cases.push(result);
                }
            }
            let Some(mut next) = matching else {
                item.attempts += 1;
                break;
            };
            next.artifacts
                .splice(..0, std::mem::take(&mut item.artifacts));
            next.duration_ms = next.duration_ms.saturating_add(item.duration_ms);
            if next.status == TestStatus::Skipped {
                item.attempts = next.attempts;
                item.artifacts = next.artifacts;
                break;
            }
            *item = next;
            if item.status == TestStatus::Passed {
                item.flaky = true;
                break;
            }
        }
        Ok(())
    }

    fn prepare(&self) -> Result<(), RunFailure> {
        let paths = &self.run.ctx.paths;
        let udid = &self.shard.device_udid;
        crate::session::thaw_test_device(paths, udid, self.run.options.watchdog_timeout)?;
        if self.run.recovery.is_some() {
            crate::session::watchdog(paths, udid, self.run.options.watchdog_timeout)?;
        }
        Ok(())
    }

    fn confirmed_loss(&self, kind: FailureKind) -> bool {
        self.run.recovery.is_some()
            && matches!(
                kind,
                FailureKind::DeviceLoss
                    | FailureKind::GuestUnresponsive
                    | FailureKind::RunnerTimeout
            )
            && crate::session::watchdog(
                &self.run.ctx.paths,
                &self.shard.device_udid,
                self.run.options.watchdog_timeout,
            )
            .is_err_and(|e| e.kind != crate::session::WatchdogKind::Configuration)
    }

    fn replace(&mut self, reason: &str) -> Result<bool, String> {
        let Some(used) = &self.run.recovery else {
            return Ok(false);
        };
        let paths = &self.run.ctx.paths;
        let pool = StandbyPool::new(FleetSupervisor::new(
            &paths.state_dir,
            HostAdmissionPolicy::default(),
        ));
        let failed_udid = self.shard.device_udid.clone();
        cleanup_faulted_device(paths, &failed_udid);
        pool.mark_faulted(&failed_udid)?;
        self.lease = None;
        let candidates = pool_candidates(paths, now_unix_ms())?;
        for udid in candidates {
            if !used.lock().map_err(|e| e.to_string())?.insert(udid.clone()) {
                continue;
            }
            let lease = acquire_single_lease(
                &paths.state_dir.join("fleet/leases"),
                &udid,
                self.run_id,
                self.shard.shard_index,
                60_000,
                "warm",
                now_unix_ms(),
            );
            let Ok(lease) = lease else {
                continue;
            };
            self.shard.device_udid.clone_from(&udid);
            self.lease = Some(lease);
            if let Err(err) = self.prepare() {
                writeln!(self.result.diagnostics, "standby {udid}: {}", err.1).ok();
                if self.confirmed_loss(err.0) {
                    cleanup_faulted_device(paths, &udid);
                    pool.mark_faulted(&udid)?;
                }
                self.lease = None;
                continue;
            }
            self.result.replacements.push(DeviceReplacement {
                failed_udid,
                replacement_udid: udid,
                reason: reason.to_owned(),
            });
            return Ok(true);
        }
        self.shard.device_udid = failed_udid;
        Ok(false)
    }

    fn attempt(
        &mut self,
        spec: &TestCaseSpec,
        additional: &[TestCaseSpec],
        mut number: usize,
    ) -> Result<Vec<TestCaseOutcome>, String> {
        let mut artifacts = Vec::new();
        let mut prepared = self.prepare();
        let mut completed = Vec::new();
        loop {
            let out = prepared.and_then(|()| self.run.invoke(&self.shard, spec, additional));
            let (success, raw, kind) = match out {
                Ok((ok, text)) => (ok, text, FailureKind::Test),
                Err(RunFailure(kind, text)) => (false, text, kind),
            };
            let mut log = LaunchLog::new(&raw);
            let mut parsed = if matches!(kind, FailureKind::Config | FailureKind::Staging) {
                Vec::new()
            } else {
                parse_mixed_test_events(&raw, &self.shard.device_udid, self.shard.shard_index)
            };
            if kind != FailureKind::Test {
                let mut failed = runner_failure(&self.shard, spec, "__runner_error__", &raw);
                self.capture(&mut failed, spec, number, &mut log);
                artifacts.append(&mut failed.artifacts);
                writeln!(self.result.diagnostics, "{}: {kind:?}: {raw}", spec.target).ok();
                if self.confirmed_loss(kind) && self.replace(&raw)? {
                    completed.extend(
                        parsed
                            .into_iter()
                            .filter(|item| item.status == TestStatus::Passed),
                    );
                    number += 1;
                    // replace already thawed and checked the new session.
                    prepared = Ok(());
                    continue;
                }
                failed.artifacts.clone_from(&artifacts);
                completed.push(failed);
            } else if parsed.is_empty() && additional.is_empty() {
                writeln!(self.result.diagnostics, "{}: {}", spec.target, raw.trim()).ok();
                parsed.push(runner_failure(
                    &self.shard,
                    spec,
                    "__zero_events__",
                    ZERO_EVENTS,
                ));
            } else if !success && !parsed.iter().any(|item| item.status == TestStatus::Failed) {
                parsed.push(runner_failure(
                    &self.shard,
                    spec,
                    "__runner_exit__",
                    raw.trim(),
                ));
            }
            for item in &mut parsed {
                item.target.clone_from(&spec.target);
                if item.framework == TestFramework::Xctest {
                    item.framework = spec.framework;
                }
                item.artifacts.clone_from(&artifacts);
                self.capture(item, spec, number, &mut log);
            }
            completed.retain(|prior| {
                !parsed
                    .iter()
                    .any(|item| prior.identifier == item.identifier)
            });
            completed.extend(parsed);
            return Ok(completed);
        }
    }

    fn capture(
        &mut self,
        item: &mut TestCaseOutcome,
        spec: &TestCaseSpec,
        number: usize,
        log: &mut LaunchLog<'_>,
    ) {
        item.attempts = number;
        if item.status == TestStatus::Failed
            && let Some(root) = &self.run.options.artifacts_dir
        {
            let id = if item.name.starts_with("__") {
                &spec.identifier
            } else {
                &item.identifier
            };
            let relative = artifact_dir(&item.target, id, item.shard_index, number);
            match capture_artifacts(&self.run.ctx.paths, &item.device_udid, root, &relative, log) {
                Ok(paths) => item.artifacts.extend(paths),
                Err(error) => {
                    writeln!(
                        self.result.diagnostics,
                        "Artifact capture failed for {id}: {error}"
                    )
                    .ok();
                }
            }
        }
    }
}

fn artifact_dir(target: &str, id: &str, shard: usize, attempt: usize) -> PathBuf {
    use sha2::{Digest as _, Sha256};
    let slug: String = id
        .chars()
        .take(100)
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let hash = Sha256::digest(format!("{target}/{id}/{shard}"));
    PathBuf::from(format!("{slug}-{:.12}", format!("{hash:x}"))).join(format!("attempt-{attempt}"))
}

fn append_log_tails(dir: &Path, log: &mut Vec<u8>) -> std::io::Result<()> {
    const TAIL: u64 = 16 * 1024;
    let Ok(files) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in files.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|s| s != "log") || !entry.file_type()?.is_file() {
            continue;
        }
        let Ok(mut file) = File::open(&path) else {
            continue;
        };
        writeln!(log, "\n--- {} ---", path.display())?;
        file.seek(SeekFrom::Start(file.metadata()?.len().saturating_sub(TAIL)))?;
        std::io::copy(&mut file.take(TAIL), log)?;
    }
    Ok(())
}

// The runner has exited, but device logs, screenshots and accessibility can
// still change. Share only identical runner logs within this invocation.
struct LaunchLog<'a> {
    raw: &'a str,
    previous: Option<(PathBuf, Vec<u8>)>,
}

impl<'a> LaunchLog<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            raw,
            previous: None,
        }
    }

    fn publish(&mut self, path: PathBuf, tail: Vec<u8>) -> std::io::Result<()> {
        if let Some((source, prior)) = &self.previous
            && *prior == tail
            && fs::hard_link(source, &path).is_ok()
        {
            return Ok(());
        }
        // Never truncate a log from a previous run: another case can still
        // link to it. Also handles filesystems without hard links.
        let temp = path.with_extension(format!("tmp-{}", std::process::id()));
        let mut file = File::create_new(&temp)?;
        let result = file
            .write_all(self.raw.as_bytes())
            .and_then(|()| file.write_all(&tail))
            .and_then(|()| fs::rename(&temp, &path));
        if let Err(error) = result {
            drop(fs::remove_file(temp));
            return Err(error);
        }
        self.previous = Some((path, tail));
        Ok(())
    }
}

fn capture_artifacts(
    paths: &XsimPaths,
    udid: &str,
    root: &Path,
    relative: &Path,
    launch: &mut LaunchLog<'_>,
) -> std::io::Result<Vec<PathBuf>> {
    let dir = root.join(relative);
    fs::create_dir_all(&dir)?;
    let layout = crate::store::device_layout(paths, udid);
    let mut log = Vec::new();
    append_log_tails(&layout.logs_dir, &mut log)?;
    append_log_tails(&layout.host_logs_dir, &mut log)?;
    let mut files = vec![relative.join("runner.log"), relative.join("a11y.json")];
    let get = |path, timeout| {
        let record =
            crate::store::load_session_record(paths, udid)?.ok_or("missing device session")?;
        crate::session::timed_get(record.socket_dir.join("serve.sock"), path, timeout)
    };
    let screenshot = match get("/screenshot.png", Duration::from_secs(2)) {
        Ok(png) => {
            files.push(relative.join("screenshot.png"));
            fs::write(dir.join("screenshot.png"), png)
        }
        Err(err) => writeln!(log, "\nscreenshot unavailable: {err}"),
    };
    // Keep the runner log even when the screenshot cannot be saved.
    launch.publish(dir.join("runner.log"), log)?;
    screenshot?;
    // A test that never used accessibility starts it with this snapshot.
    let snapshot = get("/a11y/snapshot", crate::session::A11Y_SNAPSHOT_TIMEOUT)
        .and_then(|bytes| {
            serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|e| e.to_string())
        })
        .unwrap_or_else(|error| serde_json::json!({"error":error}));
    fs::write(dir.join("a11y.json"), snapshot.to_string())?;
    Ok(files)
}

fn artifact_href(parent: &Path, file: &Path) -> std::io::Result<String> {
    let base = parent.canonicalize()?;
    let dest = file.canonicalize()?;
    let common = base
        .components()
        .zip(dest.components())
        .take_while(|(a, b)| a == b)
        .count();
    let mut rel = PathBuf::from(".");
    for _ in base.components().skip(common) {
        rel.push("..");
    }
    rel.extend(dest.components().skip(common));
    Ok(file_url(&rel).trim_start_matches("file://").to_owned())
}

fn write_html(opts: &RunOptions, summary: &TestRunSummary) -> Result<(), String> {
    let Some(path) = &opts.html_report else {
        return Ok(());
    };
    render_html(path, opts.artifacts_dir.as_deref(), summary)
        .map_err(|e| format!("write HTML report: {e}"))
}

fn render_html(path: &Path, root: Option<&Path>, s: &TestRunSummary) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut out = File::create(path)?;
    writeln!(
        out,
        r#"<!doctype html><html lang="en"><meta charset="utf-8"><title>XCTest report</title>
<style>body{{font:16px system-ui;max-width:68rem;margin:3rem auto;padding:0 1rem;color:#223}}
article{{border-top:1px solid #ccd;padding:1rem 0}}pre{{white-space:pre-wrap}}mark{{background:#ffe499;padding:.2rem}}
a{{margin-right:1em}}.failed{{color:#a12}}</style><h1>XCTest report</h1>
<p>Total {} · Passed {} · Failed {} · Flaky {} · Skipped {} · Duration {} ms · Device replacements {}</p>"#,
        s.total_count,
        s.passed_count,
        s.failed_count,
        s.flaky_count,
        s.skipped_count,
        s.duration_ms,
        s.device_replacements.len()
    )?;
    for r in &s.device_replacements {
        writeln!(
            out,
            "<p>{} → {} ({})</p>",
            escape_xml(&r.failed_udid),
            escape_xml(&r.replacement_udid),
            escape_xml(&r.reason)
        )?;
    }
    let mut groups = BTreeMap::<usize, Vec<&TestCaseOutcome>>::new();
    for case in &s.cases {
        groups.entry(case.shard_index).or_default().push(case);
    }
    for (idx, cases) in groups {
        let status = if cases.iter().any(|c| c.status == TestStatus::Failed) {
            "failed"
        } else if cases.iter().all(|c| c.status == TestStatus::Skipped) {
            "skipped"
        } else {
            "passed"
        };
        writeln!(out, "<h2>Shard {idx} · {status}</h2>")?;
        for case in cases {
            write_case_html(&mut out, parent, root, case)?;
        }
    }
    writeln!(out, "</html>")
}

fn write_case_html(
    out: &mut File,
    parent: &Path,
    root: Option<&Path>,
    case: &TestCaseOutcome,
) -> std::io::Result<()> {
    let badge = if case.flaky { "<mark>Flaky</mark>" } else { "" };
    writeln!(
        out,
        "<article><strong>{}</strong> · {:?} {badge} · {} attempts · {} ms · {}",
        escape_xml(&case.identifier),
        case.status,
        case.attempts,
        case.duration_ms,
        escape_xml(&case.device_udid)
    )?;
    if let Some(msg) = &case.failure_message {
        writeln!(out, "<pre class=failed>{}</pre>", escape_xml(msg))?;
    }
    if let Some(root) = root {
        for file in &case.artifacts {
            let href = artifact_href(parent, &root.join(file))?;
            writeln!(
                out,
                r#"<a href="{}">{}</a>"#,
                escape_xml(&href),
                escape_xml(&file.display().to_string())
            )?;
        }
    }
    writeln!(out, "</article>")?;
    Ok(())
}

fn runner_failure(
    shard: &TestShardPlan,
    case: &TestCaseSpec,
    name: &str,
    message: &str,
) -> TestCaseOutcome {
    synthetic_failure(shard, &case.target, case.framework, name, message)
}

fn synthetic_failure(
    shard: &TestShardPlan,
    target: &str,
    framework: TestFramework,
    name: &str,
    message: &str,
) -> TestCaseOutcome {
    TestCaseOutcome {
        identifier: format!("{target}/{name}"),
        target: target.to_owned(),
        suite: target.to_owned(),
        name: name.to_owned(),
        framework,
        status: TestStatus::Failed,
        duration_ms: 0,
        failure_message: Some(message.to_owned()),
        flaky: false,
        attempts: 1,
        artifacts: Vec::new(),
        failure_file: None,
        failure_line: None,
        device_udid: shard.device_udid.clone(),
        shard_index: shard.shard_index,
    }
}

fn live_report(
    result: Result<(TestRunSummary, String), String>,
    bundle: Option<&Path>,
    junit: Option<&Path>,
    options: &RunOptions,
    json: bool,
) -> SimctlOutcome {
    let (summary, diagnostics) = match result {
        Ok(summary) => summary,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if let Some(path) = bundle
        && let Err(err) = write_xcresult_bundle(path, &summary)
    {
        return SimctlOutcome::err(1, err);
    }
    if let Some(path) = junit
        && let Err(err) = write_junit_xml(path, &summary)
    {
        return SimctlOutcome::err(1, err);
    }
    if let Err(e) = write_html(options, &summary) {
        return SimctlOutcome::err(1, e);
    }
    let mut out = if json {
        json_outcome(&summary)
    } else {
        json_outcome(
            &serde_json::json!({"run_id":summary.run_id,"total":summary.total_count,"failed":summary.failed_count,"flaky_count":summary.flaky_count,"device_replacements":summary.device_replacements}),
        )
    };
    out.stderr.push_str(&diagnostics);
    if summary.failed_count > 0 {
        out.exit_code = 1;
        for case in summary
            .cases
            .iter()
            .filter(|c| c.status == TestStatus::Failed)
        {
            writeln!(
                out.stderr,
                "{}: {}",
                case.identifier,
                case.failure_message.as_deref().unwrap_or("test failed")
            )
            .ok();
        }
    }
    out
}

/// Parse an Apple `.xctestrun` XML or binary plist into [`XctestRunPlan`].
///
/// # Errors
/// Returns an error string when the file is unreadable, not a valid plist dictionary,
/// or defines zero test targets.
pub fn parse_xctestrun_plist(path: &Path) -> Result<XctestRunPlan, String> {
    read_plan(path, false)
}

fn read_plan(path: &Path, guest: bool) -> Result<XctestRunPlan, String> {
    let absolute = std::path::absolute(path).map_err(|e| format!("resolve xctestrun: {e}"))?;
    let test_root = absolute.parent().ok_or("missing test root")?.to_path_buf();
    if path.is_dir() && path.extension().is_some_and(|ext| ext == "xctest") {
        let name = basename(path)?.trim_end_matches(".xctest");
        let mut target = plist::Dictionary::new();
        target.insert(
            "TestBundlePath".to_owned(),
            absolute.display().to_string().into(),
        );
        let targets = vec![parse_target_dict(name, &target, &test_root)];
        return Ok(XctestRunPlan {
            format_version: 1,
            test_root,
            targets,
        });
    }
    let val = plist::Value::from_file(path)
        .map_err(|e| format!("read xctestrun {}: {e}", path.display()))?;
    let dict = val
        .as_dictionary()
        .ok_or_else(|| "xctestrun root must be a plist dictionary".to_owned())?;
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
    if !guest {
        for target in &mut targets {
            for value in target.env_vars.values_mut() {
                *value = value
                    .replace("__TESTROOT__", &test_root.to_string_lossy())
                    .replace("__TESTHOST__", &target.test_host_path.to_string_lossy());
            }
        }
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
    let framework = if is_ui {
        TestFramework::Xcuitest
    } else if is_swift_testing {
        TestFramework::SwiftTesting
    } else {
        TestFramework::Xctest
    };

    let mut env_vars = BTreeMap::new();
    for key in ["EnvironmentVariables", "TestingEnvironmentVariables"] {
        if let Some(dict) = td.get(key).and_then(Plist::as_dictionary) {
            for (k, v) in dict {
                if let Some(raw) = v.as_string() {
                    env_vars.insert(k.clone(), raw.to_owned());
                }
            }
        }
    }

    if is_ui && let Some(id) = dict_str(td, "UITargetAppBundleIdentifier") {
        env_vars.insert("XSIM_UI_TARGET_BUNDLE_ID".to_owned(), id);
    }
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
            combined_only.clone()
        };
        for id in candidates {
            if !cli_only.is_empty()
                && plan.targets.iter().any(|t| {
                    t.target_name != target.target_name && id_matches_rule(&id, &t.target_name)
                })
            {
                continue;
            }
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
    requested_shards: Option<usize>,
) -> Result<Vec<String>, SimctlOutcome> {
    if selector == "pool" {
        let mut all =
            pool_candidates(&ctx.paths, now_unix_ms()).map_err(|e| SimctlOutcome::err(1, e))?;
        if let Some(limit) = requested_shards {
            all.truncate(limit);
        }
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
    if let Some(limit) = requested_shards {
        udids.truncate(limit);
    }
    if udids.is_empty() {
        return Err(SimctlOutcome::err(
            EXIT_INVALID_DEVICE,
            "No matching simulator devices found",
        ));
    }
    Ok(udids)
}

fn pool_candidates(paths: &XsimPaths, now_ms: u64) -> Result<Vec<String>, String> {
    let mut registered = BTreeSet::new();
    let mut udids = discover_ready_pool_udids(paths, now_ms, &mut registered);
    let mut offline = Vec::new();
    let set = crate::store::load_device_set(paths)?;
    for device in set.devices {
        let udid = device.udid;
        if !registered.contains(&udid)
            && validate_safe_token("udid", &udid).is_ok()
            && !is_device_lease_active(paths, &udid, now_ms)
        {
            if crate::store::device_layout(paths, &udid)
                .session_json
                .exists()
            {
                udids.push(udid);
            } else if registered.is_empty() {
                offline.push(udid);
            }
        }
    }
    if registered.is_empty() && udids.is_empty() {
        return Ok(offline);
    }
    Ok(udids)
}

fn discover_ready_pool_udids(
    paths: &XsimPaths,
    now_ms: u64,
    registered: &mut BTreeSet<String>,
) -> Vec<String> {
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
                && validate_safe_token("udid", &slot.udid).is_ok()
                && registered.insert(slot.udid.clone())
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

fn lease_holder_active(lease: &FleetDeviceLease, now: u64) -> bool {
    if lease.external_process_lease {
        return crate::session::read_proc_starttime(lease.holder_pid)
            == Some(lease.holder_start_ticks);
    }
    lease.expires_unix_ms > now && proc_alive(lease.holder_pid)
}

fn is_device_lease_active(paths: &XsimPaths, udid: &str, now_ms: u64) -> bool {
    let leases_dir = paths.state_dir.join("fleet").join("leases");
    let json_path = leases_dir.join(format!("{udid}.json"));
    if let Ok(raw) = fs::read_to_string(&json_path)
        && let Ok(existing) = serde_json::from_str::<FleetDeviceLease>(&raw)
        && existing.owner_kind != "simctl"
        && lease_holder_active(&existing, now_ms)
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
    validate_safe_token("udid", udid)?;
    let pid = std::process::id();
    let lock_path = leases_dir.join(format!("{udid}.lock"));
    let json_path = leases_dir.join(format!("{udid}.json"));
    let mut lock_file = open_and_flock(&lock_path, udid)?;
    if let Ok(raw) = fs::read_to_string(&json_path)
        && let Ok(existing) = serde_json::from_str::<FleetDeviceLease>(&raw)
        && lease_holder_active(&existing, now)
    {
        if existing.owner_kind == "simctl" {
            return Ok(ShardLeaseHandle {
                lease: existing,
                json_path,
                lock_path,
                lock_file,
                released: false.into(),
            });
        }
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
        external_process_lease: false,
        owner_kind: "xctest".to_owned(),
        reset_policy: reset_policy.to_owned(),
        acquired_unix_ms: now,
        expires_unix_ms: now.saturating_add(ttl_ms),
        pool_slot: None,
        cgroup_slice: None,
        vulkan_device_uuid: None,
    };
    write_json_atomic(&json_path, &lease)?;
    Ok(ShardLeaseHandle {
        lease,
        json_path,
        lock_path,
        lock_file,
        released: false.into(),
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
        handle.release();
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
    let mut out: Vec<TestCaseOutcome> = Vec::new();
    let mut swift: BTreeMap<String, usize> = BTreeMap::new();
    let mut stream = SwiftStream::default();
    let mut diagnostics = Vec::new();
    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !line.starts_with('{')
            && (line.contains(": error:") || line.contains("recorded an issue"))
        {
            diagnostics.push(line);
        }
        let event = if line.starts_with('{') {
            stream.parse(line)
        } else {
            parse_swift_console(line)
        };
        let mut case = if let Some(event) = event {
            event.outcome(device_udid, shard_index)
        } else if let Some(case) = parse_xctest_line(line, device_udid, shard_index) {
            case
        } else {
            continue;
        };
        if case.status == TestStatus::Failed && !diagnostics.is_empty() && !line.starts_with('{') {
            case.failure_message = Some(diagnostics.join("\n"));
        }
        diagnostics.clear();
        if case.framework == TestFramework::SwiftTesting {
            if let Some(prior) = swift
                .get(&case.identifier)
                .and_then(|&idx| out.get_mut(idx))
            {
                merge_swift_case(prior, case);
                continue;
            }
            swift.insert(case.identifier.clone(), out.len());
        }
        out.push(case);
    }
    out
}

fn merge_swift_case(prior: &mut TestCaseOutcome, case: TestCaseOutcome) {
    let duration = prior.duration_ms.max(case.duration_ms);
    if prior.status == TestStatus::Passed
        || (prior.status == TestStatus::Skipped && case.status == TestStatus::Failed)
    {
        *prior = case;
    } else if let Some(message) = case.failure_message {
        let text = prior.failure_message.get_or_insert_with(String::new);
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&message);
    }
    prior.duration_ms = duration;
}

struct SwiftEvent {
    id: String,
    status: TestStatus,
    duration_ms: u64,
    message: Option<String>,
}

impl SwiftEvent {
    fn outcome(self, device_udid: &str, shard_index: usize) -> TestCaseOutcome {
        let (suite, name) = self
            .id
            .rsplit_once('/')
            .map_or(("SwiftTesting", self.id.as_str()), |(path, name)| {
                (path.rsplit('/').next().unwrap_or(path), name)
            });
        let (suite, name) = (suite.to_owned(), name.to_owned());
        TestCaseOutcome {
            identifier: self.id,
            target: "SwiftTesting".to_owned(),
            suite,
            name,
            framework: TestFramework::SwiftTesting,
            status: self.status,
            duration_ms: self.duration_ms,
            failure_message: self.message,
            flaky: false,
            attempts: 1,
            artifacts: Vec::new(),
            failure_file: None,
            failure_line: None,
            device_udid: device_udid.to_owned(),
            shard_index,
        }
    }
}

fn swift_message(payload: &serde_json::Value) -> Option<String> {
    for path in [
        "/message",
        "/failureMessage",
        "/issue/message",
        "/issue/description",
    ] {
        if let Some(s) = payload.pointer(path).and_then(serde_json::Value::as_str) {
            return Some(s.to_owned());
        }
    }
    let messages = payload.get("messages")?.as_array()?;
    let text = messages
        .iter()
        .filter_map(|m| m.get("text")?.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

#[derive(Default)]
struct SwiftStream {
    suites: BTreeSet<String>,
    starts: BTreeMap<String, f64>,
}

fn swift_identifier(value: &serde_json::Value) -> Option<String> {
    if let Some(id) = value.as_str() {
        return Some(id.to_owned());
    }
    Some(
        value
            .get("nameComponents")?
            .as_array()?
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
            .join("/"),
    )
}

fn swift_status(kind: &str, payload: &serde_json::Value) -> Option<TestStatus> {
    use serde_json::Value;
    if kind == "issueRecorded" {
        let issue = payload.get("issue").unwrap_or(payload);
        if issue.get("isKnown").and_then(Value::as_bool) == Some(true)
            || issue.get("isFailure").and_then(Value::as_bool) == Some(false)
            || issue.get("severity").and_then(Value::as_str) == Some("warning")
        {
            return None;
        }
    }
    match kind {
        "issueRecorded" | "testFailed" | "failed" | "fail" => Some(TestStatus::Failed),
        "testSkipped" | "testCancelled" | "testCaseCancelled" | "skipped" | "skip" => {
            Some(TestStatus::Skipped)
        }
        "testCaseEnded" | "caseEnded" | "testEnded" | "testPassed" | "passed" | "pass" => {
            match payload
                .get("status")
                .or_else(|| payload.get("result"))
                .and_then(Value::as_str)
            {
                Some("failed" | "fail") => Some(TestStatus::Failed),
                Some("skipped" | "skip") => Some(TestStatus::Skipped),
                _ => Some(TestStatus::Passed),
            }
        }
        _ => None,
    }
}

impl SwiftStream {
    fn parse(&mut self, line: &str) -> Option<SwiftEvent> {
        use serde_json::Value;
        let record: Value = serde_json::from_str(line).ok()?;
        let payload = record.get("payload").unwrap_or(&record);
        let kind = payload
            .get("eventType")
            .or_else(|| record.get("eventType"))
            .or_else(|| payload.get("kind"))?
            .as_str()?;
        match record.get("kind").and_then(Value::as_str) {
            Some("test") if kind == "suite" => {
                self.suites.insert(swift_identifier(payload.get("id")?)?);
                return None;
            }
            Some("event") | None => (),
            _ => return None,
        }
        let id = ["testID", "identifier", "testId", "testCaseID", "testName"]
            .iter()
            .find_map(|k| payload.get(k).and_then(swift_identifier))
            .filter(|id| !id.is_empty())
            .or_else(|| (kind == "issueRecorded").then(|| "SwiftTesting/Unknown".to_owned()))?;
        if self.suites.contains(&id) && kind != "issueRecorded" {
            return None;
        }
        let instant = payload.get("instant").and_then(|v| {
            v.get("absolute")
                .or_else(|| v.get("since1970"))
                .unwrap_or(v)
                .as_f64()
        });
        if matches!(kind, "testStarted" | "testCaseStarted") {
            if let Some(start) = instant {
                self.starts.entry(id).or_insert(start);
            }
            return None;
        }
        let status = swift_status(kind, payload)?;
        let duration_ms = payload
            .get("durationMs")
            .and_then(Value::as_u64)
            .or_else(|| payload.get("duration")?.as_f64().and_then(duration_millis))
            .or_else(|| duration_millis(instant? - self.starts.get(&id)?))
            .unwrap_or(0);
        Some(SwiftEvent {
            id,
            status,
            duration_ms,
            message: if status == TestStatus::Failed {
                swift_message(payload)
            } else {
                None
            },
        })
    }
}

fn parse_swift_console(line: &str) -> Option<SwiftEvent> {
    let text = line
        .strip_prefix(['✔', '✘', '◇'])?
        .trim_start()
        .strip_prefix("Test ")?;
    for (word, status) in [
        (" passed", TestStatus::Passed),
        (" failed", TestStatus::Failed),
        (" skipped", TestStatus::Skipped),
    ] {
        if let Some((name, rest)) = text.rsplit_once(word)
            && (rest.is_empty() || rest.starts_with([' ', '.', ':']))
        {
            let duration_ms = rest
                .strip_prefix(" after ")
                .and_then(|s| s.split_whitespace().next())
                .and_then(seconds_ms)
                .unwrap_or(0);
            return Some(SwiftEvent {
                id: name.to_owned(),
                status,
                duration_ms,
                message: (status == TestStatus::Failed).then(|| line.to_owned()),
            });
        }
    }
    None
}

fn parse_xctest_line(line: &str, device_udid: &str, shard_index: usize) -> Option<TestCaseOutcome> {
    let after = line.strip_prefix("Test Case '")?;
    let end_quote = after.find('\'')?;
    let raw_name = after.get(..end_quote)?;
    let rest = after.get(end_quote + 1..)?.trim();
    let status = match rest.split_whitespace().next()? {
        "passed" => TestStatus::Passed,
        "failed" => TestStatus::Failed,
        "skipped" => TestStatus::Skipped,
        _ => return None,
    };
    let trimmed = raw_name.trim_start_matches("-[").trim_end_matches(']');
    let (suite, name) = match trimmed.split_once(' ') {
        Some((s, m)) => (s.to_owned(), m.to_owned()),
        None => trimmed.rsplit_once('.').map_or_else(
            || ("DefaultSuite".to_owned(), trimmed.to_owned()),
            |(s, m)| (s.to_owned(), m.to_owned()),
        ),
    };
    let duration_ms = extract_paren_seconds_ms(rest)?;
    Some(TestCaseOutcome {
        identifier: format!("{suite}/{name}"),
        target: suite.clone(),
        suite,
        name,
        framework: TestFramework::Xctest,
        status,
        duration_ms,
        failure_message: (status == TestStatus::Failed).then(|| rest.to_owned()),
        flaky: false,
        attempts: 1,
        artifacts: Vec::new(),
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
    seconds_ms(secs_str)
}

fn seconds_ms(secs_str: &str) -> Option<u64> {
    duration_millis(secs_str.parse().ok()?)
}

fn duration_millis(secs: f64) -> Option<u64> {
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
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
    let sum_ms = cases
        .iter()
        .map(|c| c.duration_ms)
        .fold(0u64, u64::saturating_add);
    let duration_ms = finished_at_epoch_ms
        .saturating_sub(started_at_epoch_ms)
        .max(sum_ms);
    TestRunSummary {
        schema: "xsim.xcresult.v1".to_owned(),
        run_id: run_id.to_owned(),
        started_at_epoch_ms,
        finished_at_epoch_ms,
        status: if failed_count > 0 {
            TestStatus::Failed
        } else {
            TestStatus::Passed
        },
        total_count: cases.len(),
        passed_count,
        failed_count,
        flaky_count: cases.iter().filter(|c| c.flaky).count(),
        device_replacements: Vec::new(),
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
        let suite_ms = cases
            .iter()
            .map(|c| c.duration_ms)
            .fold(0u64, u64::saturating_add);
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
        TestStatus::Passed if c.flaky => lines.push(format!(
            r#"{head}><properties><property name="flaky" value="true"/><property name="attempts" value="{}"/></properties></testcase>"#, c.attempts
        )),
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
    let tool = find_llvm_tool(&[
        "llvm-profdata-21",
        "llvm-profdata",
        "llvm-profdata-19",
        "llvm-profdata-18",
    ])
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
    let tool = find_llvm_tool(&["llvm-cov-21", "llvm-cov", "llvm-cov-19", "llvm-cov-18"])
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
    let dirs = [
        "/usr/lib/llvm-21/bin",
        "/usr/lib/llvm-19/bin",
        "/usr/lib/llvm-18/bin",
        "/usr/bin",
    ];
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

#[cfg(test)]
#[path = "../tests/support/hosted_timeout.rs"]
mod hosted_timeout;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_log_tails_and_missing_link_sources_are_written_in_full() {
        let root = Path::new("/tmp").join(crate::store::generate_uuid_v4_upper().unwrap());
        fs::create_dir(&root).unwrap();
        let mut log = LaunchLog::new("runner");
        log.publish(root.join("a"), b"first".to_vec()).unwrap();
        log.publish(root.join("b"), b"second".to_vec()).unwrap();
        assert_eq!(fs::read(root.join("a")).unwrap(), b"runnerfirst");
        assert_eq!(fs::read(root.join("b")).unwrap(), b"runnersecond");
        fs::remove_file(root.join("b")).unwrap();
        log.publish(root.join("c"), b"second".to_vec()).unwrap();
        assert_eq!(fs::read(root.join("c")).unwrap(), b"runnersecond");
        fs::remove_dir_all(root).unwrap();
    }

    fn fixture_tools(root: &Path) {
        let dev = root.join("Developer").join(PLATFORM);
        for framework in ["XCTest", "XCUIAutomation", "Testing", "_Testing_Optional"] {
            fs::create_dir_all(dev.join(format!("Library/Frameworks/{framework}.framework")))
                .unwrap();
        }
        for framework in [
            "XCTestCore",
            "XCTAutomationSupport",
            "XCTestSupport",
            "XCUnit",
            "ResultDataPublisher",
        ] {
            fs::create_dir_all(
                dev.join(format!("Library/PrivateFrameworks/{framework}.framework")),
            )
            .unwrap();
        }
        fs::create_dir_all(dev.join("usr/lib")).unwrap();
        for lib in [
            "libXCTestBundleInject",
            "libXCTestSwiftSupport",
            "lib_TestingInterop",
        ] {
            fs::write(dev.join(format!("usr/lib/{lib}.dylib")), []).unwrap();
        }
        let agents = root
            .join("Xcode.app/Contents/Developer")
            .join(PLATFORM)
            .join("Library/Xcode/Agents");
        fs::create_dir_all(&agents).unwrap();
        fs::write(agents.join("xctest"), []).unwrap();
    }

    fn assert_configuration(path: &Path) {
        let contents = fs::read(path).unwrap();
        assert!(contents.starts_with(b"bplist00"));
        let plist = Plist::from_reader(std::io::Cursor::new(contents)).unwrap();
        let archive = plist.as_dictionary().unwrap();
        assert_eq!(archive["$archiver"].as_string(), Some("NSKeyedArchiver"));
        let objects = archive["$objects"].as_array().unwrap();
        let deref =
            |value: &Plist| &objects[usize::try_from(value.as_uid().unwrap().get()).unwrap()];
        let root = deref(&archive["$top"].as_dictionary().unwrap()["root"])
            .as_dictionary()
            .unwrap();
        assert_eq!(deref(&root["productModuleName"]).as_string(), Some("T"));
        let class = deref(&root["$class"]).as_dictionary().unwrap();
        assert_eq!(class["$classname"].as_string(), Some("XCTestConfiguration"));
        let url = deref(&root["testBundleURL"]).as_dictionary().unwrap();
        assert!(
            deref(&url["NS.relative"])
                .as_string()
                .unwrap()
                .ends_with("/Host.app/PlugIns/My%20Tests.xctest")
        );
        let id_set = deref(&root["testIdentifiersToRun"])
            .as_dictionary()
            .unwrap();
        assert_eq!(
            deref(&id_set["$class"]).as_dictionary().unwrap()["$classname"].as_string(),
            Some("XCTTestIdentifierSet")
        );
        let id_arr = deref(&id_set["identifiers"]).as_dictionary().unwrap();
        assert_eq!(
            deref(&id_arr["$class"]).as_dictionary().unwrap()["$classname"].as_string(),
            Some("NSArray")
        );
        let identifiers = id_arr["NS.objects"].as_array().unwrap();
        assert_eq!(identifiers.len(), 2);
        let second_id = deref(&identifiers[1]).as_dictionary().unwrap();
        assert_eq!(deref(&second_id["methodName"]).as_string(), Some("testTwo"));
        let first_id = deref(&identifiers[0]).as_dictionary().unwrap();
        assert_eq!(
            deref(&first_id["$class"]).as_dictionary().unwrap()["$classname"].as_string(),
            Some("XCTTestIdentifier")
        );
        assert_eq!(deref(&first_id["className"]).as_string(), Some("Suite"));
        assert_eq!(deref(&first_id["methodName"]).as_string(), Some("test"));
        assert_eq!(
            deref(&root["testIdentifiersToSkip"]).as_string(),
            Some("$null")
        );
        let session = deref(&root["sessionIdentifier"]).as_dictionary().unwrap();
        assert_eq!(session["NS.uuidbytes"].as_data().unwrap().len(), 16);
    }

    #[test]
    fn xctest_stage_hosted_configuration_and_logic_command() {
        let root = Path::new("/tmp").join(crate::store::generate_uuid_v4_upper().unwrap());
        let ctx = SimctlContext {
            paths: XsimPaths {
                apple_store: root.join("sdk"),
                runtimes_dir: root.join("runtimes"),
                state_dir: root.join("state"),
            },
            engine: ContainerEngine::Docker,
            env_vars: BTreeMap::new(),
            stdin_bytes: None,
        };
        fixture_tools(&ctx.paths.apple_store);
        let tools = discover_simulator_devtools(&ctx, None, false).unwrap();
        let host = root.join("Host.app");
        let bundle = host.join("PlugIns/My Tests.xctest");
        fs::create_dir_all(&bundle).unwrap();
        plist_dict([("CFBundleExecutable", "Runner".to_owned().into())])
            .to_file_binary(host.join("Info.plist"))
            .unwrap();
        fs::write(host.join("Runner"), []).unwrap();
        let target = plist_dict([
            ("TestHostPath", "__TESTROOT__/Host.app".to_owned().into()),
            (
                "TestBundlePath",
                "__TESTHOST__/PlugIns/My Tests.xctest".to_owned().into(),
            ),
            (
                "TestingEnvironmentVariables",
                plist_dict([("FROM_PLAN", "__TESTHOST__".to_owned().into())]),
            ),
        ]);
        let target = parse_target_dict("T", target.as_dictionary().unwrap(), &root);
        let data = crate::store::device_layout(&ctx.paths, "D").data_dir;
        fs::create_dir_all(&data).unwrap();
        let mut stage = Stage::new(&ctx, "D").unwrap();
        let mut cmd = Command::new("xsim");
        guest_command(
            &mut cmd,
            &mut stage,
            &target,
            Selection {
                first: "T/Suite/test",
                additional: &[second_method()],
            },
            false,
        )
        .unwrap();
        stage.install(&tools).unwrap();
        assert_configuration(&stage.tmp.join("xsim-tests/session.xctestconfiguration"));
        assert!(
            stage
                .tmp
                .join("xsim-devtools/Frameworks/_Testing_Optional.framework")
                .is_dir()
        );
        assert_hosted_environment(&cmd);
        stage.cleanup().unwrap();
        assert_eq!(stage.tmp.read_dir().unwrap().count(), 0);
        assert_logic_command(&ctx, &bundle);
        fs::remove_dir_all(root).unwrap();
    }

    fn assert_hosted_environment(cmd: &Command) {
        let env: BTreeMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.unwrap().to_string_lossy().into_owned(),
                )
            })
            .collect();
        assert_eq!(
            env["SIMCTL_CHILD_FROM_PLAN"],
            format!("{GUEST_TMP}/xsim-tests/Host.app")
        );
        assert_eq!(
            env["SIMCTL_CHILD_XCInjectBundleInto"],
            format!("{GUEST_TMP}/xsim-tests/Host.app/Runner")
        );
    }

    fn second_method() -> TestCaseSpec {
        TestCaseSpec {
            identifier: "T/Suite/testTwo".to_owned(),
            target: "T".to_owned(),
            suite: "Suite".to_owned(),
            name: "testTwo".to_owned(),
            framework: TestFramework::Xctest,
            estimated_duration_ms: 100,
        }
    }

    fn assert_logic_command(ctx: &SimctlContext, bundle: &Path) {
        let plan = read_plan(bundle, true).unwrap();
        let mut cmd = Command::new("xsim");
        let mut logic = Stage::new(ctx, "D").unwrap();
        guest_command(
            &mut cmd,
            &mut logic,
            &plan.targets[0],
            Selection {
                first: "My Tests/AllTests/run",
                additional: &[],
            },
            false,
        )
        .unwrap();
        assert_eq!(
            cmd.get_args()
                .map(|s| s.to_string_lossy())
                .collect::<Vec<_>>(),
            [
                format!("{GUEST_TMP}/xsim-devtools/xctest"),
                format!("{GUEST_TMP}/xsim-tests/My Tests.xctest")
            ]
        );
        let mut cmd = Command::new("xsim");
        let mut second = second_method();
        second.identifier = "My Tests/Suite/testTwo".to_owned();
        guest_command(
            &mut cmd,
            &mut logic,
            &plan.targets[0],
            Selection {
                first: "My Tests/Suite/test",
                additional: &[second],
            },
            false,
        )
        .unwrap();
        assert_eq!(cmd.get_args().nth(2).unwrap(), "Suite/test,Suite/testTwo");
        assert_eq!(
            xctest_selector("SameTests/", "SameTests/testPassMath"),
            "SameTests/testPassMath"
        );
        assert_eq!(
            xctest_selector("AppTests/", "AppTests/SuiteA/testPass"),
            "SuiteA/testPass"
        );
        assert_eq!(xctest_selector("AppTests/", "AppTests/SuiteA"), "SuiteA");
    }
}
