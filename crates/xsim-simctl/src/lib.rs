#![forbid(unsafe_code)]
//! Apple `xcrun simctl` CLI parser, device/runtime store, and session orchestration (ADR-0001).

pub mod a11y;
pub(crate) mod a11y_ocr;
mod app_groups;
pub mod apple_json;
mod boot_status;
pub mod capture;
pub mod command_table;
pub mod control;
mod dates;
pub(crate) mod dev_ops;
pub mod device_cmds;
mod device_types;
pub mod diagnose;
mod disk_usage;
pub mod execute;
pub mod extra_cmds;
mod first_start;
pub mod gdb_stub;
mod icon_cache;
mod install_archive;
mod io_cmd;
mod io_ports;
pub mod ipa;
pub mod json_target;
pub mod launch;
mod memory_kills;
pub mod net_mock;
mod ns_error;
mod ownership;
pub mod parse_dev;
mod parse_error;
mod pbsync;
pub mod preset;
pub mod profiler;
mod routes;
pub mod runtime_cmd;
pub(crate) mod safe_path;
pub mod screen_mask;
pub mod session;
pub mod snapshot;
mod spawn;
mod spawn_input;
mod standalone;
mod status_bar;
mod status_bar_time;
pub mod store;
pub mod template;
#[cfg(test)]
#[path = "../../xsim-runtime/src/test_support.rs"]
mod test_support;
mod visual;
pub mod web_inspector;
pub mod xctest;

pub use dev_ops::exec_frontmost;
pub use io_cmd::import_mapped_document;
pub use parse_dev::*;
pub use parse_error::SimctlParseError;

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::apple_json::Slashes;
use serde::{Deserialize, Serialize};

/// Success exit code matching `xcrun simctl`.
pub const EXIT_OK: i32 = 0;
/// Truthful unsupported feature exit code when an in-guest bridge is not yet wired.
pub const EXIT_UNSUPPORTED: i32 = 2;
/// Exit code of `xcrun simctl` for wrong usage of a subcommand.
pub const EXIT_USAGE: i32 = 117;
/// Apple `CoreSimulator` invalid device state exit code (`Unable to boot/shutdown device in current state`).
pub const EXIT_INVALID_STATE: i32 = 149;
/// Apple `CoreSimulator` missing/invalid device exit code (`No devices are booted.` / `Invalid device`).
pub const EXIT_INVALID_DEVICE: i32 = 148;
/// `Invalid runtime` from `simctl create`.
pub const EXIT_INVALID_RUNTIME: i32 = 145;
/// `Invalid device type` from `simctl create`.
pub const EXIT_INVALID_DEVICE_TYPE: i32 = 146;
/// BSD `EX_USAGE`: `xsim-appctl` in the guest doesn't know the verb or its arguments.
pub(crate) const APPCTL_USAGE: i32 = 64;

/// Section scope filter accepted by `simctl list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ListFilter {
    #[default]
    All,
    Devices,
    DeviceTypes,
    Runtimes,
    Pairs,
}

/// Delete selector accepted by `simctl delete`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteTarget {
    Unavailable,
    All,
    Devices(Vec<String>),
}

/// Erase selector accepted by `simctl erase`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EraseTarget {
    All,
    Devices(Vec<String>),
}

/// Container query kind accepted by `simctl get_app_container`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AppContainerKind {
    #[default]
    App,
    Data,
    /// All app groups of the app, one `<identifier>\t<path>` line each.
    Groups,
    /// The app group with this identifier.
    Group(String),
}

/// Operation requested under `simctl template`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateAction {
    Capture { device: String },
    List { json: bool },
    Delete { target: String },
}

/// The runtimes that `simctl runtime delete` deletes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeChoice {
    All,
    /// A UUID, identifier, version or build.
    Named(String),
    /// Those that no simulator used for this many days.
    UnusedForDays(String),
}

/// Operation requested under `simctl runtime`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeAction {
    List {
        json: bool,
    },
    Add {
        path: PathBuf,
        coresim_root: Option<PathBuf>,
        catalog_dir: Option<PathBuf>,
        dyld_cache_dir: Option<PathBuf>,
    },
    Delete {
        choice: RuntimeChoice,
        dry_run: bool,
    },
    /// `runtime verify <id>`
    Verify {
        target: String,
    },
    /// `runtime match list`: which runtime an SDK version gets.
    Matches {
        json: bool,
    },
}

/// Options of `simctl boot`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BootOptions {
    /// Forget the frozen state and start cold.
    pub fresh: bool,
    /// The processor type to start with (`--arch=<type>`).
    pub arch: Option<String>,
}

/// What stands before the device in `simctl spawn`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnOptions {
    pub arch: Option<String>,
    /// Start the program stopped, before its first instruction.
    pub wait_for_debugger: bool,
    /// Run it on a stopped device, without starting that.
    pub standalone: bool,
}

