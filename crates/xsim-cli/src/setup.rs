//! Host onboarding and persisted engine setup (`xsim setup [--json] [--persist] [--pull] [--refresh-runtimes] [--mode cli|pkexec] [--apply]`).

use std::collections::BTreeMap;
use std::process::{Command, Stdio};

use serde::Serialize;
use xsim_core::config::{XsimConfig, resolve_config_path};
use xsim_core::env::XsimPaths;
use xsim_core::oci_pin::OciImagePin;
use xsim_runtime::host_check::{check_image_platform, current_host_arch};
use xsim_runtime::{
    ContainerEngine, EngineInstallPlan, EngineProbe, EngineSelection, detect_host_distro,
    discover_prepared_runtimes, ensure_oci_image_present, install_plan_for_distro,
    onboarding::{ProbeScope, diagnose_engines},
    resolve_engine,
};

use xsim_simctl::execute::SimctlContext;
use xsim_simctl::runtime_cmd::refresh_outdated_runtimes;

use crate::{CliOutcome, EXIT_USAGE, json_ok};

const SETUP_USAGE: &str = "usage: xsim setup [--json] [--persist] [--pull] [--refresh-runtimes] [--mode cli|pkexec] [--apply] [--engine podman|docker]";

/// Shown when an installed runtime still boots with the image of another `xsim` version.
pub(crate) const OUTDATED_RUNTIME_HINT: &str = "A runtime was prepared for another version of xsim. Update it with `xsim setup --pull --refresh-runtimes`. This does not need the DMG.";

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Text,
    Json,
}

/// What setup does with runtimes that were prepared for another image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutdatedRuntimes {
    Keep,
    Refresh,
}

#[derive(Debug)]
struct SetupOptions {
    output: OutputFormat,
    persist: bool,
    pull: bool,
    outdated: OutdatedRuntimes,
    apply: bool,
    mode: InstallMode,
}

#[derive(Debug, Serialize)]
struct SetupActions {
    persisted: bool,
    pulled: bool,
    refreshed_runtimes: Vec<String>,
    applied: bool,
}

