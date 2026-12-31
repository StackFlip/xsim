#![forbid(unsafe_code)]
//! `xsim` CLI dispatcher (`simctl`, `version --json`, `doctor --json`, `compat`, `gateway`, `serve`, `viewer`, and `gpud`).

mod compat;
mod device_set;
mod file_watches;
mod gateway;
pub mod mcp;
mod mcp_setup;
pub mod rpc;
mod setup;
#[cfg(test)]
#[path = "../../xsim-runtime/src/test_support.rs"]
mod test_support;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{self, BufRead, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use xsim_core::config::{XsimConfig, resolve_config_path};
use xsim_core::env::{PathError, XsimPaths};
use xsim_core::oci_pin::OciImagePin;
use xsim_core::pins::ForkManifest;
use xsim_runtime::{
    BootBudget, ContainerEngine, EngineInstallPlan, EngineProbe, OciContainerSpec,
    check_oci_image_present, detect_host_distro, discover_prepared_runtimes,
    guest_abi::{AbiGuestArch, AbiHostArch},
    host_check::{HostCpu, HostProblem, check_image_platform},
    install_plan_for_distro,
    onboarding::{EngineDiagnostics, ProbeScope, diagnose_engines},
    probe_filesystem_type, resolve_engine,
};
use xsim_serve::{FRAME_MAGIC, VideoCodec};
use xsim_simctl::execute::{SimctlContext, execute_simctl, execute_simctl_streaming, refuse};
use xsim_simctl::runtime_cmd::is_outdated_runtime;
use xsim_simctl::session::{SessionState, inspect_session_state};
use xsim_simctl::store::{SessionRecord, StoredDevice, load_device_set, load_session_record};
use xsim_simctl::{SimctlParseError, parse_simctl_args, simctl_command_streams_stdio};
use xsim_viewer::{PresentMode, TargetFpsTier, VIEWER_USAGE, ViewerConfig};

/// Standard BSD `EX_USAGE` exit code for malformed CLI arguments or flags.
pub const EXIT_USAGE: i32 = 64;
/// Maximum simctl stdin payload, before the one-byte overflow probe.
pub const MAX_STDIN_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_GPUD_ASYNC_QUEUE_DEPTH: u8 = 4;
const XSIM_USAGE: &str = "usage: xsim [--engine podman|docker] <version|doctor|setup|compat|simctl|rpc|mcp|gateway|gpud|serve|viewer> [args]";
const DOCTOR_USAGE: &str = "usage: xsim doctor [--json] [--engine podman|docker]";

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
struct DoctorCheck {
    id: &'static str,
    ok: bool,
    status: &'static str,
    summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    remediation: Option<String>,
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
    prepared_runtimes_count: usize,
    /// Identifiers of the runtimes that `xsim setup --refresh-runtimes` would prepare again.
    outdated_runtimes: Vec<String>,
    checks: Vec<DoctorCheck>,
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
    match CliInvocation::parse(args, env_vars) {
        Ok(invocation) => invocation.run(stdin_bytes),
        Err(outcome) => outcome,
    }
}

/// A command with global flags resolved before selecting its input source.
#[derive(Debug)]
pub struct CliInvocation<'a> {
    cmd: String,
    rest: Vec<String>,
    env_vars: Cow<'a, BTreeMap<String, String>>,
    engine: Option<ContainerEngine>,
}

impl<'a> CliInvocation<'a> {
    /// Resolve global arguments and engine overrides without reading stdin.
    ///
    /// # Errors
    /// Returns a diagnostic outcome for invalid flags or a missing command.
    pub fn parse(
        args: &[String],
        env_vars: &'a BTreeMap<String, String>,
    ) -> Result<Self, CliOutcome> {
        let usage = |msg: String| CliOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: format!("{msg}\n"),
        };
        let (cli_override, args) = extract_engine_flag(args).map_err(usage)?;
        let engine = resolve_env_engine_override(cli_override, env_vars).map_err(usage)?;
        let mut args = args.into_iter();
        let Some(cmd) = args.next() else {
            return Err(CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{XSIM_USAGE}\n"),
            });
        };
        let mut rest: Vec<String> = args.collect();
        let mut env_vars = Cow::Borrowed(env_vars);
        if cmd == "simctl" {
            let changed = device_set::take_options(&mut rest, &env_vars);
            let changed = changed.map_err(|err| refused(&err, &[], &env_vars))?;
            env_vars = changed.map_or(env_vars, Cow::Owned);
        }
        Ok(Self {
            cmd,
            rest,
            env_vars,
            engine,
        })
    }

    /// Whether the resolved simctl command consumes a payload on stdin.
    #[must_use]
    pub fn reads_simctl_stdin(&self) -> bool {
        self.cmd == "simctl" && xsim_simctl::simctl_command_reads_stdin(&self.rest)
    }

    /// Dispatch with an optional captured payload.
    #[must_use]
    pub fn run(&self, stdin_bytes: Option<&[u8]>) -> CliOutcome {
        if self.cmd == "simctl"
            && stdin_bytes.is_some_and(|data| data.len() as u64 > MAX_STDIN_BYTES)
        {
            return CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: "simctl stdin error: input exceeds 4 MiB limit\n".to_owned(),
            };
        }
        dispatch_subcommand(
            &self.cmd,
            &self.rest,
            &self.env_vars,
            self.engine,
            stdin_bytes,
        )
    }
}

fn dispatch_subcommand(
    cmd: &str,
    rest: &[String],
    env_vars: &BTreeMap<String, String>,
    explicit_override: Option<ContainerEngine>,
    stdin_bytes: Option<&[u8]>,
) -> CliOutcome {
    match cmd {
        "--help" | "-h" | "help" => handle_top_level_help(),
        "--version" | "-V" | "version" => handle_version(rest),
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
        "gateway" => {
            resolve_and_run_with_engine(rest, env_vars, explicit_override, gateway::handle_gateway)
        }
        "internal" => {
            resolve_and_run_with_engine(rest, env_vars, explicit_override, |r, e, eng| {
                handle_internal(r, e, eng)
            })
        }
        "serve" => handle_serve(rest, env_vars),
        "viewer" => handle_viewer(rest, env_vars),
        "gpud" => handle_gpud(rest, env_vars),
        _ => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("unknown xsim subcommand: {cmd}\n"),
        },
    }
}

