#![forbid(unsafe_code)]
//! `xsim` CLI dispatcher (`simctl`, `version --json`, `doctor --json`, `compat`, `serve`, `viewer`, and `gpud`).

mod compat;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Command;

use serde::Serialize;
use xsim_core::env::XsimPaths;
use xsim_core::pins::ForkManifest;
use xsim_runtime::{BootBudget, ContainerEngine, OciContainerSpec};
use xsim_serve::{FRAME_MAGIC, VideoCodec};
use xsim_simctl::execute::{SimctlContext, execute_simctl};
use xsim_simctl::parse_simctl_args;
use xsim_viewer::{PresentMode, TargetFpsTier, VIEWER_USAGE, ViewerConfig};

/// Exit code returned when a valid Stage 4.2+ command is not yet wired to a live runtime.
pub const EXIT_UNIMPLEMENTED: i32 = 2;
/// Standard BSD `EX_USAGE` exit code for malformed CLI arguments or flags.
pub const EXIT_USAGE: i32 = 64;
const DEFAULT_GPUD_ASYNC_QUEUE_DEPTH: u8 = 4;

const PINNED_FORKS_TOML: &str = include_str!("../../../pins/forks.toml");

/// Captured outcome of executing the `xsim` CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Serialize)]
struct VersionReport<'a> {
    name: &'a str,
    version: &'a str,
    milestone: &'a str,
    fork_count: usize,
    codec_magic: &'a str,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    apple_store: String,
    runtimes_dir: String,
    state_dir: String,
    real_boot_budget_ms: u64,
    standby_resume_budget_ms: u64,
    pinned_forks: usize,
    viewer_default_fps: u16,
    gpud_async_queue_depth: u8,
    container_engine: &'static str,
    oci_preview_image: String,
    codecs: [String; 2],
}

/// Dispatch CLI arguments (excluding `argv[0]`) against an explicit environment map.
#[must_use]
pub fn run_cli(args: &[String], env_vars: &BTreeMap<String, String>) -> CliOutcome {
    let (engine_override, cleaned_args) = match extract_engine_flag(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            return CliOutcome {
                exit_code: EXIT_USAGE,
                stdout: String::new(),
                stderr: format!("{msg}\n"),
            };
        }
    };
    let engine = engine_override.unwrap_or_default();
    let Some((cmd, rest)) = cleaned_args.split_first() else {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "usage: xsim [--engine podman|docker] <version|doctor|compat|simctl|gpud|serve|viewer> [args]\n"
                .to_owned(),
        };
    };
    match cmd.as_str() {
        "version" => handle_version(rest),
        "doctor" => handle_doctor(rest, env_vars, engine),
        "compat" => compat::handle_compat(rest),
        "simctl" => handle_simctl(rest, env_vars, engine),
        "serve" => handle_serve(rest),
        "viewer" => handle_viewer(rest),
        "gpud" => handle_gpud(rest, env_vars),
        _ => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("unknown xsim subcommand: {cmd}\n"),
        },
    }
}

fn extract_engine_flag(args: &[String]) -> Result<(Option<ContainerEngine>, Vec<String>), String> {
    let mut engine = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut idx = 0_usize;
    while let Some(arg) = args.get(idx) {
        if let Some(raw) = arg.strip_prefix("--engine=") {
            engine = Some(ContainerEngine::parse_name(raw).map_err(|err| err.to_string())?);
            idx = idx.saturating_add(1);
        } else if arg == "--engine" {
            let next_idx = idx.saturating_add(1);
            let Some(val) = args.get(next_idx) else {
                return Err("missing value after --engine (expected podman or docker)".to_owned());
            };
            engine = Some(ContainerEngine::parse_name(val).map_err(|err| err.to_string())?);
            idx = next_idx.saturating_add(1);
        } else {
            rest.push(arg.clone());
            idx = idx.saturating_add(1);
        }
    }
    Ok((engine, rest))
}

fn handle_version(args: &[String]) -> CliOutcome {
    let json = matches!(args, [flag] if flag == "--json");
    if !args.is_empty() && !json {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "usage: xsim version [--json]\n".to_owned(),
        };
    }
    let Ok(manifest) = ForkManifest::parse_toml(PINNED_FORKS_TOML) else {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "internal error: invalid embedded pins/forks.toml\n".to_owned(),
        };
    };
    let report = VersionReport {
        name: "xsim",
        version: env!("CARGO_PKG_VERSION"),
        milestone: &manifest.milestone,
        fork_count: manifest.forks.len(),
        codec_magic: std::str::from_utf8(&FRAME_MAGIC).unwrap_or("XSF0"),
    };
    if json {
        return json_ok(&report);
    }
    CliOutcome {
        exit_code: 0,
        stdout: format!(
            "xsim {} ({}, {} pinned forks)\n",
            report.version, report.milestone, report.fork_count
        ),
        stderr: String::new(),
    }
}

fn handle_doctor(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
) -> CliOutcome {
    if args != ["--json"] {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "usage: xsim doctor --json [--engine podman|docker]\n".to_owned(),
        };
    }
    let paths = match XsimPaths::from_env_map(env_vars) {
        Ok(p) => p,
        Err(err) => {
            return CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("xsim doctor path resolution failed: {err}\n"),
            };
        }
    };
    let Ok(manifest) = ForkManifest::parse_toml(PINNED_FORKS_TOML) else {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "invalid embedded pins/forks.toml\n".to_owned(),
        };
    };
    match build_doctor_report(&paths, &manifest, engine) {
        Ok(report) => json_ok(&report),
        Err(msg) => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{msg}\n"),
        },
    }
}

