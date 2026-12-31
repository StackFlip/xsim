//! Smaller commands of Apple's `simctl` for one simulator: `upgrade`, `notify_post`, `icloud_sync`,
//! `install_app_data`, `logverbose`, `darwinup`, and `monitor`, which watches all of them.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use xsim_runtime::{ContainerEngine, DiscoveredRuntime};

use crate::execute::{
    LoadedState, SimctlContext, SimctlOutcome, active_state_label, find_device_runtime,
    load_reconciled_state, offline_guard, push_fmt, resolve_booted_session,
    resolve_device_and_session,
};
use crate::extra_cmds::collect_installed_apps;
use crate::ns_error::{NsError, no_such_file, wrong_state};
use crate::parse_dev::take_device;
use crate::session::{SessionState, remove_dir_tree};
use crate::store::{
    DataContainers, StoredDevice, device_layout, resolve_runtime_in_dir, update_device_set,
};
use crate::template::copy_dir_recursive;
use crate::{EXIT_INVALID_RUNTIME, EXIT_UNSUPPORTED, SimctlCommand, SimctlParseError};

/// How often `monitor` looks for changes.
const MONITOR_TICK: Duration = Duration::from_millis(500);
/// The file in a container that says whose it is.
const CONTAINER_METADATA: &str = ".com.apple.mobile_container_manager.metadata.plist";
/// The settings of the system log, as `log config` writes them on a Mac.
const LOG_SETTINGS: &str = "Library/Preferences/Logging/com.apple.system.logging.plist";

/// A command of this module with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceCommand {
    /// `simctl upgrade <device> <runtime id>`
    Upgrade { device: String, runtime: String },
    /// `simctl notify_post <device> <name>`
    NotifyPost { device: String, name: String },
    /// `simctl icloud_sync <device>`
    ICloudSync { device: String },
    /// `simctl install_app_data <device> <path>`
    InstallAppData { device: String, package: PathBuf },
    /// `simctl logverbose [<device>] <enable|disable>`. Without a device, all booted ones.
    LogVerbose {
        device: Option<String>,
        enable: bool,
    },
    /// `simctl darwinup [-fnsv] <platform> <command> [<archive> ...]`
    DarwinUp { platform: String },
    /// `simctl monitor`
    Monitor,
}

/// Parse the arguments after the command `verb`. Every other parser comes before this one.
pub(crate) fn parse(verb: &str, args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let command = match verb {
        "upgrade" => two("upgrade", "runtime id", args)
            .map(|(device, runtime)| DeviceCommand::Upgrade { device, runtime }),
        "notify_post" => two("notify_post", "name", args)
            .map(|(device, name)| DeviceCommand::NotifyPost { device, name }),
        "icloud_sync" => take_device("icloud_sync", args).and_then(|(device, rest)| {
            nothing_more("icloud_sync", rest)?;
            Ok(DeviceCommand::ICloudSync { device })
        }),
        "install_app_data" => two("install_app_data", "path", args).map(|(device, path)| {
            DeviceCommand::InstallAppData {
                device,
                package: path.into(),
            }
        }),
        "logverbose" => parse_logverbose(args),
        "darwinup" => parse_darwinup(args),
        "monitor" => nothing_more("monitor", args).map(|()| DeviceCommand::Monitor),
        _ => return Err(SimctlParseError::UnknownSubcommand(verb.to_owned())),
    };
    command.map(SimctlCommand::Device)
}

fn two(
    subcommand: &'static str,
    arg: &'static str,
    args: &[String],
) -> Result<(String, String), SimctlParseError> {
    let (device, rest) = take_device(subcommand, args)?;
    let (second, rest) = rest
        .split_first()
        .ok_or(SimctlParseError::MissingArg { subcommand, arg })?;
    nothing_more(subcommand, rest)?;
    Ok((device, second.clone()))
}

fn nothing_more(subcommand: &'static str, args: &[String]) -> Result<(), SimctlParseError> {
    args.first().map_or(Ok(()), |extra| {
        Err(SimctlParseError::UnknownFlag {
            subcommand,
            flag: extra.clone(),
        })
    })
}