#[derive(Debug, Serialize)]
struct SetupReport {
    ok: bool,
    selection: &'static str,
    selected_engine: Option<&'static str>,
    #[serde(flatten)]
    actions: SetupActions,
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

/// Execute `xsim setup` while buffering pull progress into `stderr`.
#[must_use]
pub fn handle_setup(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    cli_engine_override: Option<ContainerEngine>,
    oci_pin: &OciImagePin,
) -> CliOutcome {
    let mut buffered_stderr = String::new();
    let mut outcome =
        handle_setup_with_progress(args, env_vars, cli_engine_override, oci_pin, &mut |line| {
            buffered_stderr.push_str(line);
            buffered_stderr.push('\n');
        });
    if !buffered_stderr.is_empty() {
        buffered_stderr.push_str(&outcome.stderr);
        outcome.stderr = buffered_stderr;
    }
    outcome
}

/// Execute `xsim setup`, streaming pull progress lines via `on_progress`.
pub fn handle_setup_with_progress(
    args: &[String],
    env_vars: &BTreeMap<String, String>,
    cli_engine_override: Option<ContainerEngine>,
    oci_pin: &OciImagePin,
    on_progress: &mut dyn FnMut(&str),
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
    run_setup(&opts, env_vars, cli_engine_override, oci_pin, on_progress)
}

fn run_setup(
    opts: &SetupOptions,
    env_vars: &BTreeMap<String, String>,
    cli_engine_override: Option<ContainerEngine>,
    oci_pin: &OciImagePin,
    on_progress: &mut dyn FnMut(&str),
) -> CliOutcome {
    let (config_path, mut cfg, configured) = match load_setup_config(opts.persist, env_vars) {
        Ok(loaded) => loaded,
        Err(msg) => return runtime_err(&msg),
    };
    let plan = install_plan_for_distro(detect_host_distro());
    let probe_engines = || setup_engines(opts.output, cli_engine_override.or(configured), env_vars);
    let (mut probe, mut selection, mut warning) = match probe_engines() {
        Ok(result) => result,
        Err(msg) => return runtime_err(&msg),
    };
    let (applied, action_note) = match maybe_apply_install(opts, selection, &plan) {
        Ok(outcome) => outcome,
        Err(msg) => return runtime_err(&msg),
    };
    if applied {
        (probe, selection, warning) = match probe_engines() {
            Ok(result) => result,
            Err(msg) => return runtime_err(&msg),
        };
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
    let engine = selected_engine.or(cli_engine_override).or(configured);
    let pulled = match maybe_pull_oci_image(opts, env_vars, engine, oci_pin, on_progress) {
        Ok(did_pull) => did_pull,
        Err(msg) => return runtime_err(&msg),
    };
    let refreshed_runtimes =
        match maybe_refresh_runtimes(opts, env_vars, engine, oci_pin, on_progress) {
            Ok(refreshed) => refreshed,
            Err(msg) => return runtime_err(&msg),
        };

    let report = SetupReport {
        ok: true,
        selection: selection_label(selection),
        selected_engine: selected_engine.map(ContainerEngine::as_str),
        actions: SetupActions {
            persisted,
            pulled,
            refreshed_runtimes,
            applied,
        },
        mode: opts.mode.as_str(),
        config_path: config_path.map(|p| p.display().to_string()),
        configured_engine: cfg.container_engine,
        pinned_oci_ref: oci_pin.pinned_ref(),
        engine_probe: probe,
        install_plan: plan,
        action_note: match (action_note, warning) {
            (Some(note), Some(w)) => Some(format!("{note}; {w}")),
            (note, w) => note.or(w),
        },
    };
    format_setup_output(opts.output, &report)
}

fn setup_engines(
    output: OutputFormat,
    preferred: Option<ContainerEngine>,
    env: &BTreeMap<String, String>,
) -> Result<(EngineProbe, EngineSelection, Option<String>), String> {
    let scope = match output {
        OutputFormat::Json => ProbeScope::All,
        OutputFormat::Text => preferred.map_or(ProbeScope::PreferPodman, ProbeScope::Only),
    };
    let diagnostics = diagnose_engines(env, scope);
    let probe = diagnostics.availability();
    let selection = resolve_engine(preferred, None, probe);
    // A timeout is not evidence that we should install or switch engines.
    let required_failed = match preferred {
        Some(ContainerEngine::Docker) => diagnostics.docker.is_err(),
        Some(ContainerEngine::Podman) => diagnostics.podman.is_err(),
        None => {
            diagnostics.podman.is_err() || (!probe.podman_available && diagnostics.docker.is_err())
        }
    };
    let warning = diagnostics.warning();
    if required_failed && let Some(err) = warning {
        return Err(err);
    }
    Ok((probe, selection, warning))
}

fn load_setup_config(
    persist: bool,
    env_vars: &BTreeMap<String, String>,
) -> Result<
    (
        Option<std::path::PathBuf>,
        XsimConfig,
        Option<ContainerEngine>,
    ),
    String,
> {
    let config_path = match resolve_config_path(env_vars) {
        Ok(p) => Some(p),
        Err(_) if !persist => None,
        Err(err) => return Err(format!("config path error: {err}")),
    };
    let cfg = match &config_path {
        Some(path) => {
            XsimConfig::load_from_path(path).map_err(|err| format!("load config failed: {err}"))?
        }
        None => XsimConfig::default(),
    };
    let configured = match cfg.container_engine.as_deref() {
        Some(raw) => Some(ContainerEngine::parse_name(raw).map_err(|err| err.to_string())?),
        None => None,
    };
    Ok((config_path, cfg, configured))
}

fn parse_setup_args(args: &[String]) -> Result<SetupOptions, String> {
    let mut output = OutputFormat::Text;
    let mut persist = false;
    let mut pull = false;
    let mut outdated = OutdatedRuntimes::Keep;
    let mut apply = false;
    let mut mode = InstallMode::Cli;
    let mut idx = 0_usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--json" => output = OutputFormat::Json,
            "--persist" => persist = true,
            "--pull" => pull = true,
            "--refresh-runtimes" => outdated = OutdatedRuntimes::Refresh,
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
        output,
        persist,
        pull,
        outdated,
        apply,
        mode,
    })
}