fn build_doctor_report(
    paths: &XsimPaths,
    manifest: &ForkManifest,
    engine: ContainerEngine,
) -> Result<DoctorReport, &'static str> {
    let budget = BootBudget::default();
    let viewer = ViewerConfig {
        serve_socket: paths.state_dir.join("serve.sock"),
        gpud_socket: paths.state_dir.join("gpud.sock"),
        present_mode: PresentMode::ZeroCopyDmaBuf,
        fps_tier: TargetFpsTier::Expected60,
        window_title: "xsim".to_owned(),
    };
    let container = OciContainerSpec {
        engine,
        image: format!("ghcr.io/stackflip/xsim-runtime:{}", manifest.milestone),
        session_id: "doctor-check".to_owned(),
        host_uid: 1000,
        host_gid: 1000,
        runtime_mount: paths.runtimes_dir.join("ios26.5"),
        prefix_dir: paths.state_dir.join("prefixes/default"),
        host_socket_dir: paths.state_dir.join("sock"),
    };
    if !paths.state_dir.is_absolute()
        || viewer.validate().is_err()
        || container.to_engine_command().is_err()
    {
        return Err("xsim doctor configuration check failed");
    }
    Ok(DoctorReport {
        ok: true,
        apple_store: paths.apple_store.display().to_string(),
        runtimes_dir: paths.runtimes_dir.display().to_string(),
        state_dir: paths.state_dir.display().to_string(),
        real_boot_budget_ms: budget.real_boot_max_ms,
        standby_resume_budget_ms: budget.standby_resume_max_ms,
        pinned_forks: manifest.forks.len(),
        viewer_default_fps: viewer.fps_tier.as_hz(),
        gpud_async_queue_depth: DEFAULT_GPUD_ASYNC_QUEUE_DEPTH,
        container_engine: engine.as_str(),
        oci_preview_image: container.image,
        codecs: [
            format!("{:?}", VideoCodec::AvccH264),
            format!("{:?}", VideoCodec::Mjpeg),
        ],
    })
}

fn handle_simctl(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
) -> CliOutcome {
    let parsed = match parse_simctl_args(args) {
        Ok(cmd) => cmd,
        Err(err) => {
            return CliOutcome {
                exit_code: EXIT_USAGE,
                stdout: String::new(),
                stderr: format!("simctl error: {err}\n"),
            };
        }
    };
    let paths = match XsimPaths::from_env_map(env_vars) {
        Ok(p) => p,
        Err(err) => {
            return CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("simctl path error: {err}\n"),
            };
        }
    };
    let ctx = SimctlContext {
        paths,
        engine,
        env_vars: env_vars.clone(),
    };
    let res = execute_simctl(&parsed, &ctx);
    if let Some(raw_bytes) = res.raw_stdout
        && let Err(err) = std::io::stdout().lock().write_all(&raw_bytes)
    {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("simctl stdout write error: {err}\n"),
        };
    }
    CliOutcome {
        exit_code: res.exit_code,
        stdout: res.stdout,
        stderr: res.stderr,
    }
}

fn handle_serve(args: &[String]) -> CliOutcome {
    match xsim_serve::config::parse_serve_args(args) {
        Ok(cfg) => match xsim_serve::server::run_foreground(&cfg, &mut std::io::stdout().lock()) {
            Ok(()) => CliOutcome {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            },
            Err(err) => CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("xsim serve error: {err}\n"),
            },
        },
        Err(msg) => {
            if msg == xsim_serve::config::SERVE_USAGE {
                CliOutcome {
                    exit_code: 0,
                    stdout: format!("{msg}\n"),
                    stderr: String::new(),
                }
            } else {
                CliOutcome {
                    exit_code: EXIT_USAGE,
                    stdout: String::new(),
                    stderr: format!("xsim serve error: {msg}\n"),
                }
            }
        }
    }
}

fn handle_viewer(args: &[String]) -> CliOutcome {
    match xsim_viewer::parse_viewer_args(args) {
        Ok(cfg) => match xsim_viewer::run_viewer(&cfg, &mut std::io::stdout().lock()) {
            Ok(_) => CliOutcome {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            },
            Err(err) => CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("xsim viewer error: {err}\n"),
            },
        },
        Err(msg) => {
            if msg == VIEWER_USAGE {
                CliOutcome {
                    exit_code: 0,
                    stdout: format!("{msg}\n"),
                    stderr: String::new(),
                }
            } else {
                CliOutcome {
                    exit_code: EXIT_USAGE,
                    stdout: String::new(),
                    stderr: format!("xsim viewer error: {msg}\n"),
                }
            }
        }
    }
}

fn handle_gpud(args: &[String], env_vars: &BTreeMap<String, String>) -> CliOutcome {
    let bin = resolve_gpud_bin(env_vars);
    match Command::new(&bin).args(args).status() {
        Ok(status) => CliOutcome {
            exit_code: status.code().unwrap_or(1),
            stdout: String::new(),
            stderr: String::new(),
        },
        Err(err) => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("xsim gpud: failed to spawn `{}`: {err}\n", bin.display()),
        },
    }
}

fn resolve_gpud_bin(env_vars: &BTreeMap<String, String>) -> PathBuf {
    if let Some(val) = env_vars.get("XSIM_GPUD_BIN") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join("xsim-gpud");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("xsim-gpud")
}

fn json_ok<T: Serialize>(value: &T) -> CliOutcome {
    match serde_json::to_string_pretty(value) {
        Ok(body) => CliOutcome {
            exit_code: 0,
            stdout: format!("{body}\n"),
            stderr: String::new(),
        },
        Err(err) => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("failed to serialize JSON output: {err}\n"),
        },
    }
}
