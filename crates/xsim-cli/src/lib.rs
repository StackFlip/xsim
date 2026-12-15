#![forbid(unsafe_code)]
//! `xsim` CLI dispatcher (`simctl`, `version --json`, `doctor --json`, `compat`, `serve`, `viewer`, and `gpud`).

mod compat;
pub mod mcp;
pub mod rpc;
mod setup;

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::Command;

use serde::Serialize;
use xsim_core::config::{XsimConfig, resolve_config_path};
use xsim_core::env::{PathError, XsimPaths};
use xsim_core::oci_pin::OciImagePin;
use xsim_core::pins::ForkManifest;
use xsim_runtime::{
    BootBudget, ContainerEngine, EngineInstallPlan, EngineProbe, OciContainerSpec,
    detect_host_distro, install_plan_for_distro, probe_filesystem_type, probe_host_engines,
    resolve_engine,
};
use xsim_serve::{FRAME_MAGIC, VideoCodec};
use xsim_simctl::execute::{SimctlContext, execute_simctl};
use xsim_simctl::parse_simctl_args;
use xsim_viewer::{PresentMode, TargetFpsTier, VIEWER_USAGE, ViewerConfig};

/// Standard BSD `EX_USAGE` exit code for malformed CLI arguments or flags.
pub const EXIT_USAGE: i32 = 64;
const DEFAULT_GPUD_ASYNC_QUEUE_DEPTH: u8 = 4;

const PINNED_FORKS_TOML: &str = include_str!("../../../pins/forks.toml");
const PINNED_OCI_TOML: &str = include_str!("../../../pins/oci.toml");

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
    pinned_oci_ref: String,
    pinned_oci_digest: String,
    config_path: Option<String>,
    configured_engine: Option<String>,
    engine_probe: EngineProbe,
    engine_selection: &'static str,
    install_plan: EngineInstallPlan,
    state_fs_type: Option<String>,
    codecs: [String; 2],
}

/// Dispatch CLI arguments (excluding `argv[0]`) against an explicit environment map.
#[must_use]
pub fn run_cli(args: &[String], env_vars: &BTreeMap<String, String>) -> CliOutcome {
    run_cli_with_stdin(args, env_vars, None)
}

/// Dispatch CLI arguments with optional captured `stdin` bytes (used by `simctl pbcopy`/`push -`).
#[must_use]
pub fn run_cli_with_stdin(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    stdin_bytes: Option<&[u8]>,
) -> CliOutcome {
    let (cli_override, cleaned_args) = match extract_engine_flag(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            return CliOutcome {
                exit_code: EXIT_USAGE,
                stdout: String::new(),
                stderr: format!("{msg}\n"),
            };
        }
    };
    let explicit_override = match resolve_env_engine_override(cli_override, env_vars) {
        Ok(eng) => eng,
        Err(msg) => {
            return CliOutcome {
                exit_code: EXIT_USAGE,
                stdout: String::new(),
                stderr: format!("{msg}\n"),
            };
        }
    };
    let Some((cmd, rest)) = cleaned_args.split_first() else {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "usage: xsim [--engine podman|docker] <version|doctor|setup|compat|simctl|rpc|mcp|gpud|serve|viewer> [args]\n"
                .to_owned(),
        };
    };
    dispatch_subcommand(cmd, rest, env_vars, explicit_override, stdin_bytes)
}