fn maybe_pull_oci_image(
    opts: &SetupOptions,
    env_vars: &BTreeMap<String, String>,
    engine: Option<ContainerEngine>,
    oci_pin: &OciImagePin,
    on_progress: &mut dyn FnMut(&str),
) -> Result<bool, String> {
    if !opts.pull {
        return Ok(false);
    }
    check_image_platform(current_host_arch(), &oci_pin.platform).map_err(|p| p.advice())?;
    let Some(engine) = engine else {
        return Err(
            "no container engine available to pull the xsim runtime image; pass --apply or --engine docker"
                .to_owned(),
        );
    };
    let image_ref = oci_pin.pinned_ref();
    let pulled = ensure_oci_image_present(engine, &image_ref, env_vars, on_progress)?;
    if !pulled {
        on_progress(&format!(
            "xsim runtime image already cached locally ({image_ref})"
        ));
    }
    Ok(pulled)
}

/// Prepare installed runtimes for the image this `xsim` uses. The Apple files are reused.
fn maybe_refresh_runtimes(
    opts: &SetupOptions,
    env_vars: &BTreeMap<String, String>,
    engine: Option<ContainerEngine>,
    oci_pin: &OciImagePin,
    on_progress: &mut dyn FnMut(&str),
) -> Result<Vec<String>, String> {
    let image = xsim_simctl::session::active_image(env_vars, &oci_pin.pinned_ref());
    if opts.outdated == OutdatedRuntimes::Keep {
        if opts.pull && has_outdated_runtime(env_vars, &image) {
            on_progress(OUTDATED_RUNTIME_HINT);
        }
        return Ok(Vec::new());
    }
    let engine = engine.ok_or("no container engine available to refresh installed runtimes")?;
    let ctx = SimctlContext {
        paths: XsimPaths::from_env_map(env_vars).map_err(|err| err.to_string())?,
        engine,
        env_vars: env_vars.clone(),
        stdin_bytes: None,
    };
    let refreshed = refresh_outdated_runtimes(&ctx, &image, on_progress)?;
    if refreshed.is_empty() {
        on_progress("Every installed runtime is already prepared for this version of xsim");
    }
    Ok(refreshed)
}