/// Parsed Apple `simctl` subcommand and validated arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimctlCommand {
    /// `simctl list [devicetypes|runtimes|devices|pairs] [available] [--json|-j]`
    List {
        filter: ListFilter,
        /// Only entries whose line in the plain list contains this text, in any case.
        search: Option<String>,
        available_only: bool,
        /// JSON with this form of slashes, or the plain list.
        json: Option<Slashes>,
        /// Also where each runtime is, in the plain list of devices.
        verbose: bool,
    },
    /// `simctl create [--no-template] [--locale <id>] <name> <device-type> [<runtime>]`
    Create {
        name: String,
        device_type: String,
        runtime: Option<String>,
        no_template: bool,
        locale: Option<String>,
    },
    /// `simctl delete <device|unavailable|all>`
    Delete { target: DeleteTarget },
    /// `simctl erase <device|all>`
    Erase { target: EraseTarget },
    /// `simctl boot <device> [--fresh]`
    Boot {
        device: String,
        options: BootOptions,
    },
    /// `simctl prewarm <device>`
    Prewarm { device: String },
    /// `simctl standby <device>`
    Standby { device: String },
    /// `simctl shutdown [--standby] <device>`
    Shutdown { devices: Vec<String>, standby: bool },
    /// `simctl template <capture|list|delete> ...`
    Template { action: TemplateAction },
    /// `simctl runtime <list|add|delete> ...`
    Runtime { action: RuntimeAction },
    /// Apply a deterministic environment to a booted device.
    Preset {
        device: String,
        preset: preset::Preset,
    },
    /// Manage named copies of user data on shutdown devices.
    Snapshot {
        action: snapshot::SnapshotAction,
        json: bool,
    },
    /// `simctl bootstatus <device> [-b]`
    BootStatus {
        device: String,
        boot_if_needed: bool,
    },
    /// `simctl spawn <device> <binary> [args...]`
    Spawn {
        device: String,
        binary: String,
        args: Vec<String>,
        options: SpawnOptions,
    },
    /// `simctl launch [options] <device> <bundle-id> [args...]`
    Launch {
        device: String,
        bundle_id: String,
        args: Vec<String>,
        options: launch::LaunchOptions,
    },
    /// `simctl terminate <device> <bundle-id>`
    Terminate { device: String, bundle_id: String },
    /// `simctl install <device> <path>`
    Install { device: String, app_path: PathBuf },
    /// `simctl uninstall <device> <bundle-id>`
    Uninstall { device: String, bundle_id: String },
    /// `simctl get_app_container <device> <bundle-id> [app|data|groups|<group identifier>]`
    GetAppContainer {
        device: String,
        bundle_id: String,
        kind: AppContainerKind,
    },
    /// `simctl io <device> screenshot|recordVideo <path>`
    Io { device: String, action: IoAction },
    /// Compare two host screenshots.
    Diff(DiffOptions),
    /// Import user documents into the Files app.
    AddFile { device: String, paths: Vec<PathBuf> },
    /// `simctl openurl <device> <url>`
    OpenUrl { device: String, url: String },
    /// `simctl pbcopy <device>`
    PbCopy { device: String },
    /// `simctl pbpaste <device>`
    PbPaste { device: String },
    /// `simctl pbsync [-v] [-p] <source> <destination>`, each a device or `host`
    PbSync {
        source: String,
        destination: String,
        verbose: bool,
    },
    /// `simctl ui <device> appearance|orientation|content_size|increase_contrast|keyboard|locale|memory_warning|shake|button|gesture|text`
    Ui { device: String, action: UiAction },
    /// Simulate biometric enrollment, status and authentication events.
    Biometric {
        device: String,
        action: BiometricAction,
    },
    /// `simctl status_bar <device> override|clear ...`
    StatusBar {
        device: String,
        action: StatusBarAction,
    },
    /// `simctl location <device> set|clear|start ...`
    Location {
        device: String,
        action: LocationAction,
    },
    /// `simctl push <device> <bundle-id> <json-file>`
    Push {
        device: String,
        bundle_id: Option<String>,
        payload_path: PathBuf,
    },
    /// `simctl privacy <device> grant|revoke|reset <service> [<bundle-id>]`
    Privacy {
        device: String,
        action: PrivacyAction,
        service: String,
        bundle_id: Option<String>,
    },
    /// `simctl addmedia <device> <path>...`
    AddMedia { device: String, paths: Vec<PathBuf> },
    /// `simctl log <device> stream|show ...`
    Log { device: String, action: LogAction },
    /// `simctl clone <device> <new name>`
    Clone { device: String, new_name: String },
    /// `simctl rename <device> <name>`
    Rename { device: String, name: String },
    /// `simctl diagnose [-b] [--no-archive] [--all-logs] [--data-container] [--output=<path>] [--udid=<device>]`
    Diagnose(diagnose::DiagnoseOptions),
    /// `simctl pair <watch device> <phone device>`
    Pair {
        watch_device: String,
        phone_device: String,
    },
    /// `simctl unpair <pair>`
    Unpair { pair: String },
    /// `simctl pair_activate <pair>`
    PairActivate { pair: String },
    /// `simctl keychain <device> add-root-cert|add-cert|reset`
    Keychain {
        device: String,
        action: extra_cmds::KeychainAction,
    },
    /// `simctl listapps <device> [--json]`
    ListApps { device: String, json: bool },
    /// `simctl appinfo <device> <app bundle identifier>`
    AppInfo { device: String, bundle_id: String },
    /// `simctl getenv <device> <variable name>`
    GetEnv { device: String, variable: String },
    /// `upgrade`, `notify_post`, `icloud_sync`, `install_app_data`, `logverbose`, `darwinup` and `monitor`
    Device(device_cmds::DeviceCommand),
    /// `simctl help [subcommand]`
    Help { subcommand: Option<String> },
    /// A list with `--json-output` or `--json-fd`
    JsonTo {
        target: json_target::JsonTarget,
        command: Box<SimctlCommand>,
    },
    /// `simctl --version`
    Version,
    /// `simctl xctest <parse|shard|coverage|merge-lcov|report|run> ...`
    XcTest { action: xctest::XctestAction },
    /// `simctl a11y <snapshot|diff|audit|ocr|tap> ...`
    A11y { action: a11y::A11yAction },
    /// `simctl web_inspector <device> <targets|eval|dom|navigate|console> ...`
    WebInspector {
        action: web_inspector::WebInspectorAction,
    },
    /// `simctl profile <record|fold|flamegraph|inspect> ...`
    Profile { action: profiler::ProfileAction },
    /// `simctl net <rule-add|rule-list|rule-clear|capture|export-har|simulate> ...`
    Net { action: net_mock::NetAction },
    /// `simctl debugserver <probe|lldb-config|serve> ...`
    DebugServer { action: gdb_stub::DebugServerAction },
}

impl SimctlCommand {
    /// Send the JSON of a list to `target`, if there is one.
    fn json_to(self, target: Option<json_target::JsonTarget>) -> Self {
        match target {
            Some(target) => Self::JsonTo {
                target,
                command: Box::new(self),
            },
            None => self,
        }
    }
}