fn handle_top_level_help() -> CliOutcome {
    let text = format!(
        "{XSIM_USAGE}\n\n\
         Subcommands:\n\
         \x20 version   Print xsim version, milestone, and pinned fork summary\n\
         \x20 doctor    Verify container engine, OCI image, runtimes, and /dev/fuse\n\
         \x20 setup     Configure engine (--persist), install (--apply), or pull OCI image (--pull)\n\
         \x20 simctl    Apple xcrun simctl-compatible CLI\n\
         \x20 viewer    Native Vulkan desktop simulator viewer\n\
         \x20 serve     Headless H.264/MJPEG streamer + WebSocket input\n\
         \x20 gpud      Host Metal-on-Vulkan bridge daemon\n\
         \x20 rpc/mcp   JSON-RPC and MCP stdio automation servers\n\
         \x20 gateway   Lends this computer's simulators to T3 Code (Simlock protocol)\n\
         \x20 compat    iOS framework compatibility and audit tools\n\n\
         Options:\n\
         \x20 -h, --help      Show this help message\n\
         \x20 -V, --version   Show version information\n\
         \x20 --engine <eng>  Override container engine (podman or docker)\n"
    );
    CliOutcome {
        exit_code: 0,
        stdout: text,
        stderr: String::new(),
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
    CliInvocation::parse(args, env_vars)
        .ok()?
        .try_run_streaming_stdio()
}

impl CliInvocation<'_> {
    /// Serve RPC, MCP, or streaming `simctl` / `setup` commands interactively, returning exit code when handled.
    #[must_use]
    pub fn try_run_streaming_stdio(&self) -> Option<i32> {
        let is_slow_setup = |arg: &String| arg == "--pull" || arg == "--refresh-runtimes";
        if self.cmd == "setup" && self.rest.iter().any(is_slow_setup) {
            return Some(self.run_streaming_setup());
        }
        if self.cmd == "simctl" && simctl_command_streams_stdio(&self.rest) {
            return Some(self.run_streaming_simctl());
        }
        if self.cmd == "mcp"
            && let [setup, args @ ..] = self.rest.as_slice()
            && setup == "setup"
        {
            let stdin = io::stdin();
            let mut answers = stdin.is_terminal().then(|| stdin.lock());
            let answers = answers.as_mut().map(|input| input as &mut dyn BufRead);
            let out = &mut io::stdout();
            return Some(mcp_setup::run(args, &self.env_vars, answers, out));
        }
        if !matches!(self.cmd.as_str(), "rpc" | "mcp") {
            return None;
        }
        let engine = match self.engine {
            Some(eng) => eng,
            None => {
                resolve_active_engine(None, &self.env_vars)
                    .ok()?
                    .active_engine
            }
        };
        let res = if self.cmd == "rpc" {
            rpc::run_rpc_stdio_interactive(&self.rest, &self.env_vars, engine)
        } else {
            mcp::run_mcp_stdio_interactive(&self.rest, &self.env_vars, engine)
        };
        Some(match res {
            Ok(code) => code,
            Err(err) => {
                drop(io::stderr().write_all(format!("{err}\n").as_bytes()));
                1
            }
        })
    }

    fn run_streaming_setup(&self) -> i32 {
        let Ok(oci_pin) = OciImagePin::parse_toml(PINNED_OCI_TOML) else {
            drop(io::stderr().write_all(b"invalid embedded pins/oci.toml\n"));
            return 1;
        };
        let outcome = setup::handle_setup_with_progress(
            &self.rest,
            &self.env_vars,
            self.engine,
            &oci_pin,
            &mut |line| {
                let mut err = io::stderr().lock();
                drop(err.write_all(line.as_bytes()));
                drop(err.write_all(b"\n"));
                drop(err.flush());
            },
        );
        if !outcome.stdout.is_empty() {
            let mut out = io::stdout().lock();
            if out.write_all(outcome.stdout.as_bytes()).is_err() || out.flush().is_err() {
                return 1;
            }
        }
        if !outcome.stderr.is_empty() {
            let mut err = io::stderr().lock();
            drop(err.write_all(outcome.stderr.as_bytes()));
            drop(err.flush());
        }
        outcome.exit_code
    }

    fn run_streaming_simctl(&self) -> i32 {
        let parsed = match parse_simctl_args(&self.rest) {
            Ok(cmd) => cmd,
            // Never here: a command that isn't understood doesn't stream.
            Err(err) => {
                let refused = err.outcome();
                drop(io::stderr().write_all(refused.stderr.as_bytes()));
                return refused.exit_code;
            }
        };
        let engine = match self.engine {
            Some(eng) => eng,
            None => match resolve_active_engine(None, &self.env_vars) {
                Ok(cfg) => cfg.active_engine,
                Err(msg) => {
                    drop(io::stderr().write_all(format!("config error: {msg}\n").as_bytes()));
                    return 1;
                }
            },
        };
        let paths = match XsimPaths::from_env_map(&self.env_vars) {
            Ok(p) => p,
            Err(err) => {
                drop(io::stderr().write_all(format!("simctl path error: {err}\n").as_bytes()));
                return 1;
            }
        };
        let ctx = SimctlContext {
            paths,
            engine,
            env_vars: self.env_vars.clone().into_owned(),
            stdin_bytes: None,
        };
        let res = execute_simctl_streaming(&parsed, &ctx);
        if let Some(raw_bytes) = res.raw_stdout
            && io::stdout().lock().write_all(&raw_bytes).is_err()
        {
            return 1;
        }
        if !res.stdout.is_empty() {
            let mut out = io::stdout().lock();
            if out.write_all(res.stdout.as_bytes()).is_err() || out.flush().is_err() {
                return 1;
            }
        }
        if !res.stderr.is_empty() {
            let mut err = io::stderr().lock();
            drop(err.write_all(res.stderr.as_bytes()));
            drop(err.flush());
        }
        res.exit_code
    }
}

fn extract_engine_flag(args: &[String]) -> Result<(Option<ContainerEngine>, Vec<String>), String> {
    let mut engine = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let raw = if let Some(raw) = arg.strip_prefix("--engine=") {
            raw
        } else if arg == "--engine" {
            args.next().ok_or_else(|| {
                "missing value after --engine (expected podman or docker)".to_owned()
            })?
        } else {
            if rest.is_empty()
                && arg.starts_with('-')
                && !matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V")
            {
                return Err(format!("unknown xsim flag: {arg}"));
            }
            rest.push(arg.clone());
            // After the simctl verb, every argument belongs to simctl or its guest.
            if matches!(rest.as_slice(), [cmd, _] if cmd == "simctl") {
                rest.extend_from_slice(args.as_slice());
                break;
            }
            continue;
        };
        engine = Some(ContainerEngine::parse_name(raw).map_err(|err| err.to_string())?);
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
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        return CliOutcome {
            exit_code: 0,
            stdout: format!("{DOCTOR_USAGE}\n"),
            stderr: String::new(),
        };
    }
    let json = matches!(args, [flag] if flag == "--json");
    if !args.is_empty() && !json {
        return CliOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: format!("{DOCTOR_USAGE}\n"),
        };
    }
    let Ok(paths) = XsimPaths::from_env_map(env_vars) else {
        return doctor_err("xsim doctor path resolution failed");
    };
    let resolved_cfg = match resolve_active_engine(explicit_override, env_vars) {
        Ok(cfg) => cfg,
        Err(msg) => return doctor_err(&format!("xsim doctor config failed: {msg}")),
    };
    let Ok(manifest) = ForkManifest::parse_toml(PINNED_FORKS_TOML) else {
        return doctor_err("invalid embedded pins/forks.toml");
    };
    let Ok(oci_pin) = OciImagePin::parse_toml(PINNED_OCI_TOML) else {
        return doctor_err("invalid embedded pins/oci.toml");
    };
    let scope = if json {
        ProbeScope::All
    } else {
        ProbeScope::Only(resolved_cfg.active_engine)
    };
    match build_doctor_report(
        scope,
        &paths,
        &manifest,
        &oci_pin,
        &resolved_cfg,
        explicit_override,
        env_vars,
    ) {
        Ok(report) if json => json_ok(&report),
        Ok(report) => CliOutcome {
            exit_code: 0,
            stdout: format_doctor_text(&report),
            stderr: String::new(),
        },
        Err(msg) => doctor_err(msg),
    }
}

