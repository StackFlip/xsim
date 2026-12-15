//! Host onboarding and persisted engine setup (`xsim setup [--json] [--persist] [--mode cli|pkexec] [--apply]`).

use std::collections::BTreeMap;
use std::process::{Command, Stdio};

use serde::Serialize;
use xsim_core::config::{XsimConfig, resolve_config_path};
use xsim_core::oci_pin::OciImagePin;
use xsim_runtime::{
    ContainerEngine, EngineInstallPlan, EngineProbe, EngineSelection, detect_host_distro,
    install_plan_for_distro, probe_host_engines, resolve_engine,
};

use crate::{CliOutcome, EXIT_USAGE, json_ok};

const SETUP_USAGE: &str =
    "usage: xsim setup [--json] [--persist] [--mode cli|pkexec] [--apply] [--engine podman|docker]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallMode {
    Cli,
    Pkexec,
}

impl InstallMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Pkexec => "pkexec",
        }
    }
}

#[derive(Debug)]
struct SetupOptions {
    json: bool,
    persist: bool,
    apply: bool,
    mode: InstallMode,
}

#[derive(Debug, Serialize)]
struct SetupReport {
    ok: bool,
    selection: &'static str,
    selected_engine: Option<&'static str>,
    persisted: bool,
    applied: bool,
    mode: &'static str,
    config_path: Option<String>,
    configured_engine: Option<String>,
    pinned_oci_ref: String,
    engine_probe: EngineProbe,
    install_plan: EngineInstallPlan,
    #[serde(skip_serializing_if = "Option::is_none")]
    action_note: Option<String>,
}

/// Label canonical string representation of an [`EngineSelection`].
#[must_use]
pub const fn selection_label(selection: EngineSelection) -> &'static str {
    match selection {
        EngineSelection::UseEngine(ContainerEngine::Podman) => "use-podman",
        EngineSelection::UseEngine(ContainerEngine::Docker) => "use-docker",
        EngineSelection::PromptUseDockerOrInstallPodman => "prompt-docker-or-podman",
        EngineSelection::PromptInstallPodman => "prompt-install-podman",
    }
}

/// Execute `xsim setup`.
#[must_use]
pub fn handle_setup(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    cli_engine_override: Option<ContainerEngine>,
    oci_pin: &OciImagePin,
) -> CliOutcome {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return CliOutcome {
            exit_code: 0,
            stdout: format!("{SETUP_USAGE}\n"),
            stderr: String::new(),
        };
    }
    let opts = match parse_setup_args(args) {
        Ok(opts) => opts,
        Err(msg) => return usage_err(&msg),
    };
    run_setup(&opts, env_vars, cli_engine_override, oci_pin)
}

fn run_setup(
    opts: &SetupOptions,
    env_vars: &BTreeMap<String, String>,
    cli_engine_override: Option<ContainerEngine>,
    oci_pin: &OciImagePin,
) -> CliOutcome {
    let config_path = match resolve_config_path(env_vars) {
        Ok(p) => Some(p),
        Err(_) if !opts.persist => None,
        Err(err) => return runtime_err(&format!("config path error: {err}")),
    };
    let mut cfg = match &config_path {
        Some(path) => match XsimConfig::load_from_path(path) {
            Ok(c) => c,
            Err(err) => return runtime_err(&format!("load config failed: {err}")),
        },
        None => XsimConfig::default(),
    };
    let configured = match cfg.container_engine.as_deref() {
        Some(raw) => match ContainerEngine::parse_name(raw) {
            Ok(eng) => Some(eng),
            Err(err) => return runtime_err(&err.to_string()),
        },
        None => None,
    };

    let distro = detect_host_distro();
    let plan = install_plan_for_distro(distro);
    let mut probe = probe_host_engines();
    let mut selection = resolve_engine(cli_engine_override, configured, probe);

    let (applied, action_note) = match maybe_apply_install(opts, selection, &plan) {
        Ok(outcome) => outcome,
        Err(msg) => return runtime_err(&msg),
    };
    if applied {
        probe = probe_host_engines();
        selection = resolve_engine(cli_engine_override, configured, probe);
    }

    let selected_engine = match selection {
        EngineSelection::UseEngine(eng) => Some(eng),
        EngineSelection::PromptUseDockerOrInstallPodman | EngineSelection::PromptInstallPodman => {
            None
        }
    };

    let persisted =
        match maybe_persist_config(opts, config_path.as_deref(), &mut cfg, selected_engine) {
            Ok(saved) => saved,
            Err(msg) => return runtime_err(&msg),
        };

    let report = SetupReport {
        ok: true,
        selection: selection_label(selection),
        selected_engine: selected_engine.map(ContainerEngine::as_str),
        persisted,
        applied,
        mode: opts.mode.as_str(),
        config_path: config_path.map(|p| p.display().to_string()),
        configured_engine: cfg.container_engine,
        pinned_oci_ref: oci_pin.pinned_ref(),
        engine_probe: probe,
        install_plan: plan,
        action_note,
    };
    format_setup_output(opts.json, &report)
}