/// Return `true` when `args` (after `--engine ... simctl`) consumes `stdin`.
#[must_use]
pub fn simctl_command_reads_stdin(args: &[String]) -> bool {
    let Ok(cmd) = parse_simctl_args(args) else {
        return false;
    };
    matches!(cmd, SimctlCommand::PbCopy { .. })
        || matches!(
            cmd,
            SimctlCommand::Location {
                action: LocationAction::StartFromStdin { .. },
                ..
            }
        )
        || matches!(
            cmd,
            SimctlCommand::Push { ref payload_path, .. }
                if payload_path == std::path::Path::new("-")
        )
        || matches!(
            cmd,
            SimctlCommand::Keychain {
                action: extra_cmds::KeychainAction::AddRootCert { ref path }
                    | extra_cmds::KeychainAction::AddCert { ref path },
                ..
            } if path == std::path::Path::new("-")
        )
}

/// Return `true` when `args` benefits from incremental live `stderr`/`stdout` streaming.
#[must_use]
pub fn simctl_command_streams_stdio(args: &[String]) -> bool {
    let Ok(cmd) = parse_simctl_args(args) else {
        return false;
    };
    matches!(
        cmd,
        SimctlCommand::Boot { .. }
            | SimctlCommand::BootStatus { .. }
            | SimctlCommand::Spawn { .. }
            | SimctlCommand::JsonTo { .. }
            | SimctlCommand::Device(device_cmds::DeviceCommand::Monitor)
            | SimctlCommand::Runtime {
                action: RuntimeAction::Add { .. },
            }
            | SimctlCommand::Io {
                action: IoAction::RecordVideo { .. },
                ..
            }
            | SimctlCommand::Log {
                action: LogAction::Stream { .. },
                ..
            }
            | SimctlCommand::Launch {
                options: launch::LaunchOptions {
                    console: Some(_),
                    ..
                },
                ..
            }
    )
}

/// Capture action supported under `simctl io`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoAction {
    /// List the screen, input and sound.
    Enumerate,
    Screenshot {
        output_path: PathBuf,
        /// `None` leaves the choice to the name of the file.
        image_type: Option<capture::ImageType>,
        mask: screen_mask::Mask,
        /// Whether the caller chose the display with `--display`.
        display_named: bool,
    },
    RecordVideo {
        output_path: PathBuf,
        force: bool,
        codec: capture::MovieCodec,
        duration_secs: Option<u64>,
        mask: screen_mask::Mask,
        /// Whether the caller named the display. If not, the answer tells which one it is.
        display_named: bool,
    },
    /// A screenshot or a recording of a display that no simulator here has.
    NoSuchDisplay {
        name: String,
        /// What Apple's tool says before it looks for the display.
        note: String,
    },
}

/// One simulator device record matching Apple `simctl list devices --json` fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceEntry {
    pub udid: String,
    pub name: String,
    pub state: String,
    pub is_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_type_identifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_path: Option<String>,
    /// Disk space of `data_path` in bytes, at most some minutes old.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_path_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_booted_at: Option<String>,
}

/// Top-level JSON output of `xcrun simctl list devices --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceListJson {
    pub devices: BTreeMap<String, Vec<DeviceEntry>>,
}

/// Device type summary nested under `RuntimeEntry.supportedDeviceTypes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupportedDeviceTypeEntry {
    pub bundle_path: String,
    pub identifier: String,
    pub name: String,
    pub product_family: String,
}

/// One runtime record matching Apple `xcrun simctl list runtimes --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeEntry {
    pub bundle_path: String,
    pub buildversion: String,
    pub identifier: String,
    pub is_available: bool,
    pub is_internal: bool,
    /// When a simulator last started with this runtime, for each architecture.
    pub last_usage: BTreeMap<String, String>,
    pub name: String,
    pub platform: String,
    pub runtime_root: String,
    pub supported_architectures: Vec<String>,
    pub supported_device_types: Vec<SupportedDeviceTypeEntry>,
    pub version: String,
}

/// Top-level JSON output of `xcrun simctl list runtimes --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeListJson {
    pub runtimes: Vec<RuntimeEntry>,
}

/// One device type record matching Apple `xcrun simctl list devicetypes --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceTypeEntry {
    pub bundle_path: String,
    pub identifier: String,
    /// The first and last iOS version for this device, as `major << 16 | minor << 8 | patch`.
    pub max_runtime_version: u32,
    pub max_runtime_version_string: String,
    pub min_runtime_version: u32,
    pub min_runtime_version_string: String,
    pub model_identifier: String,
    pub name: String,
    pub product_family: String,
}

/// Top-level JSON output of `xcrun simctl list devicetypes --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceTypeListJson {
    pub devicetypes: Vec<DeviceTypeEntry>,
}

/// Top-level JSON output of unfiltered `xcrun simctl list --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FullListJson {
    pub devicetypes: Vec<DeviceTypeEntry>,
    pub runtimes: Vec<RuntimeEntry>,
    pub devices: BTreeMap<String, Vec<DeviceEntry>>,
    pub pairs: BTreeMap<String, serde_json::Value>,
}