fn doctor_err(msg: &str) -> CliOutcome {
    CliOutcome {
        exit_code: 1,
        stdout: String::new(),
        stderr: format!("{msg}\n"),
    }
}

fn build_doctor_report(
    scope: ProbeScope,
    paths: &XsimPaths,
    manifest: &ForkManifest,
    oci_pin: &OciImagePin,
    resolved_cfg: &ResolvedEngineConfig,
    explicit_override: Option<ContainerEngine>,
    env_vars: &BTreeMap<String, String>,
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
    let diagnostics = diagnose_engines(env_vars, scope);
    let probe = diagnostics.availability();
    let selection = resolve_engine(explicit_override, resolved_cfg.configured_engine, probe);
    let install_plan = install_plan_for_distro(detect_host_distro());
    let host = HostCpu::detect().map_err(|_| "xsim doctor cannot read the host's address space")?;
    let (checks, prepared_runtimes_count) =
        collect_doctor_checks(paths, engine, oci_pin, &diagnostics, host, env_vars);
    let ok = checks.iter().all(|c| c.ok);
    Ok(DoctorReport {
        ok,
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
        prepared_runtimes_count,
        outdated_runtimes: outdated_runtimes(paths, oci_pin, env_vars),
        checks,
        codecs: [
            format!("{:?}", VideoCodec::AvccH264),
            format!("{:?}", VideoCodec::Mjpeg),
        ],
    })
}

/// The runtimes to prepare again. An unreadable folder has none here: the `xsim_runtime` check reports it.
fn outdated_runtimes(
    paths: &XsimPaths,
    oci_pin: &OciImagePin,
    env_vars: &BTreeMap<String, String>,
) -> Vec<String> {
    let image = xsim_simctl::session::active_image(env_vars, &oci_pin.pinned_ref());
    let runtimes = discover_prepared_runtimes(&paths.runtimes_dir).unwrap_or_default();
    let outdated = runtimes
        .into_iter()
        .filter(|rt| is_outdated_runtime(rt, &image));
    outdated.map(|rt| rt.runtime_identifier).collect()
}

fn collect_doctor_checks(
    paths: &XsimPaths,
    engine: ContainerEngine,
    oci_pin: &OciImagePin,
    diagnostics: &EngineDiagnostics,
    host: HostCpu,
    env_vars: &BTreeMap<String, String>,
) -> (Vec<DoctorCheck>, usize) {
    let engine_check = doctor_engine_check(engine, diagnostics);
    let pinned_ref = oci_pin.pinned_ref();
    let image_check = match check_image_platform(host.arch, &oci_pin.platform) {
        Ok(()) => doctor_image_check(engine, &pinned_ref, engine_check.ok, env_vars),
        // Pulling it would not help.
        Err(problem) => host_problem_check("oci_runtime_image", &problem, false),
    };
    let (runtime_check, rt_count) = doctor_runtime_check(
        &paths.runtimes_dir,
        &xsim_simctl::session::active_image(env_vars, &pinned_ref),
    );
    let fuse_check = doctor_fuse_check(env_vars);
    let mut checks = vec![engine_check, image_check, runtime_check, fuse_check];
    checks.extend(file_watches::check());
    if host.arch == AbiHostArch::Aarch64 {
        checks.push(doctor_x86_64_guest_check(host, &paths.runtimes_dir));
    }
    (checks, rt_count)
}

fn host_problem_check(id: &'static str, problem: &HostProblem, ok: bool) -> DoctorCheck {
    DoctorCheck {
        id,
        ok,
        status: if ok { "warn" } else { "fail" },
        summary: problem.to_string(),
        remediation: Some(problem.remediation().to_owned()),
    }
}

/// Whether an ARM64 host can run `x86_64` simulators. When it cannot, that is a failure only if one is prepared.
fn doctor_x86_64_guest_check(host: HostCpu, runtimes_dir: &Path) -> DoctorCheck {
    match host.check_guest(AbiGuestArch::X86_64) {
        Ok(()) => DoctorCheck {
            id: "x86_64_simulators",
            ok: true,
            status: "ok",
            summary: format!(
                "the kernel has what translating x86_64 simulators needs ({}-byte pages, {}-bit addresses)",
                host.page_bytes, host.address_bits
            ),
            remediation: None,
        },
        Err(problem) => {
            let prepared = discover_prepared_runtimes(runtimes_dir).is_ok_and(|runtimes| {
                runtimes
                    .iter()
                    .any(|rt| rt.manifest.simulator_arch == AbiGuestArch::X86_64)
            });
            host_problem_check("x86_64_simulators", &problem, !prepared)
        }
    }
}

fn doctor_engine_check(engine: ContainerEngine, diagnostics: &EngineDiagnostics) -> DoctorCheck {
    let result = match engine {
        ContainerEngine::Podman => &diagnostics.podman,
        ContainerEngine::Docker => &diagnostics.docker,
    };
    let warning = diagnostics.warning();
    if let Err(err) = result {
        return DoctorCheck {
            id: "container_engine",
            ok: false,
            status: "fail",
            summary: warning.unwrap_or_else(|| err.clone()),
            remediation: Some("Check the engine and retry `xsim doctor`".to_owned()),
        };
    }
    let suffix = warning.map_or_else(String::new, |w| format!("; {w}"));
    if result == &Ok(true) {
        return DoctorCheck {
            id: "container_engine",
            ok: true,
            status: if suffix.is_empty() { "ok" } else { "warn" },
            summary: format!("{} is available{suffix}", engine.as_str()),
            remediation: None,
        };
    }
    let remediation = match engine {
        ContainerEngine::Podman => {
            "Install rootless podman with `xsim setup --apply --persist` or pass `--engine docker`"
        }
        ContainerEngine::Docker => {
            "Start the docker daemon or switch to rootless podman (`xsim setup --engine podman --persist`)"
        }
    };
    DoctorCheck {
        id: "container_engine",
        ok: false,
        status: "fail",
        summary: format!("{} is not available or reachable{suffix}", engine.as_str()),
        remediation: Some(remediation.to_owned()),
    }
}