fn dispatch_subcommand(
    cmd: &str,
    rest: &[String],
    env_vars: &BTreeMap<String, String>,
    explicit_override: Option<ContainerEngine>,
    stdin_bytes: Option<&[u8]>,
) -> CliOutcome {
    match cmd {
        "version" => handle_version(rest),
        "doctor" => handle_doctor(rest, env_vars, explicit_override),
        "setup" => {
            let Ok(oci_pin) = OciImagePin::parse_toml(PINNED_OCI_TOML) else {
                return CliOutcome {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "invalid embedded pins/oci.toml\n".to_owned(),
                };
            };
            setup::handle_setup(rest, env_vars, explicit_override, &oci_pin)
        }
        "compat" => compat::handle_compat(rest),
        "simctl" => resolve_and_run_with_engine(rest, env_vars, explicit_override, |r, e, eng| {
            handle_simctl(r, e, eng, stdin_bytes)
        }),
        "rpc" => resolve_and_run_with_engine(rest, env_vars, explicit_override, |r, e, eng| {
            rpc::handle_rpc(r, e, eng, stdin_bytes)
        }),
        "mcp" => resolve_and_run_with_engine(rest, env_vars, explicit_override, |r, e, eng| {
            mcp::handle_mcp(r, e, eng, stdin_bytes)
        }),
        "internal" => {
            resolve_and_run_with_engine(rest, env_vars, explicit_override, |r, e, eng| {
                handle_internal(r, e, eng)
            })
        }
        "serve" => handle_serve(rest, env_vars),
        "viewer" => handle_viewer(rest),
        "gpud" => handle_gpud(rest, env_vars),
        _ => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("unknown xsim subcommand: {cmd}\n"),
        },
    }
}

fn resolve_env_engine_override(
    cli_override: Option<ContainerEngine>,
    env_vars: &BTreeMap<String, String>,
) -> Result<Option<ContainerEngine>, String> {
    if cli_override.is_some() {
        return Ok(cli_override);
    }
    let Some(raw) = env_vars.get("XSIM_ENGINE") else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    ContainerEngine::parse_name(raw)
        .map(Some)
        .map_err(|err| format!("XSIM_ENGINE error: {err}"))
}

#[derive(Debug)]
struct ResolvedEngineConfig {
    active_engine: ContainerEngine,
    config_path: Option<PathBuf>,
    configured_engine: Option<ContainerEngine>,
}

fn resolve_active_engine(
    explicit_override: Option<ContainerEngine>,
    env_vars: &BTreeMap<String, String>,
) -> Result<ResolvedEngineConfig, String> {
    let config_path = match resolve_config_path(env_vars) {
        Ok(p) => Some(p),
        Err(PathError::MissingBaseDir { .. }) => None,
        Err(err) => return Err(format!("config path error: {err}")),
    };
    let configured_engine = match &config_path {
        Some(path) => {
            let cfg = XsimConfig::load_from_path(path)
                .map_err(|err| format!("load config failed: {err}"))?;
            match cfg.container_engine.as_deref() {
                Some(raw) => Some(ContainerEngine::parse_name(raw).map_err(|e| e.to_string())?),
                None => None,
            }
        }
        None => None,
    };
    let active_engine = explicit_override.or(configured_engine).unwrap_or_default();
    Ok(ResolvedEngineConfig {
        active_engine,
        config_path,
        configured_engine,
    })
}

fn resolve_and_run_with_engine(
    rest: &[String],
    env_vars: &BTreeMap<String, String>,
    explicit_override: Option<ContainerEngine>,
    run: impl FnOnce(&[String], &BTreeMap<String, String>, ContainerEngine) -> CliOutcome,
) -> CliOutcome {
    if let Some(engine) = explicit_override {
        return run(rest, env_vars, engine);
    }
    match resolve_active_engine(explicit_override, env_vars) {
        Ok(resolved) => run(rest, env_vars, resolved.active_engine),
        Err(msg) => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("config error: {msg}\n"),
        },
    }
}