/// Parse argument tokens after `simctl` (`args[0]` is the subcommand name).
///
/// # Errors
/// Returns [`SimctlParseError`] for unknown subcommands, invalid flags, or missing arguments.
pub fn parse_simctl_args(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingSubcommand);
    };
    match sub.as_str() {
        "list" => parse_list(rest),
        "create" => parse_create(rest),
        "delete" => parse_delete(rest),
        "erase" => parse_erase(rest),
        "boot" => parse_boot(rest),
        "prewarm" => {
            parse_single_device("prewarm", rest).map(|device| SimctlCommand::Prewarm { device })
        }
        "standby" => {
            parse_single_device("standby", rest).map(|device| SimctlCommand::Standby { device })
        }
        "shutdown" => parse_shutdown(rest),
        "template" => parse_template(rest),
        "runtime" => runtime_cmd::parse_runtime(rest),
        "preset" => preset::parse(rest),
        "snapshot" => snapshot::parse(rest),
        "bootstatus" => parse_bootstatus(rest),
        "spawn" => parse_spawn(rest),
        "launch" => launch::parse_launch(rest),
        "terminate" => parse_pair_args("terminate", rest)
            .map(|(device, bundle_id)| SimctlCommand::Terminate { device, bundle_id }),
        "install" => parse_pair_args("install", rest).map(|(device, raw)| SimctlCommand::Install {
            device,
            app_path: PathBuf::from(raw),
        }),
        "uninstall" => parse_pair_args("uninstall", rest)
            .map(|(device, bundle_id)| SimctlCommand::Uninstall { device, bundle_id }),
        "get_app_container" => parse_get_app_container(rest),
        "io" => parse_io(rest),
        "openurl" => parse_openurl(rest),
        "pbcopy" => parse_pbcopy(rest),
        "pbpaste" => parse_pbpaste(rest),
        "pbsync" => pbsync::parse(rest),
        "ui" => parse_ui(rest),
        "biometric" => parse_biometric(rest),
        "status_bar" => parse_status_bar(rest),
        "location" => parse_location(rest),
        "push" => parse_push(rest),
        "privacy" => parse_privacy(rest),
        "addmedia" => parse_addmedia(rest),
        "log" => parse_log(rest),
        "clone" => extra_cmds::parse_clone(rest),
        "rename" => extra_cmds::parse_rename(rest),
        "diagnose" => diagnose::parse_diagnose(rest),
        "pair" => extra_cmds::parse_pair(rest),
        "unpair" => extra_cmds::parse_unpair(rest),
        "pair_activate" => extra_cmds::parse_pair_activate(rest),
        "keychain" => extra_cmds::parse_keychain(rest),
        "listapps" => extra_cmds::parse_listapps(rest),
        "appinfo" => parse_pair_args("appinfo", rest)
            .map(|(device, bundle_id)| SimctlCommand::AppInfo { device, bundle_id }),
        "getenv" => extra_cmds::parse_getenv(rest),
        "--version" => Ok(SimctlCommand::Version),
        "help" => Ok(SimctlCommand::Help {
            subcommand: rest.first().cloned(),
        }),
        "xctest" => xctest::parse_xctest(rest),
        "a11y" => a11y::parse_a11y(rest),
        "web_inspector" => web_inspector::parse_web_inspector(rest),
        "profile" => profiler::parse_profile(rest),
        "net" => net_mock::parse_net(rest),
        "debugserver" => gdb_stub::parse_debugserver(rest),
        other => device_cmds::parse(other, rest),
    }
}

fn parse_list(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (target, args) = json_target::take("list", args)?;
    let mut filter = None;
    let mut search = None;
    let mut available_only = false;
    let mut json = false;
    let mut slashes = Slashes::Escaped;
    let mut verbose = false;
    for tok in &args {
        let section = match tok.as_str() {
            "devices" => Some(ListFilter::Devices),
            "devicetypes" | "deviceTypes" => Some(ListFilter::DeviceTypes),
            "runtimes" => Some(ListFilter::Runtimes),
            "pairs" => Some(ListFilter::Pairs),
            _ => None,
        };
        match tok.as_str() {
            "available" => available_only = true,
            "--json" | "-j" => json = true,
            "--no-escape-slashes" | "-e" => slashes = Slashes::Plain,
            "-v" => verbose = true,
            _ if section.is_some() && filter.is_none() && search.is_none() => filter = section,
            term if !term.starts_with('-') && !term.is_empty() && search.is_none() => {
                search = Some(term.to_owned());
            }
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "list",
                    flag: tok.clone(),
                });
            }
        }
    }
    // A search needs a section.
    if let (None, Some(flag)) = (filter, search.clone()) {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "list",
            flag,
        });
    }
    let list = SimctlCommand::List {
        filter: filter.unwrap_or_default(),
        search,
        available_only,
        json: json.then_some(slashes),
        verbose,
    };
    Ok(list.json_to(target))
}

fn parse_create(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut no_template = false;
    let mut pos: Vec<&str> = Vec::with_capacity(3);
    let mut locale = None;
    let mut iter = args.iter();
    while let Some(tok) = iter.next() {
        if tok == "--locale" && pos.is_empty() && locale.is_none() {
            let id = iter.next().ok_or(SimctlParseError::MissingArg {
                subcommand: "create",
                arg: "locale",
            })?;
            if !valid_locale(id) {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "create",
                    flag: id.clone(),
                });
            }
            locale = Some(id.clone());
        } else if tok == "--no-template" {
            no_template = true;
        } else if tok == "--locale" {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "create",
                flag: tok.clone(),
            });
        } else {
            // As on a Mac, any other word is the name, the type or the runtime, and more are ignored.
            pos.push(tok.as_str());
        }
    }
    let Some(&name) = pos.first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "create",
            arg: "name",
        });
    };
    let Some(&device_type) = pos.get(1) else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "create",
            arg: "device-type",
        });
    };
    Ok(SimctlCommand::Create {
        name: name.to_owned(),
        device_type: device_type.to_owned(),
        runtime: pos.get(2).map(|s| (*s).to_owned()),
        no_template,
        locale,
    })
}

fn parse_template(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((verb, tail)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "template",
            arg: "capture|list|delete",
        });
    };
    let action = match verb.as_str() {
        "capture" => TemplateAction::Capture {
            device: parse_single_device("template capture", tail)?,
        },
        "list" => {
            let mut json = false;
            for tok in tail {
                if tok == "--json" || tok == "-j" {
                    json = true;
                } else {
                    return Err(SimctlParseError::UnknownFlag {
                        subcommand: "template list",
                        flag: tok.clone(),
                    });
                }
            }
            TemplateAction::List { json }
        }
        "delete" => TemplateAction::Delete {
            target: parse_single_device("template delete", tail)?,
        },
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "template",
                flag: verb.clone(),
            });
        }
    };
    Ok(SimctlCommand::Template { action })
}