fn doctor_image_check(
    engine: ContainerEngine,
    pinned_oci_ref: &str,
    engine_ok: bool,
    env_vars: &BTreeMap<String, String>,
) -> DoctorCheck {
    if !engine_ok {
        return DoctorCheck {
            id: "oci_runtime_image",
            ok: false,
            status: "fail",
            summary: format!("cannot verify {pinned_oci_ref} without {}", engine.as_str()),
            remediation: Some(format!(
                "Install/start {} and run `xsim setup --pull --engine {}`",
                engine.as_str(),
                engine.as_str()
            )),
        };
    }
    match check_oci_image_present(engine, pinned_oci_ref, env_vars) {
        Ok(true) => DoctorCheck {
            id: "oci_runtime_image",
            ok: true,
            status: "ok",
            summary: format!("cached locally: {pinned_oci_ref}"),
            remediation: None,
        },
        Ok(false) => DoctorCheck {
            id: "oci_runtime_image",
            ok: false,
            status: "fail",
            summary: format!("pinned runtime image missing locally: {pinned_oci_ref}"),
            remediation: Some(format!(
                "Run `xsim setup --pull --engine {}` (or `{} pull {pinned_oci_ref}`)",
                engine.as_str(),
                engine.as_str()
            )),
        },
        Err(err) => DoctorCheck {
            id: "oci_runtime_image",
            ok: false,
            status: "fail",
            summary: format!("failed checking runtime image: {err}"),
            remediation: Some(format!(
                "Run `xsim setup --pull --engine {}`",
                engine.as_str()
            )),
        },
    }
}

fn doctor_runtime_check(runtimes_dir: &Path, image: &str) -> (DoctorCheck, usize) {
    match discover_prepared_runtimes(runtimes_dir) {
        Ok(runtimes) if !runtimes.is_empty() => {
            let versions: Vec<&str> = runtimes
                .iter()
                .map(|rt| rt.manifest.runtime_version.as_str())
                .collect();
            let count = runtimes.len();
            let outdated = runtimes.iter().any(|rt| rt.manifest.image != image);
            let cache_hint = runtimes
                .iter()
                .find_map(|rt| xsim_runtime::shared_cache_hint(&rt.prepared_dir, &rt.manifest));
            (
                DoctorCheck {
                    id: "xsim_runtime",
                    ok: true,
                    status: if cache_hint.is_some() { "warn" } else { "ok" },
                    summary: format!(
                        "{count} prepared runtime(s) in {} ({})",
                        runtimes_dir.display(),
                        versions.join(", ")
                    ),
                    remediation: cache_hint
                        .or_else(|| outdated.then_some(setup::OUTDATED_RUNTIME_HINT))
                        .map(str::to_owned),
                },
                count,
            )
        }
        Ok(_) => (
            DoctorCheck {
                id: "xsim_runtime",
                ok: false,
                status: "fail",
                summary: format!("no prepared runtimes found in {}", runtimes_dir.display()),
                remediation: Some(format!(
                    "Download a simulator DMG (`xtoolbox apple download <ver> --kind simulator`) and prepare it with `xsim simctl runtime add <dmg>` into XSIM_RUNTIMES_DIR={}",
                    runtimes_dir.display()
                )),
            },
            0,
        ),
        Err(err) => (
            DoctorCheck {
                id: "xsim_runtime",
                ok: false,
                status: "fail",
                summary: format!("failed scanning {}: {err}", runtimes_dir.display()),
                remediation: Some(format!(
                    "Verify permissions and prepared-manifest.json files under {}",
                    runtimes_dir.display()
                )),
            },
            0,
        ),
    }
}

fn doctor_fuse_check(env_vars: &BTreeMap<String, String>) -> DoctorCheck {
    let fuse_path = env_vars
        .get("XSIM_FUSE_DEVICE")
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| Path::new("/dev/fuse"), Path::new);
    if fuse_path.exists() {
        return DoctorCheck {
            id: "dev_fuse",
            ok: true,
            status: "ok",
            summary: format!("{} is available", fuse_path.display()),
            remediation: None,
        };
    }
    DoctorCheck {
        id: "dev_fuse",
        ok: false,
        status: "fail",
        summary: format!("{} is missing", fuse_path.display()),
        remediation: Some(
            "Ensure the Linux FUSE kernel driver is loaded (`sudo modprobe fuse`) and /dev/fuse is accessible"
                .to_owned(),
        ),
    }
}