fn parse_logverbose(args: &[String]) -> Result<DeviceCommand, SimctlParseError> {
    let (device, word) = match args {
        [] => {
            return Err(SimctlParseError::MissingArg {
                subcommand: "logverbose",
                arg: "enable|disable",
            });
        }
        [word] => (None, word),
        [device, word, rest @ ..] => {
            nothing_more("logverbose", rest)?;
            (Some(device.clone()), word)
        }
    };
    let enable = match word.as_str() {
        "enable" => true,
        "disable" => false,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "logverbose",
                flag: word.clone(),
            });
        }
    };
    Ok(DeviceCommand::LogVerbose { device, enable })
}

fn parse_darwinup(args: &[String]) -> Result<DeviceCommand, SimctlParseError> {
    let options = args.iter().take_while(|arg| arg.starts_with('-')).count();
    match args.get(options..) {
        Some([platform, _command, ..]) => Ok(DeviceCommand::DarwinUp {
            platform: platform.clone(),
        }),
        _ => Err(SimctlParseError::MissingArg {
            subcommand: "darwinup",
            arg: "platform> <command",
        }),
    }
}

/// Run a command of this module. `interactive` is false for a caller that cannot end it.
pub(crate) fn execute(
    ctx: &SimctlContext,
    command: &DeviceCommand,
    interactive: bool,
) -> SimctlOutcome {
    match command {
        DeviceCommand::Upgrade { device, runtime } => {
            upgrade(ctx, device, runtime).unwrap_or_else(|refused| refused)
        }
        DeviceCommand::NotifyPost { device, name } => notify_post(ctx, device, name),
        DeviceCommand::ICloudSync { device } => icloud_sync(ctx, device),
        DeviceCommand::InstallAppData { device, package } => {
            install_app_data(ctx, device, package).unwrap_or_else(|refused| refused)
        }
        DeviceCommand::LogVerbose { device, enable } => {
            log_verbose(ctx, device.as_deref(), *enable).unwrap_or_else(|refused| refused)
        }
        DeviceCommand::DarwinUp { platform } => darwin_up(platform),
        DeviceCommand::Monitor if interactive => {
            monitor(ctx).unwrap_or_else(|err| SimctlOutcome::err(1, err))
        }
        DeviceCommand::Monitor => SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            "simctl monitor works at the command line only: nothing can end it here",
        ),
    }
}

/// Give a stopped simulator a newer runtime. iOS moves its data at the next start.
fn upgrade(
    ctx: &SimctlContext,
    selector: &str,
    name: &str,
) -> Result<SimctlOutcome, SimctlOutcome> {
    let failure = |err: String| SimctlOutcome::err(1, err);
    let (device, _, state, runtimes) = resolve_device_and_session(ctx, selector)
        .map_err(|(code, text)| SimctlOutcome::err(code, text))?;
    let runtime =
        resolve_runtime_in_dir(&runtimes, Some(name), &ctx.paths.runtimes_dir).map_err(|_| {
            SimctlOutcome::err(EXIT_INVALID_RUNTIME, format!("Invalid runtime: {name}"))
        })?;
    if let Some(label) = active_state_label(state) {
        let mut refused = wrong_state("upgrade device", label);
        // A Mac prints the error a second time, in its own form.
        let text = format!("Unable to upgrade device in current state: {label}");
        refused.stdout = format!(
            "Error Domain=com.apple.CoreSimulator.SimError Code=405 \"{text}\" UserInfo={{NSLocalizedDescription={text}}}\n"
        );
        return Err(refused);
    }
    let done = SimctlOutcome::ok_text(String::new());
    if runtime.runtime_identifier == device.runtime_identifier {
        return Ok(done);
    }
    let incompatible = |reason: &str| NsError::sim(403).outcome(&["Incompatible device", reason]);
    let current = runtimes
        .iter()
        .find(|known| known.runtime_identifier == device.runtime_identifier);
    if current.is_some_and(|current| version(current) > version(runtime)) {
        return Err(incompatible("A simulator cannot go back to an older iOS."));
    }
    if crate::device_types::select(runtime, &device.device_type_identifier).is_none() {
        return Err(incompatible(
            "The runtime doesn't support this device type.",
        ));
    }
    let _guard = offline_guard(ctx, &device)?;
    update_device_set(&ctx.paths, |set| {
        let stored = set.devices.iter_mut().find(|dev| dev.udid == device.udid);
        let stored = stored.ok_or("the simulator was deleted")?;
        stored
            .runtime_identifier
            .clone_from(&runtime.runtime_identifier);
        Ok(())
    })
    .map_err(failure)?;
    Ok(done)
}

fn version(runtime: &DiscoveredRuntime) -> Vec<u32> {
    let parts = runtime.version.split('.');
    parts.map(|part| part.parse().unwrap_or(0)).collect()
}