fn parse_delete(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let target = match args {
        [only] if only == "unavailable" => DeleteTarget::Unavailable,
        [only] if only == "all" => DeleteTarget::All,
        devices => DeleteTarget::Devices(some_devices("delete", devices)?),
    };
    Ok(SimctlCommand::Delete { target })
}

fn parse_erase(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let target = match args {
        [only] if only == "all" => EraseTarget::All,
        devices => EraseTarget::Devices(some_devices("erase", devices)?),
    };
    Ok(SimctlCommand::Erase { target })
}

/// One or more devices.
fn some_devices(
    subcommand: &'static str,
    args: &[String],
) -> Result<Vec<String>, SimctlParseError> {
    if args.is_empty() {
        return Err(SimctlParseError::MissingArg {
            subcommand,
            arg: "device",
        });
    }
    if let Some(name) = args.iter().find(|arg| arg.starts_with('-')) {
        return Err(SimctlParseError::NoSuchDevice {
            subcommand,
            name: name.clone(),
        });
    }
    // "all" next to a device is looked up as the name of one, before anything is lost.
    Ok(args.to_vec())
}

/// `boot <device> [--arch=<type>] [--fresh]`. As on a Mac, whatever else follows the device is
/// ignored.
fn parse_boot(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let fresh = args.iter().any(|arg| arg == "--fresh");
    let device = args.iter().find(|arg| *arg != "--fresh");
    let device = device.ok_or(SimctlParseError::MissingArg {
        subcommand: "boot",
        arg: "device",
    })?;
    if device.starts_with('-') {
        return Err(SimctlParseError::NoSuchDevice {
            subcommand: "boot",
            name: device.clone(),
        });
    }
    let arch = args.iter().find_map(|arg| arg.strip_prefix("--arch="));
    Ok(SimctlCommand::Boot {
        device: device.clone(),
        options: BootOptions {
            fresh,
            arch: arch.map(str::to_owned),
        },
    })
}

fn parse_shutdown(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let standby = args.iter().any(|arg| arg == "--standby");
    let devices: Vec<_> = args
        .iter()
        .filter(|arg| *arg != "--standby")
        .cloned()
        .collect();
    Ok(SimctlCommand::Shutdown {
        devices: some_devices("shutdown", &devices)?,
        standby,
    })
}

fn parse_bootstatus(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut device: Option<String> = None;
    let mut boot_if_needed = false;
    for tok in args {
        if tok == "-b" || tok == "--boot" {
            boot_if_needed = true;
        } else if device.is_some() {
            // Ignored, as on a Mac.
        } else if tok.starts_with('-') {
            return Err(SimctlParseError::NoSuchDevice {
                subcommand: "bootstatus",
                name: tok.clone(),
            });
        } else {
            device = Some(tok.clone());
        }
    }
    let device = device.ok_or(SimctlParseError::MissingDevice)?;
    Ok(SimctlCommand::BootStatus {
        device,
        boot_if_needed,
    })
}

fn parse_single_device(sub: &'static str, args: &[String]) -> Result<String, SimctlParseError> {
    let Some((dev, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: sub,
            arg: "device",
        });
    };
    if dev.starts_with('-') {
        return Err(SimctlParseError::NoSuchDevice {
            subcommand: sub,
            name: dev.clone(),
        });
    }
    if let Some(extra) = rest.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: sub,
            flag: extra.clone(),
        });
    }
    Ok(dev.clone())
}

/// A device and one more argument. Apple's tool doesn't look at what comes after them.
fn parse_pair_args(
    sub: &'static str,
    args: &[String],
) -> Result<(String, String), SimctlParseError> {
    let Some((first, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: sub,
            arg: "device",
        });
    };
    let Some(second) = rest.first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: sub,
            arg: "target",
        });
    };
    Ok((first.clone(), second.clone()))
}

fn parse_spawn(mut args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut arch = None;
    let mut wait_for_debugger = false;
    let mut standalone = false;
    while let Some((flag, tail)) = args.split_first().filter(|(flag, _)| flag.starts_with('-')) {
        if matches!(flag.as_str(), "-w" | "--wait-for-debugger") {
            (wait_for_debugger, args) = (true, tail);
            continue;
        }
        if matches!(flag.as_str(), "-s" | "--standalone") {
            (standalone, args) = (true, tail);
            continue;
        }
        (arch, args) = match (flag.split_once('='), tail.split_first()) {
            (Some(("--arch", value)), _) if !value.is_empty() => (Some(value.to_owned()), tail),
            (None, Some((value, tail))) if flag == "-a" => (Some(value.clone()), tail),
            _ => {
                return Err(SimctlParseError::NoSuchDevice {
                    subcommand: "spawn",
                    name: flag.clone(),
                });
            }
        };
    }
    let Some((device, after_dev)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "spawn",
            arg: "device",
        });
    };
    let Some((binary, tail)) = after_dev.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "spawn",
            arg: "binary",
        });
    };
    Ok(SimctlCommand::Spawn {
        device: device.clone(),
        binary: binary.clone(),
        args: tail.to_vec(),
        options: SpawnOptions {
            arch,
            wait_for_debugger,
            standalone,
        },
    })
}

fn parse_get_app_container(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((device, rest1)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "get_app_container",
            arg: "device",
        });
    };
    let Some((bundle_id, rest2)) = rest1.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "get_app_container",
            arg: "bundle-id",
        });
    };
    let kind = if let Some((tok, tail)) = rest2.split_first() {
        if let Some(extra) = tail.first() {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "get_app_container",
                flag: extra.clone(),
            });
        }
        match tok.as_str() {
            "app" => AppContainerKind::App,
            "data" => AppContainerKind::Data,
            "groups" => AppContainerKind::Groups,
            group if group.starts_with("group.") => AppContainerKind::Group(group.to_owned()),
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "get_app_container",
                    flag: tok.clone(),
                });
            }
        }
    } else {
        AppContainerKind::App
    };
    Ok(SimctlCommand::GetAppContainer {
        device: device.clone(),
        bundle_id: bundle_id.clone(),
        kind,
    })
}