fn format_doctor_text(report: &DoctorReport) -> String {
    let status_word = if report.ok { "READY" } else { "NOT READY" };
    let mut lines = vec![format!(
        "xsim doctor: {status_word} (engine={}, runtimes_dir={}, state_dir={})",
        report.container_engine, report.runtimes_dir, report.state_dir
    )];
    for check in &report.checks {
        let badge = match (check.ok, check.status) {
            (true, "warn") => "WARN",
            (true, _) => "OK",
            (false, _) => "FAIL",
        };
        lines.push(format!("[{badge}] {}: {}", check.id, check.summary));
        if let Some(fix) = &check.remediation {
            lines.push(format!("  fix: {fix}"));
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn refused(
    err: &SimctlParseError,
    args: &[String],
    env_vars: &BTreeMap<String, String>,
) -> CliOutcome {
    let outcome = match XsimPaths::from_env_map(env_vars) {
        Ok(paths) => refuse(err, args, &paths),
        Err(_) => err.outcome(),
    };
    CliOutcome {
        exit_code: outcome.exit_code,
        stdout: outcome.stdout,
        stderr: outcome.stderr,
    }
}

fn handle_simctl(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    engine: ContainerEngine,
    stdin_bytes: Option<&[u8]>,
) -> CliOutcome {
    let parsed = match parse_simctl_args(args) {
        Ok(cmd) => cmd,
        Err(err) => return refused(&err, args, env_vars),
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
        stderr: format!(
            "{msg}\nusage: xsim internal frontmost <udid> | xsim internal probe-nvenc\n"
        ),
    };
    let Some((verb, rest)) = args.split_first() else {
        return usage("xsim internal: missing subcommand");
    };
    if verb == "probe-nvenc" {
        if !rest.is_empty() {
            return usage("xsim internal probe-nvenc: unexpected extra arguments");
        }
        return match xsim_serve::codec_ffi::nvenc::probe_nvenc_in_process() {
            Ok(line) => CliOutcome {
                exit_code: 0,
                stdout: format!("{line}\n"),
                stderr: String::new(),
            },
            Err(err) => CliOutcome {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("nvenc probe failed: {err}\n"),
            },
        };
    }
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

fn handle_viewer(args: &[String], env_vars: &BTreeMap<String, String>) -> CliOutcome {
    // The viewer already emits JSON by default. Accept an explicit output flag here.
    let filtered: Vec<_> = args
        .iter()
        .filter(|arg| *arg != "--json")
        .cloned()
        .collect();
    let resolved = match resolve_viewer_args(&filtered, env_vars) {
        Ok(viewer_args) => viewer_args,
        Err(outcome) => return outcome,
    };
    let mut output = Vec::new();
    match xsim_viewer::parse_viewer_args(&resolved) {
        Ok(cfg) => match xsim_viewer::run_viewer(&cfg, &mut output) {
            Ok(_) => CliOutcome {
                exit_code: 0,
                stdout: String::from_utf8_lossy(&output).into_owned(),
                stderr: String::new(),
            },
            Err(err) => viewer_err(&err),
        },
        Err(msg) if msg == VIEWER_USAGE => CliOutcome {
            exit_code: 0,
            stdout: format!("{msg}\n"),
            stderr: String::new(),
        },
        Err(msg) => CliOutcome {
            exit_code: EXIT_USAGE,
            stdout: String::new(),
            stderr: format!("xsim viewer error: {msg}\n"),
        },
    }
}

fn viewer_err(msg: &str) -> CliOutcome {
    CliOutcome {
        exit_code: 1,
        stdout: String::new(),
        stderr: format!("xsim viewer error: {msg}\n"),
    }
}

fn viewer_usage_err(msg: &str) -> CliOutcome {
    CliOutcome {
        exit_code: EXIT_USAGE,
        stdout: String::new(),
        stderr: format!("xsim viewer error: {msg}\n"),
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum ViewerSourceMode {
    #[default]
    AutoBooted,
    ExplicitShm,
    HeadlessBench,
}

#[derive(Default)]
struct ViewerFlagPresence {
    source: ViewerSourceMode,
    has_serve: bool,
    has_gpud: bool,
}

fn viewer_flag_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "--shm-path"
            | "--gpud-socket"
            | "--display-id"
            | "--serve-socket"
            | "--serve-http"
            | "--backend"
            | "--fps-tier"
            | "--present-mode"
            | "--width"
            | "--height"
            | "--screenshot-dir"
            | "--headless-bench"
            | "--exit-after-frames"
            | "--exit-after-ms"
            | "--report-json"
    )
}

fn resolve_viewer_args(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
) -> Result<Vec<String>, CliOutcome> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(args.to_vec());
    }
    let (target, mut stripped, flags) =
        parse_viewer_target(args).map_err(|msg| viewer_usage_err(&msg))?;
    if flags.source != ViewerSourceMode::AutoBooted {
        if target.is_some() {
            return Err(viewer_usage_err(
                "positional device target cannot be combined with --shm-path or --headless-bench",
            ));
        }
        return Ok(stripped);
    }
    let (_, record) =
        select_booted_viewer_device(target.as_deref(), env_vars).map_err(|msg| viewer_err(&msg))?;
    stripped.push("--shm-path".to_owned());
    stripped.push(record.socket_dir.join("frames.shm").display().to_string());
    if !flags.has_serve {
        stripped.push("--serve-socket".to_owned());
        stripped.push(record.socket_dir.join("serve.sock").display().to_string());
    }
    if !flags.has_gpud {
        stripped.push("--gpud-socket".to_owned());
        stripped.push(record.socket_dir.join("gpud.sock").display().to_string());
    }
    Ok(stripped)
}

fn parse_viewer_target(
    args: &[String],
) -> Result<(Option<String>, Vec<String>, ViewerFlagPresence), String> {
    let mut target: Option<String> = None;
    let mut stripped = Vec::with_capacity(args.len());
    let mut flags = ViewerFlagPresence::default();
    let mut idx = 0_usize;
    while let Some(arg) = args.get(idx) {
        if arg.starts_with('-') {
            match arg.as_str() {
                "--shm-path" => flags.source = ViewerSourceMode::ExplicitShm,
                "--headless-bench" => flags.source = ViewerSourceMode::HeadlessBench,
                "--serve-socket" | "--serve-http" => flags.has_serve = true,
                "--gpud-socket" => flags.has_gpud = true,
                _ => {}
            }
            stripped.push(arg.clone());
            if viewer_flag_takes_value(arg) {
                idx = idx.saturating_add(1);
                if let Some(val) = args.get(idx) {
                    stripped.push(val.clone());
                }
            }
        } else if target.is_none() {
            target = Some(arg.clone());
        } else {
            return Err(format!("unexpected positional argument `{arg}`"));
        }
        idx = idx.saturating_add(1);
    }
    Ok((target, stripped, flags))
}

fn select_booted_viewer_device(
    target: Option<&str>,
    env_vars: &BTreeMap<String, String>,
) -> Result<(StoredDevice, SessionRecord), String> {
    let paths = XsimPaths::from_env_map(env_vars).map_err(|err| err.to_string())?;
    let set = load_device_set(&paths)?;
    let mut booted = Vec::new();
    for dev in &set.devices {
        if let Some(record) = load_session_record(&paths, &dev.udid)?
            && inspect_session_state(&record) == SessionState::Booted
        {
            booted.push((dev.clone(), record));
        }
    }
    let selector = target.unwrap_or("booted");
    if selector.eq_ignore_ascii_case("booted") {
        return match booted.as_slice() {
            [] => Err(
                "no booted simulator found; run `xsim simctl boot <udid>` or pass `--shm-path <PATH>`"
                    .to_owned(),
            ),
            [_] => booted
                .into_iter()
                .next()
                .ok_or_else(|| "internal error selecting booted simulator".to_owned()),
            many => Err(format!(
                "multiple simulators are booted; pass `<udid>` or `<name>`:\n{}",
                format_booted_devices(many)
            )),
        };
    }
    let matching: Vec<_> = booted
        .iter()
        .filter(|(d, _)| d.udid.eq_ignore_ascii_case(selector) || d.name == selector)
        .cloned()
        .collect();
    match matching.as_slice() {
        [_] => matching
            .into_iter()
            .next()
            .ok_or_else(|| "internal error selecting matching simulator".to_owned()),
        many if many.len() > 1 => Err(format!(
            "multiple booted simulators match `{selector}`; specify a UDID:\n{}",
            format_booted_devices(many)
        )),
        _ => {
            if let Some(dev) = set
                .devices
                .iter()
                .find(|d| d.udid.eq_ignore_ascii_case(selector) || d.name == selector)
            {
                return Err(format!(
                    "device `{selector}` ({}) is not booted; boot it with `xsim simctl boot {}`",
                    dev.udid, dev.udid
                ));
            }
            if booted.is_empty() {
                Err(format!(
                    "no booted simulator matches `{selector}` (no simulators currently booted)"
                ))
            } else {
                Err(format!(
                    "no booted simulator matches `{selector}`; booted simulators:\n{}",
                    format_booted_devices(&booted)
                ))
            }
        }
    }
}

fn format_booted_devices(booted: &[(StoredDevice, SessionRecord)]) -> String {
    booted
        .iter()
        .map(|(d, _)| format!("  {} ({})", d.udid, d.name))
        .collect::<Vec<_>>()
        .join("\n")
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

#[cfg(test)]
mod tests {
    use super::{
        AbiHostArch, BTreeMap, ContainerEngine, DoctorCheck, EngineDiagnostics, HostCpu,
        OciImagePin, PINNED_OCI_TOML, SimctlContext, XsimPaths, collect_doctor_checks,
        extract_engine_flag, run_cli,
    };

    pub(crate) fn stream_context() -> SimctlContext {
        SimctlContext {
            paths: XsimPaths {
                apple_store: "/tmp/unused-apple".into(),
                runtimes_dir: "/tmp/unused-runtimes".into(),
                state_dir: "/tmp/unused-state".into(),
            },
            engine: ContainerEngine::default(),
            env_vars: BTreeMap::new(),
            stdin_bytes: None,
        }
    }

    fn doctor_checks_on(
        host: HostCpu,
        platform: &str,
        runtimes_dir: &std::path::Path,
    ) -> Result<Vec<DoctorCheck>, String> {
        let mut pin = OciImagePin::parse_toml(PINNED_OCI_TOML).map_err(|e| e.to_string())?;
        platform.clone_into(&mut pin.platform);
        let mut paths = stream_context().paths;
        runtimes_dir.clone_into(&mut paths.runtimes_dir);
        let probe = EngineDiagnostics {
            podman: Ok(false),
            docker: Ok(false),
        };
        let engine = ContainerEngine::Podman;
        Ok(collect_doctor_checks(&paths, engine, &pin, &probe, host, &BTreeMap::new()).0)
    }

    fn check<'a>(checks: &'a [DoctorCheck], id: &str) -> Result<&'a DoctorCheck, String> {
        checks
            .iter()
            .find(|c| c.id == id)
            .ok_or_else(|| format!("no {id} check"))
    }

    const ARM64_HOST: HostCpu = HostCpu {
        arch: AbiHostArch::Aarch64,
        page_bytes: 4096,
        address_bits: 48,
    };

    #[test]
    fn doctor_checks_of_an_x86_64_host_do_not_mention_translation() -> Result<(), String> {
        let host = HostCpu {
            arch: AbiHostArch::X86_64,
            page_bytes: 4096,
            address_bits: 47,
        };
        let checks = doctor_checks_on(
            host,
            "linux/amd64",
            std::path::Path::new("/tmp/unused-runtimes"),
        )?;
        let ids: Vec<_> = checks.iter().map(|c| c.id).collect();
        assert_eq!(
            ids,
            [
                "container_engine",
                "oci_runtime_image",
                "xsim_runtime",
                "dev_fuse",
                "file_watches"
            ]
        );
        let image = check(&checks, "oci_runtime_image")?;
        assert!(image.summary.contains("without podman"), "{image:?}");
        Ok(())
    }

    #[test]
    fn doctor_names_the_missing_arm64_image_instead_of_suggesting_a_pull() -> Result<(), String> {
        let none = std::path::Path::new("/tmp/unused-runtimes");
        let checks = doctor_checks_on(ARM64_HOST, "linux/amd64", none)?;
        let image = check(&checks, "oci_runtime_image")?;
        assert!(!image.ok);
        assert!(
            image.summary.contains("linux/amd64 only") && image.summary.contains("linux/arm64")
        );
        assert!(
            image
                .remediation
                .as_ref()
                .is_some_and(|r| !r.contains("--pull"))
        );

        let own = doctor_checks_on(ARM64_HOST, "linux/arm64", none)?;
        let image = check(&own, "oci_runtime_image")?;
        assert!(image.summary.contains("without podman"), "{image:?}");
        assert!(check(&own, "x86_64_simulators")?.ok);
        Ok(())
    }

    #[test]
    fn doctor_fails_on_large_pages_only_with_an_x86_64_runtime() -> Result<(), String> {
        let host = HostCpu {
            page_bytes: 16_384,
            ..ARM64_HOST
        };
        let root =
            std::path::PathBuf::from(format!("/tmp/xsim-doctor-arch-{}", std::process::id()));
        let runtime = root.join("ios/26.5");
        let guest_status = |has_runtime: bool| -> Result<&'static str, String> {
            let checks = doctor_checks_on(host, "linux/arm64", &root)?;
            assert_eq!(check(&checks, "xsim_runtime")?.ok, has_runtime);
            let guest = check(&checks, "x86_64_simulators")?;
            assert_eq!(guest.ok, guest.status == "warn");
            assert!(guest.summary.contains("16384-byte pages"));
            Ok(guest.status)
        };
        assert_eq!(guest_status(false)?, "warn");
        seed_prepared_runtime(&runtime, Some("arm64"))?;
        assert_eq!(guest_status(true)?, "warn");
        seed_prepared_runtime(&runtime, Some("x86_64"))?;
        assert_eq!(guest_status(true)?, "fail");
        // Older manifests do not name the architecture, and all of them are x86_64.
        seed_prepared_runtime(&runtime, None)?;
        assert_eq!(guest_status(true)?, "fail");
        std::fs::remove_dir_all(&root).map_err(|e| e.to_string())
    }

    #[test]
    fn engine_flags_after_guest_commands_are_opaque() -> Result<(), String> {
        for verb in ["spawn", "launch"] {
            let args = [
                "simctl",
                verb,
                "booted",
                "tool",
                "--engine=custom",
                "--engine",
                "docker",
            ]
            .map(str::to_owned);
            let (engine, cleaned) = extract_engine_flag(&args)?;
            assert_eq!(engine, None);
            assert_eq!(cleaned, args);
        }
        Ok(())
    }

    #[test]
    fn buffered_simctl_rejects_oversized_input_before_dispatch() {
        let args = ["simctl", "pbcopy", "booted"].map(str::to_owned);
        let payload = vec![0; 4 * 1024 * 1024 + 1];
        let outcome = super::run_cli_with_stdin(&args, &BTreeMap::new(), Some(&payload));
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.stdout, "");
        assert!(outcome.stderr.contains("exceeds 4 MiB"));
    }

    #[test]
    fn viewer_returns_json_to_the_caller() -> serde_json::Result<()> {
        let args = ["viewer", "--headless-bench", "1", "--json"].map(str::to_owned);
        let outcome = run_cli(&args, &BTreeMap::new());
        assert_eq!(outcome.exit_code, 0, "{}", outcome.stderr);
        let report: serde_json::Value = serde_json::from_str(&outcome.stdout)?;
        assert_eq!(
            report.get("mode").and_then(serde_json::Value::as_str),
            Some("headless-bench")
        );
        Ok(())
    }

    #[test]
    fn top_level_help_and_version_flags_work() -> serde_json::Result<()> {
        for flag in ["--help", "-h", "help"] {
            let out = run_cli(&[flag.to_owned()], &BTreeMap::new());
            assert_eq!(out.exit_code, 0, "flag={flag}: {}", out.stderr);
            assert!(out.stdout.contains("usage: xsim"));
            assert!(out.stdout.contains("doctor"));
            assert!(out.stdout.contains("viewer"));
        }
        for flag in ["--version", "-V"] {
            let out = run_cli(&[flag.to_owned()], &BTreeMap::new());
            assert_eq!(out.exit_code, 0, "flag={flag}: {}", out.stderr);
            assert!(out.stdout.contains("xsim "));
        }
        let ver_json = run_cli(
            &["--version".to_owned(), "--json".to_owned()],
            &BTreeMap::new(),
        );
        assert_eq!(ver_json.exit_code, 0, "{}", ver_json.stderr);
        let parsed: serde_json::Value = serde_json::from_str(&ver_json.stdout)?;
        assert_eq!(parsed["name"], "xsim");
        Ok(())
    }

    fn seed_prepared_runtime(dir: &std::path::Path, arch: Option<&str>) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let mut manifest = serde_json::json!({
            "schema": "xsim-prepared-runtime-v1",
            "engine": "podman",
            "image": "ghcr.io/stackflip/xsim-runtime:v1-dev",
            "runtime_root": dir.join("rt"),
            "runtime_version": "26.5",
            "runtime_build": "23F77",
            "coresim": { "coresim_root": dir.join("cs"), "device_type_name": "iPhone 17e" },
            "catalog": { "catalog_sha256": "c", "entitlements_sha256": "e" },
            "overlay": { "overlay_dir": dir.join("ovl") }
        });
        if let (Some(arch), Some(fields)) = (arch, manifest.as_object_mut()) {
            fields.insert("simulator_arch".to_owned(), arch.into());
        }
        std::fs::write(dir.join("prepared-manifest.json"), manifest.to_string())
            .map_err(|e| e.to_string())
    }

    fn record_shared_cache(
        dir: &std::path::Path,
        checked: &serde_json::Value,
    ) -> Result<(), String> {
        let receipt = dir.join("prepared-manifest.json");
        let text = std::fs::read_to_string(&receipt).map_err(|e| e.to_string())?;
        let mut manifest: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| e.to_string())?;
        manifest["dyld_cache"] = serde_json::json!({
            "path": dir.join("dyld-cache"),
            "verified_against_runtime": { "checked": checked }
        });
        std::fs::write(receipt, manifest.to_string()).map_err(|e| e.to_string())
    }

    fn setup_mock_doctor_env(root: &std::path::Path) -> Result<BTreeMap<String, String>, String> {
        let bin_dir = root.join("bin");
        let rt_dir = root.join("runtimes/ios/26.5");
        let state_dir = root.join("state");
        let fuse_file = root.join("dev-fuse");
        std::fs::create_dir_all(&bin_dir).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&state_dir).map_err(|e| e.to_string())?;
        std::fs::write(&fuse_file, b"").map_err(|e| e.to_string())?;
        seed_prepared_runtime(&rt_dir, None)?;
        let podman = bin_dir.join("podman");
        std::fs::write(
            &podman,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\nif [ \"$1\" = \"image\" ] && [ \"$2\" = \"exists\" ]; then exit 0; fi\nexit 1\n",
        )
        .map_err(|e| e.to_string())?;
        crate::test_support::make_executable(&podman).map_err(|e| e.to_string())?;
        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), bin_dir.display().to_string());
        env.insert(
            "XSIM_APPLE_STORE".to_owned(),
            root.join("apple").display().to_string(),
        );
        env.insert(
            "XSIM_RUNTIMES_DIR".to_owned(),
            root.join("runtimes").display().to_string(),
        );
        env.insert("XSIM_STATE_DIR".to_owned(), state_dir.display().to_string());
        env.insert(
            "XSIM_CONFIG_DIR".to_owned(),
            root.join("cfg").display().to_string(),
        );
        env.insert(
            "XSIM_FUSE_DEVICE".to_owned(),
            fuse_file.display().to_string(),
        );
        Ok(env)
    }

    #[test]
    fn doctor_reports_timeouts_without_changing_probe_json() {
        let diagnostics = EngineDiagnostics {
            podman: Ok(true),
            docker: Err("docker probe timed out after 8s".to_owned()),
        };
        let check = super::doctor_engine_check(ContainerEngine::Docker, &diagnostics);
        assert!(!check.ok);
        assert_eq!(check.summary, "docker probe timed out after 8s");
        let check = super::doctor_engine_check(ContainerEngine::Podman, &diagnostics);
        assert!(check.ok);
        assert_eq!(check.status, "warn");
        assert!(check.summary.contains("docker probe timed out"));
        assert_eq!(
            serde_json::json!(diagnostics.availability()),
            serde_json::json!({
                "podman_available": true, "docker_daemon_reachable": false
            })
        );
    }

    #[test]
    fn doctor_supports_bare_text_and_truthful_checks() -> Result<(), String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::path::PathBuf::from(format!("/tmp/xsim-cli-doctor-{nanos}"));
        let mut env = setup_mock_doctor_env(&root)?;

        let uncached = run_cli(&["doctor".to_owned()], &env);
        assert_eq!(uncached.exit_code, 0, "{}", uncached.stderr);
        assert!(uncached.stdout.contains("xsim doctor: READY"));
        assert!(uncached.stdout.contains("[WARN] xsim_runtime"));
        assert!(uncached.stdout.contains("simctl runtime add"));
        assert!(!uncached.stdout.contains("--refresh-runtimes"));
        record_shared_cache(&root.join("runtimes/ios/26.5"), &serde_json::json!({}))?;

        let ready_text = run_cli(&["doctor".to_owned()], &env);
        assert_eq!(ready_text.exit_code, 0, "{}", ready_text.stderr);
        assert!(ready_text.stdout.contains("xsim doctor: READY"));
        assert!(ready_text.stdout.contains("[OK] xsim_runtime"));

        let ready_json = run_cli(&["doctor".to_owned(), "--json".to_owned()], &env);
        assert_eq!(ready_json.exit_code, 0, "{}", ready_json.stderr);
        let parsed: serde_json::Value =
            serde_json::from_str(&ready_json.stdout).map_err(|e| e.to_string())?;
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["prepared_runtimes_count"], 1);
        assert_eq!(
            parsed["outdated_runtimes"],
            serde_json::json!(["com.apple.CoreSimulator.SimRuntime.iOS-26-5"])
        );
        // The runtime was prepared for another image than the one that would boot.
        assert!(ready_text.stdout.contains("--refresh-runtimes"));
        let own = "ghcr.io/stackflip/xsim-runtime:v1-dev".to_owned();
        env.insert("XSIM_OCI_IMAGE".to_owned(), own);
        let current = run_cli(&["doctor".to_owned()], &env);
        assert!(!current.stdout.contains("--refresh-runtimes"));
        let current_json = run_cli(&["doctor".to_owned(), "--json".to_owned()], &env);
        let current_json: serde_json::Value =
            serde_json::from_str(&current_json.stdout).map_err(|e| e.to_string())?;
        assert_eq!(current_json["outdated_runtimes"], serde_json::json!([]));
        let args = ["setup", "--refresh-runtimes", "--json"].map(str::to_owned);
        let nothing = run_cli(&args, &env);
        assert_eq!(nothing.exit_code, 0, "{}", nothing.stderr);
        assert!(nothing.stderr.contains("already prepared"));
        let pull = ["setup", "--pull"].map(str::to_owned);
        assert!(!run_cli(&pull, &env).stderr.contains("--refresh-runtimes"));
        let report: serde_json::Value =
            serde_json::from_str(&nothing.stdout).map_err(|e| e.to_string())?;
        let runtime = root.join("runtimes/ios/26.5");
        std::fs::create_dir(runtime.join("rt")).map_err(|e| e.to_string())?;
        let elsewhere = serde_json::json!({ "/": { "inode": 0, "mtime": 0 } });
        record_shared_cache(&runtime, &elsewhere)?;
        let copied = run_cli(&["doctor".to_owned()], &env);
        assert_eq!(copied.exit_code, 0, "{}", copied.stderr);
        assert!(copied.stdout.contains("[WARN] xsim_runtime"));
        assert!(copied.stdout.contains("moved or copied"));
        assert_eq!(report["refreshed_runtimes"], serde_json::json!([]));
        env.insert("XSIM_OCI_IMAGE".to_owned(), "another".to_owned());
        assert!(run_cli(&pull, &env).stderr.contains("--refresh-runtimes"));
        let failed = run_cli(&args, &env);
        assert_eq!(failed.exit_code, 1);
        assert_eq!(failed.stdout, "");
        assert!(failed.stderr.contains("iOS-26-5"), "{}", failed.stderr);

        env.insert(
            "XSIM_RUNTIMES_DIR".to_owned(),
            root.join("empty-runtimes").display().to_string(),
        );
        let unready = run_cli(&["doctor".to_owned()], &env);
        assert_eq!(unready.exit_code, 0, "{}", unready.stderr);
        assert!(unready.stdout.contains("NOT READY"));
        assert!(unready.stdout.contains("[FAIL] xsim_runtime"));
        assert!(unready.stdout.contains("runtime add"));

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    fn spawn_mock_viewer_health(
        sock_dir: &std::path::Path,
    ) -> Result<std::thread::JoinHandle<()>, String> {
        use std::io::{Read as _, Write as _};
        use std::os::unix::net::UnixListener;
        std::fs::create_dir_all(sock_dir).map_err(|e| e.to_string())?;
        let listener =
            UnixListener::bind(sock_dir.join("serve.sock")).map_err(|e| e.to_string())?;
        Ok(std::thread::spawn(move || {
            for stream in listener.incoming().flatten().take(16) {
                let mut stream = stream;
                let mut buf = [0_u8; 256];
                drop(stream.read(&mut buf));
                let body = "{\"ok\":true,\"frames_received\":1,\"input_connected\":true}";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                drop(stream.write_all(resp.as_bytes()));
            }
        }))
    }

    fn make_booted_device(
        paths: &XsimPaths,
        udid: &str,
        name: &str,
        sock_dir: &std::path::Path,
        sess_dir: &std::path::Path,
    ) -> Result<xsim_simctl::store::StoredDevice, String> {
        let dev = xsim_simctl::store::StoredDevice {
            udid: udid.to_owned(),
            name: name.to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            created_at_epoch_s: 1,
            last_booted_at: None,
        };
        xsim_simctl::store::save_session_record(
            paths,
            &xsim_simctl::store::SessionRecord {
                udid: dev.udid.clone(),
                engine: "podman".to_owned(),
                container_name: format!("c-{name}"),
                gpud_pid: None,
                serve_pid: None,
                serve_starttime: None,
                power_pid: None,
                container_pid: Some(std::process::id()),
                container_starttime: xsim_simctl::session::read_proc_starttime(std::process::id()),
                cgroup_freeze_path: None,
                standby: false,
                socket_dir: sock_dir.to_path_buf(),
                session_dir: sess_dir.to_path_buf(),
            },
        )?;
        Ok(dev)
    }

    fn viewer_test_paths(root: &std::path::Path) -> (XsimPaths, BTreeMap<String, String>) {
        let paths = XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: root.join("runtimes"),
            state_dir: root.join("state"),
        };
        let env = BTreeMap::from([
            (
                "XSIM_APPLE_STORE".to_owned(),
                paths.apple_store.display().to_string(),
            ),
            (
                "XSIM_RUNTIMES_DIR".to_owned(),
                paths.runtimes_dir.display().to_string(),
            ),
            (
                "XSIM_STATE_DIR".to_owned(),
                paths.state_dir.display().to_string(),
            ),
        ]);
        (paths, env)
    }

    #[test]
    fn viewer_auto_discovers_single_booted_device() -> Result<(), String> {
        use xsim_simctl::store::{DeviceSet, save_device_set};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::path::PathBuf::from(format!("/tmp/xsim-cli-viewer1-{nanos}"));
        let (paths, env) = viewer_test_paths(&root);

        save_device_set(&paths, &DeviceSet::default())?;
        assert!(
            super::resolve_viewer_args(&["--fps-tier".to_owned(), "120".to_owned()], &env)
                .is_err_and(|e| e.stderr.contains("no booted simulator"))
        );

        let sock1 = root.join("sock-1");
        let _srv1 = spawn_mock_viewer_health(&sock1)?;
        let dev1 = make_booted_device(
            &paths,
            "11111111-1111-1111-1111-111111111111",
            "Dev One",
            &sock1,
            &root.join("sess-1"),
        )?;
        save_device_set(
            &paths,
            &DeviceSet {
                schema: "xsim-device-set-v1".to_owned(),
                devices: vec![dev1],
                pairs: Vec::new(),
            },
        )?;

        let resolved =
            super::resolve_viewer_args(&["--fps-tier".to_owned(), "120".to_owned()], &env)
                .map_err(|err| err.stderr)?;
        assert!(resolved.contains(&sock1.join("frames.shm").display().to_string()));
        assert!(resolved.contains(&sock1.join("serve.sock").display().to_string()));
        assert!(resolved.contains(&sock1.join("gpud.sock").display().to_string()));

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }

    #[test]
    fn viewer_rejects_ambiguous_booted_and_selects_by_name() -> Result<(), String> {
        use xsim_simctl::store::{DeviceSet, save_device_set};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::path::PathBuf::from(format!("/tmp/xsim-cli-viewer2-{nanos}"));
        let (paths, env) = viewer_test_paths(&root);

        let sock1 = root.join("sock-1");
        let _srv1 = spawn_mock_viewer_health(&sock1)?;
        let dev1 = make_booted_device(
            &paths,
            "11111111-1111-1111-1111-111111111111",
            "Dev One",
            &sock1,
            &root.join("sess-1"),
        )?;
        let sock2 = root.join("sock-2");
        let _srv2 = spawn_mock_viewer_health(&sock2)?;
        let dev2 = make_booted_device(
            &paths,
            "22222222-2222-2222-2222-222222222222",
            "Dev Two",
            &sock2,
            &root.join("sess-2"),
        )?;
        save_device_set(
            &paths,
            &DeviceSet {
                schema: "xsim-device-set-v1".to_owned(),
                devices: vec![dev1.clone(), dev2.clone()],
                pairs: Vec::new(),
            },
        )?;

        let multi_err =
            super::resolve_viewer_args(&["--fps-tier".to_owned(), "120".to_owned()], &env)
                .err()
                .ok_or_else(|| {
                    "expected ambiguity error when two simulators are booted".to_owned()
                })?;
        assert!(multi_err.stderr.contains(&dev1.udid));
        assert!(multi_err.stderr.contains(&dev2.udid));

        let by_name = super::resolve_viewer_args(
            &[
                "Dev Two".to_owned(),
                "--fps-tier".to_owned(),
                "120".to_owned(),
            ],
            &env,
        )
        .map_err(|err| err.stderr)?;
        assert!(by_name.contains(&sock2.join("frames.shm").display().to_string()));

        drop(std::fs::remove_dir_all(&root));
        Ok(())
    }
}