/// Run interactive streaming stdio transport for `xsim rpc` or `xsim mcp`.
#[must_use]
pub fn try_run_streaming_stdio(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
) -> Option<i32> {
    let (cli_override, cleaned) = extract_engine_flag(args).ok()?;
    let explicit_override = resolve_env_engine_override(cli_override, env_vars).ok()?;
    let (cmd, rest) = cleaned.split_first()?;
    if !matches!(cmd.as_str(), "rpc" | "mcp") {
        return None;
    }
    let engine = match explicit_override {
        Some(eng) => eng,
        None => resolve_active_engine(None, env_vars).ok()?.active_engine,
    };
    let res = if cmd == "rpc" {
        rpc::run_rpc_stdio_interactive(rest, env_vars, engine)
    } else {
        mcp::run_mcp_stdio_interactive(rest, env_vars, engine)
    };
    Some(match res {
        Ok(code) => code,
        Err(err) => {
            drop(io::stderr().write_all(format!("{err}\n").as_bytes()));
            1
        }
    })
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
    explicit_override: Option<ContainerEngine>,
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
    let resolved_cfg = match resolve_active_engine(explicit_override, env_vars) {
        Ok(cfg) => cfg,
        Err(msg) => {
            return CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("xsim doctor config failed: {msg}\n"),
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
    let Ok(oci_pin) = OciImagePin::parse_toml(PINNED_OCI_TOML) else {
        return CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: "invalid embedded pins/oci.toml\n".to_owned(),
        };
    };
    match build_doctor_report(
        &paths,
        &manifest,
        &oci_pin,
        &resolved_cfg,
        explicit_override,
    ) {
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
    oci_pin: &OciImagePin,
    resolved_cfg: &ResolvedEngineConfig,
    explicit_override: Option<ContainerEngine>,
) -> Result<DoctorReport, &'static str> {
    let budget = BootBudget::default();
    let engine = resolved_cfg.active_engine;
    let viewer = ViewerConfig {
        serve_socket: paths.state_dir.join("serve.sock"),
        gpud_socket: paths.state_dir.join("gpud.sock"),
        present_mode: PresentMode::ZeroCopyDmaBuf,
        fps_tier: TargetFpsTier::Expected60,
        window_title: "xsim".to_owned(),
    };
    let pinned_oci_ref = oci_pin.pinned_ref();
    let container = OciContainerSpec {
        engine,
        image: pinned_oci_ref.clone(),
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
    let probe = probe_host_engines();
    let selection = resolve_engine(explicit_override, resolved_cfg.configured_engine, probe);
    let install_plan = install_plan_for_distro(detect_host_distro());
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
        pinned_oci_ref,
        pinned_oci_digest: oci_pin.digest.clone(),
        config_path: resolved_cfg
            .config_path
            .as_ref()
            .map(|p| p.display().to_string()),
        configured_engine: resolved_cfg
            .configured_engine
            .map(|eng| eng.as_str().to_owned()),
        engine_probe: probe,
        engine_selection: setup::selection_label(selection),
        install_plan,
        state_fs_type: probe_filesystem_type(&paths.state_dir),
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
    stdin_bytes: Option<&[u8]>,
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
        stdin_bytes: stdin_bytes.map(<[u8]>::to_vec),
    };
    let res = execute_simctl(&parsed, &ctx);
    if let Some(raw_bytes) = res.raw_stdout
        && let Err(err) = io::stdout().lock().write_all(&raw_bytes)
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

/// Host-only helpers that are not Apple `simctl` verbs (`xsim internal frontmost <udid>`).
fn handle_internal(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
) -> CliOutcome {
    let usage = |msg: &str| CliOutcome {
        exit_code: EXIT_USAGE,
        stdout: String::new(),
        stderr: format!("{msg}\nusage: xsim internal frontmost <udid>\n"),
    };
    let Some((verb, rest)) = args.split_first() else {
        return usage("xsim internal: missing subcommand");
    };
    if verb != "frontmost" {
        return usage(&format!("xsim internal: unknown subcommand `{verb}`"));
    }
    let [udid] = rest else {
        return usage("xsim internal frontmost: expected exactly one <udid>");
    };
    let paths = match XsimPaths::from_env_map(env_vars) {
        Ok(p) => p,
        Err(err) => {
            return CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("xsim internal path error: {err}\n"),
            };
        }
    };
    let ctx = SimctlContext {
        paths,
        engine,
        env_vars: env_vars.clone(),
        stdin_bytes: None,
    };
    let res = xsim_simctl::exec_frontmost(&ctx, udid);
    CliOutcome {
        exit_code: res.exit_code,
        stdout: res.stdout,
        stderr: res.stderr,
    }
}

fn handle_serve(args: &[String], env_vars: &BTreeMap<String, String>) -> CliOutcome {
    let parsed =
        xsim_serve::auth::ServeOptions::from_args_and_lookup(args.iter().cloned(), |key| {
            env_vars.get(key).cloned()
        });
    match parsed {
        Ok((cfg, opts)) => match xsim_serve::server::run_foreground_with_options(
            &cfg,
            opts,
            &mut io::stdout().lock(),
        ) {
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
        Ok(cfg) => match xsim_viewer::run_viewer(&cfg, &mut io::stdout().lock()) {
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