fn parse_io(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((device, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "io",
            arg: "device",
        });
    };
    if device == "addfile" {
        return parse_addfile(rest);
    }
    if device == "diff" {
        return parse_diff(rest);
    }
    let Some((verb, tail)) = rest.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "io",
            arg: "operation",
        });
    };
    let action = match verb.as_str() {
        "enumerate" => match tail.first() {
            None => IoAction::Enumerate,
            Some(extra) => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "io",
                    flag: extra.clone(),
                });
            }
        },
        "screenshot" => capture::parse_screenshot(tail)?,
        "recordVideo" => capture::parse_record_video(tail)?,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "io",
                flag: verb.clone(),
            });
        }
    };
    Ok(SimctlCommand::Io {
        device: device.clone(),
        action,
    })
}

fn parse_openurl(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((device, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "openurl",
            arg: "device",
        });
    };
    // Apple's tool doesn't look at what comes after the URL.
    let Some(url) = rest.first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "openurl",
            arg: "url",
        });
    };
    Ok(SimctlCommand::OpenUrl {
        device: device.clone(),
        url: url.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn spawn_takes_the_program_type_before_the_device() {
        for (flags, arch, wait_for_debugger, standalone) in [
            (&["-a", "arm64"][..], Some("arm64"), false, false),
            (&["--arch=arm64", "-w"], Some("arm64"), true, false),
            (&["--wait-for-debugger"], None, true, false),
            (&["-s"], None, false, true),
            (&["--standalone", "-a", "arm64"], Some("arm64"), false, true),
            (&[], None, false, false),
        ] {
            let args = [&["spawn"], flags, &["booted", "ls", "-a", "/"]].concat();
            let expected = SimctlCommand::Spawn {
                device: "booted".to_owned(),
                binary: "ls".to_owned(),
                args: vecs(&["-a", "/"]),
                options: SpawnOptions {
                    arch: arch.map(str::to_owned),
                    wait_for_debugger,
                    standalone,
                },
            };
            assert_eq!(parse_simctl_args(&vecs(&args)), Ok(expected), "{flags:?}");
        }
        for bad in [&["-a"][..], &["--arch="], &["--arch", "arm64"]] {
            let args = [&["spawn"], bad, &["booted", "ls"]].concat();
            let parsed = parse_simctl_args(&vecs(&args));
            // Only "-a booted ls" is complete, and names a type that no simulator has.
            assert!(parsed.is_err() || bad == ["-a"], "{bad:?}");
        }
        assert!(parse_simctl_args(&vecs(&["spawn", "-a"])).is_err());
    }

    #[test]
    fn list_takes_a_section_and_a_search_term() {
        let list = |args: &[&str]| parse_simctl_args(&vecs(&[&["list"], args].concat()));
        let expected = |filter, search: Option<&str>, slashes| {
            Ok(SimctlCommand::List {
                filter,
                search: search.map(str::to_owned),
                available_only: false,
                json: Some(slashes),
                // Only the call for device types has `-v`.
                verbose: filter == ListFilter::DeviceTypes,
            })
        };
        assert_eq!(
            list(&["-j", "devices", "booted"]),
            expected(ListFilter::Devices, Some("booted"), Slashes::Escaped)
        );
        assert_eq!(
            list(&["-v", "-e", "devicetypes", "iPhone 17", "--json"]),
            expected(ListFilter::DeviceTypes, Some("iPhone 17"), Slashes::Plain)
        );
        // The section comes first, so a second one is a search term.
        assert_eq!(
            list(&["runtimes", "devices", "-j"]),
            expected(ListFilter::Runtimes, Some("devices"), Slashes::Escaped)
        );
        for bad in [
            &["devices", "a", "b"][..],
            &["--jsn"],
            &["devices", ""],
            // A term without a section, as a wrong word would be.
            &["iPhone 17"],
        ] {
            assert!(list(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn erase_and_shutdown_take_several_devices() {
        let erase = |args: &[&str]| parse_simctl_args(&vecs(&[&["erase"], args].concat()));
        assert_eq!(
            erase(&["A", "B"]),
            Ok(SimctlCommand::Erase {
                target: EraseTarget::Devices(vecs(&["A", "B"]))
            })
        );
        // Here "all" is the name of a device, which has to exist before anything is erased.
        assert_eq!(
            erase(&["A", "all"]),
            Ok(SimctlCommand::Erase {
                target: EraseTarget::Devices(vecs(&["A", "all"]))
            })
        );
        for bad in [&[][..], &["--force"]] {
            assert!(erase(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            parse_simctl_args(&vecs(&["shutdown", "A", "--standby", "B"])),
            Ok(SimctlCommand::Shutdown {
                devices: vecs(&["A", "B"]),
                standby: true,
            })
        );
    }

    #[test]
    fn arguments_that_a_mac_ignores_are_ignored() {
        for (longer, plain) in [
            (&["boot", "A", "extra"][..], &["boot", "A"][..]),
            (&["boot", "A", "--frobnicate"], &["boot", "A"]),
            (&["boot", "A", "x", "--fresh"], &["boot", "A", "--fresh"]),
            (
                &["bootstatus", "A", "--x", "-b"],
                &["bootstatus", "A", "-b"],
            ),
            (&["install", "A", "a.app", "x"], &["install", "A", "a.app"]),
            (&["uninstall", "A", "app", "x"], &["uninstall", "A", "app"]),
            (&["openurl", "A", "x://", "x"], &["openurl", "A", "x://"]),
            (&["create", "A", "t", "r", "x"], &["create", "A", "t", "r"]),
            (
                &["keychain", "A", "reset", "x"],
                &["keychain", "A", "reset"],
            ),
        ] {
            let expected = parse_simctl_args(&vecs(plain));
            assert!(expected.is_ok(), "{plain:?}");
            assert_eq!(parse_simctl_args(&vecs(longer)), expected, "{longer:?}");
        }
        assert!(matches!(
            parse_simctl_args(&vecs(&["create", "--frobnicate", "type"])),
            Ok(SimctlCommand::Create { name, .. }) if name == "--frobnicate"
        ));
        // A language in the wrong place would be lost without a word.
        assert!(parse_simctl_args(&vecs(&["create", "A", "t", "--locale", "de"])).is_err());
    }

    #[test]
    fn boot_takes_a_processor_type_after_the_device() {
        for (args, fresh, arch) in [
            (&["boot", "A"][..], false, None),
            (&["boot", "A", "--fresh"], true, None),
            (&["boot", "A", "--arch=arm64"], false, Some("arm64")),
            (&["boot", "A", "--arch", "arm64"], false, None),
        ] {
            let expected = SimctlCommand::Boot {
                device: "A".to_owned(),
                options: BootOptions {
                    fresh,
                    arch: arch.map(str::to_owned),
                },
            };
            assert_eq!(parse_simctl_args(&vecs(args)), Ok(expected), "{args:?}");
        }
    }

    #[test]
    fn parses_valid_simctl_commands_and_json_schema() {
        assert_eq!(
            parse_simctl_args(&vecs(&["list", "devices", "available", "--json"])).unwrap(),
            SimctlCommand::List {
                filter: ListFilter::Devices,
                search: None,
                available_only: true,
                json: Some(Slashes::Escaped),
                verbose: false,
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["create", "Phone", "iPhone 17e"])).unwrap(),
            SimctlCommand::Create {
                name: "Phone".to_owned(),
                device_type: "iPhone 17e".to_owned(),
                runtime: None,
                no_template: false,
                locale: None,
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["io", "booted", "screenshot", "/tmp/out.png"])).unwrap(),
            SimctlCommand::Io {
                device: "booted".to_owned(),
                action: IoAction::Screenshot {
                    output_path: PathBuf::from("/tmp/out.png"),
                    image_type: None,
                    mask: screen_mask::Mask::Ignored,
                    display_named: false,
                },
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&[
                "io",
                "booted",
                "recordVideo",
                "--force",
                "--codec=h264",
                "--duration",
                "4",
                "/tmp/out.mp4",
            ]))
            .unwrap(),
            SimctlCommand::Io {
                device: "booted".to_owned(),
                action: IoAction::RecordVideo {
                    output_path: PathBuf::from("/tmp/out.mp4"),
                    force: true,
                    codec: capture::MovieCodec::H264,
                    duration_secs: Some(4),
                    mask: screen_mask::Mask::Ignored,
                    display_named: false,
                },
            }
        );
        let serialized = serde_json::to_string(&DeviceListJson::default()).unwrap();
        assert_eq!(serialized, r#"{"devices":{}}"#);
    }

    #[test]
    fn parses_wave_e4b_prewarm_and_template_commands() {
        assert_eq!(
            parse_simctl_args(&vecs(&["create", "--no-template", "Phone", "iPhone 17e"])).unwrap(),
            SimctlCommand::Create {
                name: "Phone".to_owned(),
                device_type: "iPhone 17e".to_owned(),
                runtime: None,
                no_template: true,
                locale: None,
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["prewarm", "Phone"])).unwrap(),
            SimctlCommand::Prewarm {
                device: "Phone".to_owned(),
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["template", "capture", "Phone"])).unwrap(),
            SimctlCommand::Template {
                action: TemplateAction::Capture {
                    device: "Phone".to_owned(),
                },
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["template", "list", "--json"])).unwrap(),
            SimctlCommand::Template {
                action: TemplateAction::List { json: true },
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["template", "delete", "all"])).unwrap(),
            SimctlCommand::Template {
                action: TemplateAction::Delete {
                    target: "all".to_owned(),
                },
            }
        );
    }

    #[test]
    fn parses_standby_and_shutdown_standby_flags() {
        assert_eq!(
            parse_simctl_args(&vecs(&["standby", "booted"])).unwrap(),
            SimctlCommand::Standby {
                device: "booted".to_owned(),
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["shutdown", "booted"])).unwrap(),
            SimctlCommand::Shutdown {
                devices: vecs(&["booted"]),
                standby: false,
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["shutdown", "--standby", "booted"])).unwrap(),
            SimctlCommand::Shutdown {
                devices: vecs(&["booted"]),
                standby: true,
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["shutdown", "booted", "--standby"])).unwrap(),
            SimctlCommand::Shutdown {
                devices: vecs(&["booted"]),
                standby: true,
            }
        );
    }

    #[test]
    fn rejects_unknown_subcommands_flags_and_missing_args() {
        assert!(matches!(
            parse_simctl_args(&[]),
            Err(SimctlParseError::MissingSubcommand)
        ));
        assert!(matches!(
            parse_simctl_args(&vecs(&["invented-cmd"])),
            Err(SimctlParseError::UnknownSubcommand(_))
        ));
        assert!(matches!(
            parse_simctl_args(&vecs(&["boot", "--bogus"])),
            Err(SimctlParseError::NoSuchDevice { .. })
        ));
        assert!(matches!(
            parse_simctl_args(&vecs(&["shutdown", "--bogus", "booted"])),
            Err(SimctlParseError::NoSuchDevice { .. })
        ));
        assert!(matches!(
            parse_simctl_args(&vecs(&["standby", "--bogus"])),
            Err(SimctlParseError::NoSuchDevice { .. })
        ));
        assert!(matches!(
            parse_simctl_args(&vecs(&["standby", "dev1", "dev2"])),
            Err(SimctlParseError::UnknownFlag { .. })
        ));
        assert!(matches!(
            parse_simctl_args(&vecs(&["openurl", "booted"])),
            Err(SimctlParseError::MissingArg { arg: "url", .. })
        ));
    }

    #[test]
    fn parses_wave3_ui_status_location_and_stdin_cmds() {
        assert!(simctl_command_reads_stdin(&vecs(&["pbcopy", "booted"])));
        assert!(simctl_command_reads_stdin(&vecs(&[
            "push", "booted", "dev.test", "-"
        ])));
        assert!(!simctl_command_reads_stdin(&vecs(&[
            "push",
            "booted",
            "dev.test",
            "/tmp/p.json"
        ])));
        assert_eq!(
            parse_simctl_args(&vecs(&["pbpaste", "booted"])).unwrap(),
            SimctlCommand::PbPaste {
                device: "booted".to_owned(),
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["ui", "booted", "appearance", "dark"])).unwrap(),
            SimctlCommand::Ui {
                device: "booted".to_owned(),
                action: UiAction::Appearance(Some(UiAppearance::Dark)),
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["ui", "booted", "orientation", "landscape-left"])).unwrap(),
            SimctlCommand::Ui {
                device: "booted".to_owned(),
                action: UiAction::Orientation(UiOrientation::LandscapeLeft),
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["ui", "booted", "shake"])).unwrap(),
            SimctlCommand::Ui {
                device: "booted".to_owned(),
                action: UiAction::Shake,
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&[
                "status_bar",
                "booted",
                "override",
                "--time",
                "9:41",
                "--batteryLevel",
                "100",
                "--wifiBars",
                "3"
            ]))
            .unwrap(),
            SimctlCommand::StatusBar {
                device: "booted".to_owned(),
                action: StatusBarAction::Override(StatusBarOverrides {
                    time: Some("9:41".to_owned()),
                    wifi_bars: Some(3),
                    battery_level: Some(100),
                    ..StatusBarOverrides::default()
                }),
            }
        );
    }

    #[test]
    fn status_bar_values_may_follow_an_equals_sign() {
        let parse = |args: &[&str]| {
            parse_simctl_args(&vecs(
                &[&["status_bar", "booted", "override"], args].concat(),
            ))
        };
        let joined = parse(&["--batteryLevel=70", "--operatorName=", "--time=a=b"]);
        assert_eq!(
            joined,
            parse(&[
                "--batteryLevel",
                "70",
                "--operatorName",
                "",
                "--time",
                "a=b"
            ])
        );
        assert!(joined.is_ok());
        for bad in [
            &[][..],
            &["--batteryLevel=101"],
            &["--batteryLevel"],
            &["--x=1"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_push_may_leave_the_app_to_its_payload() {
        assert_eq!(
            parse_simctl_args(&vecs(&["push", "booted", "a.json"])),
            Ok(SimctlCommand::Push {
                device: "booted".to_owned(),
                bundle_id: None,
                payload_path: PathBuf::from("a.json"),
            })
        );
        assert!(simctl_command_reads_stdin(&vecs(&["push", "booted", "-"])));
        assert!(parse_simctl_args(&vecs(&["push", "booted"])).is_err());
        assert!(parse_simctl_args(&vecs(&["push", "booted", "a", "b", "c"])).is_err());
    }

    #[test]
    fn a_route_needs_two_waypoints_or_standard_input() {
        let start = |args: &[&str]| vecs(&[&["location", "booted", "start"], args].concat());
        assert!(simctl_command_reads_stdin(&start(&["--speed=25", "-"])));
        assert!(!simctl_command_reads_stdin(&start(&["1,2", "3,4"])));
        assert!(parse_simctl_args(&start(&["1,2", "3,4"])).is_ok());
        // The simulator refuses a single waypoint, not the parser.
        assert!(parse_simctl_args(&start(&["1,2"])).is_ok());
        for bad in [&[][..], &["1,2", "-"], &["-", "1,2"], &["-", "-"]] {
            assert!(parse_simctl_args(&start(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_wave3_location_privacy_media_log_cmds() {
        assert_eq!(
            parse_simctl_args(&vecs(&["location", "booted", "set", "37.7749,-122.4194"])).unwrap(),
            SimctlCommand::Location {
                device: "booted".to_owned(),
                action: LocationAction::Set {
                    lat: "37.7749".to_owned(),
                    lon: "-122.4194".to_owned(),
                },
            }
        );
        assert!(parse_simctl_args(&vecs(&["location", "booted", "set", "abc,def"])).is_err());
        assert_eq!(
            parse_simctl_args(&vecs(&[
                "privacy",
                "booted",
                "grant",
                "photos",
                "com.apple.mobileslideshow"
            ]))
            .unwrap(),
            SimctlCommand::Privacy {
                device: "booted".to_owned(),
                action: PrivacyAction::Grant,
                service: "photos".to_owned(),
                bundle_id: Some("com.apple.mobileslideshow".to_owned()),
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["addmedia", "booted", "/tmp/a.png", "/tmp/b.mov"])).unwrap(),
            SimctlCommand::AddMedia {
                device: "booted".to_owned(),
                paths: vec![PathBuf::from("/tmp/a.png"), PathBuf::from("/tmp/b.mov")],
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&[
                "log",
                "booted",
                "stream",
                "--predicate",
                "SpringBoard",
                "--timeout",
                "3"
            ]))
            .unwrap(),
            SimctlCommand::Log {
                device: "booted".to_owned(),
                action: LogAction::Stream {
                    predicate: Some("SpringBoard".to_owned()),
                    style: None,
                    timeout_secs: Some(3),
                },
            }
        );
        assert!(
            parse_simctl_args(&vecs(&[
                "status_bar",
                "booted",
                "override",
                "--wifiBars",
                "9"
            ]))
            .is_err()
        );
        assert!(parse_simctl_args(&vecs(&["privacy", "booted", "grant", "photos"])).is_err());
    }
}