fn has_outdated_runtime(env_vars: &BTreeMap<String, String>, image: &str) -> bool {
    XsimPaths::from_env_map(env_vars)
        .ok()
        .and_then(|paths| discover_prepared_runtimes(&paths.runtimes_dir).ok())
        .is_some_and(|runtimes| runtimes.iter().any(|rt| rt.manifest.image != image))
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
    if opts.output == OutputFormat::Json {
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

fn format_setup_output(output: OutputFormat, report: &SetupReport) -> CliOutcome {
    if output == OutputFormat::Json {
        return json_ok(report);
    }
    let engine_text = report.selected_engine.unwrap_or("none");
    let config_text = report.config_path.as_deref().unwrap_or("<none>");
    let stdout = format!(
        "selection: {}\nselected_engine: {engine_text}\npinned_oci_ref: {}\nconfig_path: {config_text}\npersisted: {}\npulled: {}\nrefreshed_runtimes: {}\napplied: {}\n",
        report.selection,
        report.pinned_oci_ref,
        report.actions.persisted,
        report.actions.pulled,
        report.actions.refreshed_runtimes.join(" "),
        report.actions.applied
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
    use super::{
        ContainerEngine, EngineSelection, OciImagePin, handle_setup, install_plan_for_distro,
        maybe_apply_install, parse_setup_args,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use xsim_runtime::DistroFamily;

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    #[test]
    fn json_apply_isolates_installer_stdin_and_stdout() -> Result<(), String> {
        let opts = parse_setup_args(&["--json".to_owned(), "--apply".to_owned()])?;
        let mut plan = install_plan_for_distro(DistroFamily::Unknown);
        // Check the actual child descriptors without invoking a package manager.
        plan.cli_sudo_argv = [
            "/bin/sh",
            "-c",
            "test /proc/self/fd/0 -ef /dev/null && test /proc/self/fd/1 -ef /dev/null && echo progress",
        ]
        .map(str::to_owned)
        .to_vec();
        let (applied, _) = maybe_apply_install(&opts, EngineSelection::PromptInstallPodman, &plan)?;
        assert!(applied);
        Ok(())
    }

    #[test]
    fn setup_pull_checks_and_pulls_missing_pinned_image() -> Result<(), String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let guard = TempDirGuard(PathBuf::from(format!("/tmp/xsim-setup-pull-{nanos}")));
        let bin_dir = guard.0.join("bin");
        fs::create_dir_all(&bin_dir).map_err(|e| e.to_string())?;
        let marker = guard.0.join("pulled.marker");
        let podman = bin_dir.join("podman");
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\nif [ \"$1\" = \"image\" ] && [ \"$2\" = \"exists\" ]; then\n  [ -f \"{}\" ] && exit 0 || exit 1\nfi\nif [ \"$1\" = \"pull\" ]; then\n  echo \"Downloading layer 1\" >&2\n  : > \"{}\"\n  exit 0\nfi\nexit 1\n",
            marker.display(),
            marker.display()
        );
        fs::write(&podman, script).map_err(|e| e.to_string())?;
        crate::test_support::make_executable(&podman).map_err(|e| e.to_string())?;

        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), bin_dir.display().to_string());
        env.insert(
            "XSIM_CONFIG_DIR".to_owned(),
            guard.0.join("cfg").display().to_string(),
        );
        let oci_pin = OciImagePin::parse_toml(crate::PINNED_OCI_TOML).map_err(|e| e.to_string())?;

        let first = handle_setup(
            &["--json".to_owned(), "--pull".to_owned()],
            &env,
            Some(ContainerEngine::Podman),
            &oci_pin,
        );
        assert_eq!(first.exit_code, 0, "{}", first.stderr);
        assert!(first.stderr.contains("Pulling xsim runtime image"));
        assert!(first.stderr.contains("Downloading layer 1"));
        let first_json: serde_json::Value =
            serde_json::from_str(&first.stdout).map_err(|e| e.to_string())?;
        assert_eq!(first_json["pulled"], true);

        let second = handle_setup(
            &["--json".to_owned(), "--pull".to_owned()],
            &env,
            Some(ContainerEngine::Podman),
            &oci_pin,
        );
        assert_eq!(second.exit_code, 0, "{}", second.stderr);
        assert!(second.stderr.contains("already cached locally"));
        let second_json: serde_json::Value =
            serde_json::from_str(&second.stdout).map_err(|e| e.to_string())?;
        assert_eq!(second_json["pulled"], false);

        // An image for another architecture is refused before the engine is asked for it.
        let mut foreign = oci_pin;
        foreign.platform = "linux/s390x".to_owned();
        let refused = handle_setup(
            &["--json".to_owned(), "--pull".to_owned()],
            &env,
            Some(ContainerEngine::Podman),
            &foreign,
        );
        assert_ne!(refused.exit_code, 0);
        assert_eq!(refused.stdout, "");
        assert!(
            refused.stderr.contains("linux/s390x only"),
            "{}",
            refused.stderr
        );
        assert!(!refused.stderr.contains("Pulling"), "{}", refused.stderr);
        Ok(())
    }
}