/// Post a Darwin notification with the tool that the runtime has for it.
fn notify_post(ctx: &SimctlContext, device: &str, name: &str) -> SimctlOutcome {
    if let Err(refused) = resolve_booted_session(ctx, device) {
        return refused;
    }
    let args = ["-p".to_owned(), name.to_owned()];
    let options = crate::spawn::Options {
        arch: None,
        wait_for_debugger: false,
        stream_stdio: false,
    };
    let posted = crate::spawn::exec_spawn(ctx, device, ("notifyutil", &args), &options);
    if posted.exit_code == 0 {
        SimctlOutcome::ok_text(String::new())
    } else {
        posted
    }
}

/// A simulator has no iCloud account, and iOS says so with this error.
fn icloud_sync(ctx: &SimctlContext, device: &str) -> SimctlOutcome {
    if let Err(refused) = resolve_booted_session(ctx, device) {
        return refused;
    }
    let error = NsError::new("BRCloudDocsErrorDomain", 153);
    error.outcome_from(
        &["Simulator device failed to trigger iCloud sync."],
        error,
        &["The operation couldn’t be completed. (BRCloudDocsErrorDomain error 153.)"],
    )
}

/// Only Apple's own computers have folders that `darwinup` can work with.
fn darwin_up(platform: &str) -> SimctlOutcome {
    let reason =
        "Could not find a runtime root bundled with selected developer dir for that platform";
    let mut outcome = NsError::posix(2).outcome(&[
        &format!("The operation couldn’t be completed. {reason}"),
        reason,
    ]);
    outcome.stderr.insert_str(
        0,
        &format!("Unable to find rootPaths for platform: {platform}\n"),
    );
    outcome
}

/// Replace the data of an app with that of a package from Xcode: `AppDataInfo.plist` and `AppData`.
fn install_app_data(
    ctx: &SimctlContext,
    selector: &str,
    package: &Path,
) -> Result<SimctlOutcome, SimctlOutcome> {
    let (device, _, state, runtimes) = resolve_device_and_session(ctx, selector)
        .map_err(|(code, text)| SimctlOutcome::err(code, text))?;
    let (info, data) = (package.join("AppDataInfo.plist"), package.join("AppData"));
    let (has_info, has_data, is_folder) = (info.exists(), data.exists(), data.is_dir());
    if !has_info || !is_folder {
        return Err(invalid_package(&format!(
            "The data package was not valid. (AppDataInfo.plist exists = {}, AppData exists = {}, AppData is directory = {})",
            u8::from(has_info),
            u8::from(has_data),
            u8::from(is_folder)
        )));
    }
    let data_dir = device_layout(&ctx.paths, &device.udid).data_dir;
    let runtime = find_device_runtime(&runtimes, &device);
    let root = runtime.map(|runtime| runtime.manifest.runtime_root.as_path());
    let named = strings_of(&info);
    let apps = collect_installed_apps(&data_dir, root);
    let app = apps.keys().find(|id| named.contains(id));
    let app = app.ok_or_else(|| {
        invalid_package("The data package is for an app that is not installed on this simulator.")
    })?;
    let container = DataContainers::new(&data_dir).resolve(app);
    if !container.is_dir() {
        return Err(no_such_file());
    }
    if state == SessionState::Booted {
        // It fails for an app that doesn't run.
        drop(crate::execute::exec_terminate(ctx, &device.udid, app));
    }
    replace_contents(ctx.engine, &container, &data).map_err(|err| SimctlOutcome::err(1, err))?;
    Ok(SimctlOutcome::ok_text(String::new()))
}

fn invalid_package(reason: &str) -> SimctlOutcome {
    let error = NsError::posix(22);
    error.outcome_from(
        &[
            "Simulator device failed to install application data container.",
            reason,
            "Provide a path to a valid app data package.",
        ],
        error,
        &["Failed to install the requested app data package", reason],
    )
}

/// Every text in a property list. One of them names the app.
fn strings_of(path: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut waiting: Vec<plist::Value> = plist::Value::from_file(path).into_iter().collect();
    while let Some(value) = waiting.pop() {
        match value {
            plist::Value::String(text) => found.push(text),
            plist::Value::Array(values) => waiting.extend(values),
            plist::Value::Dictionary(dict) => waiting.extend(dict.into_iter().map(|(_, v)| v)),
            _ => {}
        }
    }
    found
}

