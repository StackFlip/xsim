#![forbid(unsafe_code)]
//! `xsim` CLI dispatcher (`simctl`, `version --json`, `doctor --json`, and Stage 4 placeholders).

use std::collections::BTreeMap;

use serde::Serialize;
use xsim_core::env::XsimPaths;
use xsim_core::pins::ForkManifest;
use xsim_gpud::{GpudConfig, VulkanBackend};
use xsim_runtime::{BootBudget, PodmanContainerSpec};
use xsim_serve::{FRAME_MAGIC, VideoCodec};
use xsim_simctl::{DeviceListJson, SimctlCommand, parse_simctl_args};
use xsim_viewer::{PresentMode, TargetFpsTier, ViewerConfig};

/// Exit code returned when a valid Stage 4.2+ command is not yet wired to a live runtime.
pub const EXIT_UNIMPLEMENTED: i32 = 2;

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
    podman_preview_image: String,
    codecs: [String; 2],
}

/// Dispatch CLI arguments (excluding `argv[0]`) against an explicit environment map.
#[must_use]
pub fn run_cli(args: &[String], env_vars: &BTreeMap<String, String>) -> CliOutcome {
    let Some((cmd, rest)) = args.split_first() else {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "usage: xsim <version|doctor|simctl|gpud|serve|viewer> [args]\n".to_owned(),
        };
    };
    match cmd.as_str() {
        "version" => handle_version(rest),
        "doctor" => handle_doctor(rest, env_vars),
        "simctl" => handle_simctl(rest),
        "gpud" | "serve" | "viewer" => CliOutcome {
            exit_code: EXIT_UNIMPLEMENTED,
            stdout: String::new(),
            stderr: format!(
                "xsim {cmd}: Stage 4.2 host daemon/viewer backend is not wired yet (exit {EXIT_UNIMPLEMENTED})\n"
            ),
        },
        _ => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("unknown xsim subcommand: {cmd}\n"),
        },
    }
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

fn handle_doctor(args: &[String], env_vars: &BTreeMap<String, String>) -> CliOutcome {
    if args != ["--json"] {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "usage: xsim doctor --json\n".to_owned(),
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
    let budget = BootBudget::default();
    let viewer = ViewerConfig {
        serve_socket: paths.state_dir.join("serve.sock"),
        gpud_socket: paths.state_dir.join("gpud.sock"),
        present_mode: PresentMode::ZeroCopyDmaBuf,
        fps_tier: TargetFpsTier::Expected60,
        window_title: "xsim".to_owned(),
    };
    let gpud = GpudConfig::product_defaults(paths.state_dir.clone(), VulkanBackend::HardwareDmaBuf);
    let container = PodmanContainerSpec {
        image: format!("ghcr.io/stackflip/xsim-runtime:{}", manifest.milestone),
        session_id: "doctor-check".to_owned(),
        runtime_mount: paths.runtimes_dir.join("ios26.5"),
        prefix_dir: paths.state_dir.join("prefixes/default"),
        host_socket_dir: paths.state_dir.join("sock"),
    };
    if viewer.validate().is_err() || gpud.validate().is_err() || container.to_podman_argv().is_err()
    {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "xsim doctor configuration check failed\n".to_owned(),
        };
    }
    let report = DoctorReport {
        ok: true,
        apple_store: paths.apple_store.display().to_string(),
        runtimes_dir: paths.runtimes_dir.display().to_string(),
        state_dir: paths.state_dir.display().to_string(),
        real_boot_budget_ms: budget.real_boot_max_ms,
        standby_resume_budget_ms: budget.standby_resume_max_ms,
        pinned_forks: manifest.forks.len(),
        viewer_default_fps: viewer.fps_tier.as_hz(),
        gpud_async_queue_depth: gpud.max_in_flight_submits,
        podman_preview_image: container.image,
        codecs: [
            format!("{:?}", VideoCodec::AvccH264),
            format!("{:?}", VideoCodec::Mjpeg),
        ],
    };
    json_ok(&report)
}

fn handle_simctl(args: &[String]) -> CliOutcome {
    let parsed = match parse_simctl_args(args) {
        Ok(cmd) => cmd,
        Err(err) => {
            return CliOutcome {
                exit_code: 64,
                stdout: String::new(),
                stderr: format!("simctl error: {err}\n"),
            };
        }
    };
    match parsed {
        SimctlCommand::List { json: true, .. } => json_ok(&DeviceListJson::default()),
        SimctlCommand::List { json: false, .. } => CliOutcome {
            exit_code: 0,
            stdout: "== Devices ==\n".to_owned(),
            stderr: String::new(),
        },
        other => CliOutcome {
            exit_code: EXIT_UNIMPLEMENTED,
            stdout: String::new(),
            stderr: format!(
                "simctl {other:?}: runtime container backend awaits Stage 4.1c/4.2 (exit {EXIT_UNIMPLEMENTED})\n"
            ),
        },
    }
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