fn parse_setup_args(args: &[String]) -> Result<SetupOptions, String> {
    let mut json = false;
    let mut persist = false;
    let mut apply = false;
    let mut mode = InstallMode::Cli;
    let mut idx = 0_usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--json" => json = true,
            "--persist" => persist = true,
            "--apply" => apply = true,
            "--mode" => {
                let next_idx = idx.saturating_add(1);
                let val = args
                    .get(next_idx)
                    .ok_or_else(|| "missing value after --mode (cli or pkexec)".to_owned())?;
                mode = parse_mode(val)?;
                idx = next_idx;
            }
            _ => {
                if let Some(val) = arg.strip_prefix("--mode=") {
                    mode = parse_mode(val)?;
                } else {
                    return Err(format!("unknown setup flag `{arg}`\n{SETUP_USAGE}"));
                }
            }
        }
        idx = idx.saturating_add(1);
    }
    Ok(SetupOptions {
        json,
        persist,
        apply,
        mode,
    })
}

fn parse_mode(raw: &str) -> Result<InstallMode, String> {
    match raw {
        "cli" => Ok(InstallMode::Cli),
        "pkexec" => Ok(InstallMode::Pkexec),
        _ => Err(format!(
            "invalid --mode `{raw}` (expected \"cli\" or \"pkexec\")"
        )),
    }
}

fn maybe_apply_install(
    opts: &SetupOptions,
    selection: EngineSelection,
    plan: &EngineInstallPlan,
) -> Result<(bool, Option<String>), String> {
    if !opts.apply {
        return Ok((false, None));
    }
    if !matches!(selection, EngineSelection::PromptInstallPodman) {
        return Ok((
            false,
            Some("container engine already available; skipped install".to_owned()),
        ));
    }
    let argv = match opts.mode {
        InstallMode::Cli => &plan.cli_sudo_argv,
        InstallMode::Pkexec => &plan.gpui_pkexec_argv,
    };
    let Some((prog, rest)) = argv.split_first() else {
        return Err(
            "automatic installation unsupported on this distro; install podman or docker manually"
                .to_owned(),
        );
    };
    let mut command = Command::new(prog);
    command.args(rest);
    if opts.json {
        command.stdin(Stdio::null()).stdout(Stdio::null());
    }
    let status = command
        .status()
        .map_err(|err| format!("spawn `{prog}` failed: {err}"))?;
    if !status.success() {
        return Err(format!(
            "`{}` exited with status {}",
            argv.join(" "),
            status.code().unwrap_or(1)
        ));
    }
    Ok((true, Some(format!("installed via `{}`", argv.join(" ")))))
}

fn maybe_persist_config(
    opts: &SetupOptions,
    config_path: Option<&std::path::Path>,
    cfg: &mut XsimConfig,
    selected: Option<ContainerEngine>,
) -> Result<bool, String> {
    if !opts.persist {
        return Ok(false);
    }
    let Some(engine) = selected else {
        return Err(
            "no container engine selected to persist; pass --engine podman|docker".to_owned(),
        );
    };
    let Some(path) = config_path else {
        return Err("cannot determine config.toml path for --persist".to_owned());
    };
    cfg.container_engine = Some(engine.as_str().to_owned());
    cfg.save_atomic(path).map_err(|err| err.to_string())?;
    Ok(true)
}

fn format_setup_output(json: bool, report: &SetupReport) -> CliOutcome {
    if json {
        return json_ok(report);
    }
    let engine_text = report.selected_engine.unwrap_or("none");
    let config_text = report.config_path.as_deref().unwrap_or("<none>");
    let stdout = format!(
        "selection: {}\nselected_engine: {engine_text}\npinned_oci_ref: {}\nconfig_path: {config_text}\npersisted: {}\napplied: {}\n",
        report.selection, report.pinned_oci_ref, report.persisted, report.applied
    );
    CliOutcome {
        exit_code: 0,
        stdout,
        stderr: String::new(),
    }
}

fn usage_err(msg: &str) -> CliOutcome {
    CliOutcome {
        exit_code: EXIT_USAGE,
        stdout: String::new(),
        stderr: format!("{msg}\n"),
    }
}

fn runtime_err(msg: &str) -> CliOutcome {
    CliOutcome {
        exit_code: 1,
        stdout: String::new(),
        stderr: format!("xsim setup error: {msg}\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::{EngineSelection, install_plan_for_distro, maybe_apply_install, parse_setup_args};
    use xsim_runtime::DistroFamily;

    #[test]
    fn json_apply_isolates_installer_stdin_and_stdout() -> Result<(), String> {
        let opts = parse_setup_args(&["--json".to_owned(), "--apply".to_owned()])?;
        let mut plan = install_plan_for_distro(DistroFamily::Unknown);
        // Check the actual child descriptors without invoking a package manager.
        plan.cli_sudo_argv = [
            "/bin/sh",
            "-c",
            "test /proc/self/fd/0 -ef /dev/null && test /proc/self/fd/1 -ef /dev/null && echo progress",
        ].map(str::to_owned).to_vec();
        let (applied, _) = maybe_apply_install(&opts, EngineSelection::PromptInstallPodman, &plan)?;
        assert!(applied);
        Ok(())
    }
}