/// Put a copy of `data` into `container`. The container stays, with the file that says whose it is.
fn replace_contents(engine: ContainerEngine, container: &Path, data: &Path) -> Result<(), String> {
    let failed = |what: &str, err: io::Error| format!("{what} `{}`: {err}", container.display());
    // Copy first. A failure then leaves the old data as it was.
    let fresh = container.with_extension("new");
    remove_dir_tree(&fresh, engine)?;
    copy_dir_recursive(data, &fresh).inspect_err(|_| {
        drop(remove_dir_tree(&fresh, engine));
    })?;
    for entry in fs::read_dir(container).map_err(|err| failed("read", err))? {
        let entry = entry.map_err(|err| failed("read", err))?;
        let is_folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if entry.file_name() == CONTAINER_METADATA {
            continue;
        }
        if is_folder {
            remove_dir_tree(&entry.path(), engine)?;
        } else {
            fs::remove_file(entry.path()).map_err(|err| failed("empty", err))?;
        }
    }
    for entry in fs::read_dir(&fresh).map_err(|err| failed("fill", err))? {
        let entry = entry.map_err(|err| failed("fill", err))?;
        if entry.file_name() != CONTAINER_METADATA {
            fs::rename(entry.path(), container.join(entry.file_name()))
                .map_err(|err| failed("fill", err))?;
        }
    }
    remove_dir_tree(&fresh, engine)
}

/// Let the system log keep debug messages, or not. It counts from the next start.
fn log_verbose(
    ctx: &SimctlContext,
    selector: Option<&str>,
    enable: bool,
) -> Result<SimctlOutcome, SimctlOutcome> {
    let failure = |err: String| SimctlOutcome::err(1, err);
    let devices = if let Some(selector) = selector {
        let (device, _, state, runtimes) = resolve_device_and_session(ctx, selector)
            .map_err(|(code, text)| SimctlOutcome::err(code, text))?;
        if state != SessionState::Booted {
            return Err(no_verbose_log(&device, &runtimes));
        }
        vec![device]
    } else {
        let state = load_reconciled_state(ctx).map_err(failure)?;
        let devices = state.set.devices.iter().zip(&state.booted_flags);
        devices
            .filter(|(_, booted)| **booted)
            .map(|(device, _)| device.clone())
            .collect()
    };
    if devices.is_empty() {
        let mut outcome = NsError::sim(405).outcome(&["Invalid device state"]);
        outcome
            .stderr
            .insert_str(0, "There are no booted devices!\n");
        return Err(outcome);
    }
    for device in &devices {
        let file = device_layout(&ctx.paths, &device.udid)
            .data_dir
            .join(LOG_SETTINGS);
        write_log_settings(&file, enable).map_err(|err| failure(err.to_string()))?;
    }
    let word = if enable { "enabled" } else { "disabled" };
    Ok(SimctlOutcome::ok_text(format!(
        "Successfully {word} verbose logging\n"
    )))
}

fn no_verbose_log(device: &StoredDevice, runtimes: &[DiscoveredRuntime]) -> SimctlOutcome {
    let runtime = find_device_runtime(runtimes, device);
    let kind = runtime
        .and_then(|rt| crate::device_types::select(rt, &device.device_type_identifier))
        .map_or_else(
            || device.name.clone(),
            |rt| {
                let (name, build) = (rt.runtime_name, rt.build_version);
                format!("{name} ({build}) - {}", rt.device_type_name)
            },
        );
    let mut refused = NsError::sim(405).outcome(&["Invalid device state"]);
    refused
        .stderr
        .insert_str(0, &format!("Device {kind} is not booted!\n"));
    refused
}

fn write_log_settings(file: &Path, enable: bool) -> Result<(), Box<dyn std::error::Error>> {
    let mut settings = plist::Value::from_file(file)
        .ok()
        .and_then(plist::Value::into_dictionary)
        .unwrap_or_default();
    if enable {
        let level = plist::Value::String("debug".to_owned());
        let levels = ["Enable", "Persist"].map(|key| (key.to_owned(), level.clone()));
        settings.insert(
            "System".to_owned(),
            plist::Value::Dictionary(levels.into_iter().collect()),
        );
    } else if settings.remove("System").is_none() {
        return Ok(());
    }
    if let Some(folder) = file.parent() {
        fs::create_dir_all(folder)?;
    }
    plist::Value::Dictionary(settings).to_file_xml(file)?;
    Ok(())
}

/// What `monitor` knows about a simulator.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    name: String,
    runtime: String,
    state: &'static str,
}

/// Print every booted simulator, then each change, until Ctrl-C.
fn monitor(ctx: &SimctlContext) -> Result<SimctlOutcome, String> {
    let ended = Arc::new(AtomicBool::new(false));
    crate::capture::watch_signals(&ended)
        .map_err(|err| format!("cannot watch for Ctrl-C: {err}"))?;
    let mut known = not_booted_ones(seen(&load_reconciled_state(ctx)?));
    while !ended.load(Ordering::Relaxed) {
        let current = seen(&load_reconciled_state(ctx)?);
        let text = changes(&known, &current);
        let mut out = io::stdout().lock();
        if out
            .write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .is_err()
        {
            // Nobody reads any more.
            break;
        }
        drop(out);
        known = current;
        thread::sleep(MONITOR_TICK);
    }
    Ok(SimctlOutcome::ok_text(String::new()))
}

fn seen(state: &LoadedState) -> BTreeMap<String, Seen> {
    let runtime = |device: &StoredDevice| {
        let known = state
            .runtimes
            .iter()
            .find(|runtime| runtime.runtime_identifier == device.runtime_identifier);
        known.map_or_else(
            || device.runtime_identifier.clone(),
            |runtime| runtime.runtime_name.clone(),
        )
    };
    let devices = state.set.devices.iter().zip(&state.session_states);
    devices
        .map(|(device, session)| {
            let seen = Seen {
                name: device.name.clone(),
                runtime: runtime(device),
                state: active_state_label(*session).unwrap_or("Shutdown"),
            };
            (device.udid.clone(), seen)
        })
        .collect()
}

/// What `monitor` says nothing about at its start.
fn not_booted_ones(mut all: BTreeMap<String, Seen>) -> BTreeMap<String, Seen> {
    all.retain(|_, one| one.state != "Booted");
    all
}

fn changes(before: &BTreeMap<String, Seen>, after: &BTreeMap<String, Seen>) -> String {
    let mut out = String::new();
    for (udid, old) in before {
        if !after.contains_key(udid) {
            push_change(&mut out, udid, old, "device_removed", &[]);
        }
    }
    for (udid, new) in after {
        let Some(old) = before.get(udid) else {
            push_change(&mut out, udid, new, "device_added", &[]);
            continue;
        };
        if old.name != new.name {
            push_change(&mut out, udid, new, "device_renamed", &[]);
        }
        if old.state != new.state {
            let (now, then) = (state_number(new.state), state_number(old.state));
            let states = [("\"new_state\"", now), ("\"prev_state\"", then)];
            push_change(&mut out, udid, new, "device_state", &states);
        }
    }
    out
}

/// The number that Apple's service has for a state.
fn state_number(state: &str) -> &'static str {
    match state {
        "Creating" => "0",
        "Shutdown" => "1",
        "Booting" => "2",
        "Booted" => "3",
        _ => "4",
    }
}

/// One change, in the old property list style with sorted keys.
fn push_change(out: &mut String, udid: &str, seen: &Seen, what: &str, more: &[(&str, &str)]) {
    let Seen {
        name,
        runtime,
        state,
    } = seen;
    push_fmt(
        out,
        format_args!("{{\n    device = \"{name} ({udid}, {runtime}, {state})\";\n"),
    );
    let mut lines = more.to_vec();
    lines.push(("notification", what));
    lines.sort_by_key(|(key, _)| key.trim_matches('"').to_owned());
    for (key, value) in lines {
        if value.contains('_') {
            push_fmt(out, format_args!("    {key} = \"{value}\";\n"));
        } else {
            push_fmt(out, format_args!("    {key} = {value};\n"));
        }
    }
    out.push_str("}\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_simctl_args;

    fn parsed(args: &[&str]) -> Result<SimctlCommand, SimctlParseError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        parse_simctl_args(&args)
    }

    fn folder(label: &str) -> PathBuf {
        let folder = PathBuf::from(format!(
            "/tmp/xsim-device-cmds-{label}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn each_command_needs_all_of_its_arguments() {
        for (args, code) in [
            (&["upgrade"][..], 117),
            (&["upgrade", "A"], 117),
            (&["upgrade", "A", "26.5", "more"], 117),
            (&["notify_post", "A"], 117),
            (&["icloud_sync"], 117),
            (&["icloud_sync", "--force"], 148),
            (&["install_app_data", "A"], 117),
            (&["logverbose"], 117),
            (&["logverbose", "A"], 117),
            (&["logverbose", "A", "maybe"], 117),
            (&["darwinup"], 117),
            (&["darwinup", "-f", "iphonesimulator"], 117),
            (&["monitor", "A"], 117),
        ] {
            let outcome = parsed(args).unwrap_err().outcome();
            assert_eq!(outcome.exit_code, code, "{args:?}");
            let usage = format!("Usage: simctl {}", args[0]);
            assert_eq!(outcome.stderr.contains(&usage), code == 117, "{args:?}");
        }
    }

    #[test]
    fn logverbose_works_with_and_without_a_device() {
        for (args, device, enable) in [
            (&["logverbose", "enable"][..], None, true),
            (&["logverbose", "A", "disable"], Some("A".to_owned()), false),
        ] {
            let expected = DeviceCommand::LogVerbose { device, enable };
            assert_eq!(parsed(args), Ok(SimctlCommand::Device(expected)));
        }
    }

    #[test]
    fn log_settings_keep_what_else_is_in_the_file() {
        let folder = folder("log");
        let file = folder.join("Logging/settings.plist");
        write_log_settings(&file, false).unwrap();
        assert!(!file.exists());
        write_log_settings(&file, true).unwrap();
        let read = || {
            plist::Value::from_file(&file)
                .unwrap()
                .into_dictionary()
                .unwrap()
        };
        let mut settings = read();
        let system = settings.get("System").unwrap().as_dictionary().unwrap();
        assert_eq!(system.get("Persist").unwrap().as_string(), Some("debug"));
        settings.insert("Processes".to_owned(), true.into());
        plist::Value::Dictionary(settings)
            .to_file_xml(&file)
            .unwrap();
        write_log_settings(&file, false).unwrap();
        assert_eq!(read().keys().collect::<Vec<_>>(), ["Processes"]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_container_gets_new_contents_and_keeps_its_owner() {
        let folder = folder("data");
        let (container, package) = (folder.join("container"), folder.join("AppData"));
        fs::create_dir_all(container.join("Documents/old")).unwrap();
        fs::write(container.join("loose"), "old").unwrap();
        fs::write(container.join(CONTAINER_METADATA), "mine").unwrap();
        fs::create_dir_all(package.join("Library")).unwrap();
        fs::write(package.join("Library/new"), "new").unwrap();
        fs::write(package.join(CONTAINER_METADATA), "of another device").unwrap();
        replace_contents(ContainerEngine::Podman, &container, &package).unwrap();
        let mut names: Vec<_> = fs::read_dir(&container)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [CONTAINER_METADATA, "Library"]);
        let text = |name: &str| fs::read_to_string(container.join(name)).unwrap();
        assert_eq!(text(CONTAINER_METADATA), "mine");
        assert_eq!(text("Library/new"), "new");
        assert!(package.join("Library/new").exists());
        assert!(!folder.join("container.new").exists());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn monitor_tells_about_each_change_once() {
        let phone = |name: &str, state| Seen {
            name: name.to_owned(),
            runtime: "iOS 26.5".to_owned(),
            state,
        };
        let set = |phones: &[(&str, Seen)]| -> BTreeMap<String, Seen> {
            let phones = phones.iter().cloned();
            phones.map(|(udid, seen)| (udid.to_owned(), seen)).collect()
        };
        let first = set(&[
            ("A", phone("One", "Shutdown")),
            ("B", phone("Two", "Booted")),
        ]);
        assert_eq!(
            changes(&BTreeMap::new(), &set(&[("A", phone("One", "Shutdown"))])),
            "{\n    device = \"One (A, iOS 26.5, Shutdown)\";\n    notification = \"device_added\";\n}\n"
        );
        let at_start = changes(&not_booted_ones(first.clone()), &first);
        assert!(at_start.contains("Two") && !at_start.contains("One"));
        assert_eq!(changes(&first, &first), "");
        let text = changes(&first, &set(&[("A", phone("Uno", "Booted"))]));
        let lines = |key: &str| text.lines().filter(|line| line.contains(key)).count();
        assert_eq!(lines("notification"), 3, "{text}");
        assert!(text.contains("device_removed") && text.contains("device_renamed"));
        assert!(
            text.contains(
                "    \"new_state\" = 3;\n    notification = \"device_state\";\n    \"prev_state\" = 1;\n"
            ),
            "{text}"
        );
    }
}
