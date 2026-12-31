//! Additional Apple `simctl` parity verbs (`clone`, `rename`, `pair`, `unpair`,
//! `pair_activate`, `keychain`, `listapps`, `appinfo`, `getenv`) for Stage I.

use std::collections::{BTreeMap, hash_map::DefaultHasher};
use std::fs;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use xsim_runtime::manifest::SpawnEnv;

use crate::command_table::{command_help, render_simctl_help};
use crate::dev_ops::{BootedSession, invoke_appctl, nonce_tag, stage_log_file};
use crate::execute::{
    LoadedState, SimctlContext, SimctlOutcome, active_state_label, booted_flags_for_selector,
    find_device_runtime, json_outcome, load_reconciled_state, push_fmt, resolve_device_and_session,
};
use crate::ns_error::{NsError, not_booted};
use crate::parse_error::wrong_usage;
use crate::session::{SessionState, ensure_device_dir, remove_dir_tree};
use crate::store::{
    DataContainers, DeviceSet, SessionRecord, StoredDevice, StoredPair, device_layout,
    generate_uuid_v4_upper, load_device_set, lock_device_set, lock_file, now_epoch_secs,
    read_app_plist, resolve_device, resolve_pair, save_device_set, update_device_set, write_atomic,
};
use crate::template::clone_data_tree;
use crate::{EXIT_INVALID_DEVICE, EXIT_USAGE, SimctlCommand, SimctlParseError};

const PEM_BEGIN_CERT: &str = "-----BEGIN CERTIFICATE-----";
const PEM_END_CERT: &str = "-----END CERTIFICATE-----";

/// Action parsed for `simctl keychain <device> <action>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeychainAction {
    /// Add a root CA certificate (`add-root-cert <path>`).
    AddRootCert { path: PathBuf },
    /// Add a leaf/intermediate certificate (`add-cert <path>`).
    AddCert { path: PathBuf },
    /// Reset the device trust store and keychain artifacts (`reset`).
    Reset,
}

/// Summary of one endpoint in a `simctl list pairs` JSON entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PairDeviceSummary {
    pub name: String,
    pub udid: String,
    pub state: String,
}

/// One device pair entry in `simctl list pairs --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PairJsonEntry {
    pub watch: PairDeviceSummary,
    pub phone: PairDeviceSummary,
    pub state: String,
}

/// JSON wrapper for `simctl list pairs --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PairsListJson {
    pub pairs: BTreeMap<String, PairJsonEntry>,
}

/// Detailed app record emitted by `simctl listapps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ListedAppEntry {
    pub application_type: String,
    pub bundle: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_container: Option<String>,
    #[serde(rename = "CFBundleDisplayName")]
    pub cf_bundle_display_name: String,
    #[serde(rename = "CFBundleExecutable")]
    pub cf_bundle_executable: String,
    #[serde(rename = "CFBundleIdentifier")]
    pub cf_bundle_identifier: String,
    #[serde(rename = "CFBundleName")]
    pub cf_bundle_name: String,
    #[serde(rename = "CFBundleVersion")]
    pub cf_bundle_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_container: Option<String>,
    pub group_containers: BTreeMap<String, String>,
    pub path: String,
    #[serde(rename = "SBAppTags")]
    pub sb_app_tags: Vec<String>,
    /// Whether the system hides this app, so that `listapps` leaves it out.
    #[serde(skip)]
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CertIndexEntry {
    kind: String,
    file: String,
    digest: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct CertIndex {
    schema: String,
    entries: Vec<CertIndexEntry>,
}

/// Parse `simctl clone <device> <new name>`.
///
/// # Errors
/// Returns [`SimctlParseError`] if arguments are missing or extra.
pub(crate) fn parse_clone(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, new_name) = parse_device_and_name("clone", "<new name>", args)?;
    Ok(SimctlCommand::Clone { device, new_name })
}

/// Parse `simctl rename <device> <name>`.
///
/// # Errors
/// Returns [`SimctlParseError`] when an argument is missing or blank, or for extra arguments.
pub(crate) fn parse_rename(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, name) = parse_device_and_name("rename", "<name>", args)?;
    Ok(SimctlCommand::Rename { device, name })
}

fn parse_device_and_name(
    subcommand: &'static str,
    name_arg: &'static str,
    args: &[String],
) -> Result<(String, String), SimctlParseError> {
    let missing = |arg| SimctlParseError::MissingArg { subcommand, arg };
    let device = args.first().ok_or_else(|| missing("<device>"))?;
    let name = args
        .get(1)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| missing(name_arg))?;
    if let Some(extra) = args.get(2) {
        return Err(SimctlParseError::UnknownFlag {
            subcommand,
            flag: extra.clone(),
        });
    }
    Ok((device.clone(), name.clone()))
}

/// Parse `simctl pair <watch device> <phone device>`.
///
/// # Errors
/// Returns [`SimctlParseError`] if arguments are missing or extra.
pub(crate) fn parse_pair(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some(watch_device) = args.first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "pair",
            arg: "<watch device>",
        });
    };
    let Some(phone_device) = args.get(1) else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "pair",
            arg: "<phone device>",
        });
    };
    if let Some(extra) = args.get(2) {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "pair",
            flag: extra.clone(),
        });
    }
    Ok(SimctlCommand::Pair {
        watch_device: watch_device.clone(),
        phone_device: phone_device.clone(),
    })
}

/// Parse `simctl unpair <pair>`.
///
/// # Errors
/// Returns [`SimctlParseError`] if `<pair>` is missing or extra args are passed.
pub(crate) fn parse_unpair(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some(pair) = args.first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "unpair",
            arg: "<pair>",
        });
    };
    if let Some(extra) = args.get(1) {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "unpair",
            flag: extra.clone(),
        });
    }
    Ok(SimctlCommand::Unpair { pair: pair.clone() })
}

/// Parse `simctl pair_activate <pair>`.
///
/// # Errors
/// Returns [`SimctlParseError`] if `<pair>` is missing or extra args are passed.
pub(crate) fn parse_pair_activate(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some(pair) = args.first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "pair_activate",
            arg: "<pair>",
        });
    };
    if let Some(extra) = args.get(1) {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "pair_activate",
            flag: extra.clone(),
        });
    }
    Ok(SimctlCommand::PairActivate { pair: pair.clone() })
}

/// Parse `simctl keychain <device> add-root-cert|add-cert|reset`.
///
/// # Errors
/// Returns [`SimctlParseError`] on invalid subcommand or missing path.
pub(crate) fn parse_keychain(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some(device) = args.first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "keychain",
            arg: "<device>",
        });
    };
    let Some(op) = args.get(1) else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "keychain",
            arg: "<add-root-cert|add-cert|reset>",
        });
    };
    let rest = args.get(2..).unwrap_or_default();
    let action = parse_keychain_action(op, rest)?;
    Ok(SimctlCommand::Keychain {
        device: device.clone(),
        action,
    })
}

fn parse_keychain_action(op: &str, rest: &[String]) -> Result<KeychainAction, SimctlParseError> {
    match op {
        "add-root-cert" => match rest {
            [path] => Ok(KeychainAction::AddRootCert {
                path: PathBuf::from(path),
            }),
            [] => Err(SimctlParseError::MissingArg {
                subcommand: "keychain",
                arg: "<cert path>",
            }),
            _ => Err(SimctlParseError::UnknownFlag {
                subcommand: "keychain",
                flag: rest.get(1).cloned().unwrap_or_default(),
            }),
        },
        "add-cert" => match rest {
            [path] => Ok(KeychainAction::AddCert {
                path: PathBuf::from(path),
            }),
            [] => Err(SimctlParseError::MissingArg {
                subcommand: "keychain",
                arg: "<cert path>",
            }),
            _ => Err(SimctlParseError::UnknownFlag {
                subcommand: "keychain",
                flag: rest.get(1).cloned().unwrap_or_default(),
            }),
        },
        // Whatever follows is ignored, as on a Mac.
        "reset" => Ok(KeychainAction::Reset),
        _ => Err(SimctlParseError::UnknownAction {
            subcommand: "keychain",
            action: op.to_owned(),
        }),
    }
}

/// Parse `simctl listapps <device> [--json|-j]`.
///
/// # Errors
/// Returns [`SimctlParseError`] when `<device>` is missing or flags are invalid.
pub(crate) fn parse_listapps(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut device: Option<String> = None;
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "-j" | "--json" => json = true,
            _ if arg.starts_with('-') => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "listapps",
                    flag: arg.clone(),
                });
            }
            _ if device.is_none() => device = Some(arg.clone()),
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "listapps",
                    flag: arg.clone(),
                });
            }
        }
    }
    let Some(device) = device else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "listapps",
            arg: "<device>",
        });
    };
    Ok(SimctlCommand::ListApps { device, json })
}

/// Parse `simctl getenv <device> <variable name>`.
///
/// # Errors
/// Returns [`SimctlParseError`] when device or variable name is missing.
pub(crate) fn parse_getenv(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some(device) = args.first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "getenv",
            arg: "<device>",
        });
    };
    let Some(variable) = args.get(1).filter(|s| !s.trim().is_empty()) else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "getenv",
            arg: "<variable name>",
        });
    };
    if let Some(extra) = args.get(2) {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "getenv",
            flag: extra.clone(),
        });
    }
    Ok(SimctlCommand::GetEnv {
        device: device.clone(),
        variable: variable.clone(),
    })
}

/// Execute Stage I parity verbs (`clone`, `rename`, `pair`, `unpair`, `pair_activate`, `keychain`,
/// `listapps`, `appinfo`, `getenv`) dispatched from [`crate::execute::execute_simctl`].
pub(crate) fn execute_stage_i_cmd(ctx: &SimctlContext, cmd: &SimctlCommand) -> SimctlOutcome {
    match cmd {
        SimctlCommand::Clone { device, new_name } => exec_clone(ctx, device, new_name),
        SimctlCommand::Rename { device, name } => exec_rename(ctx, device, name),
        SimctlCommand::Diagnose(options) => crate::diagnose::exec_diagnose(ctx, options),
        SimctlCommand::Pair {
            watch_device,
            phone_device,
        } => exec_pair(ctx, watch_device, phone_device),
        SimctlCommand::Unpair { pair } => exec_unpair(ctx, pair),
        SimctlCommand::PairActivate { pair } => exec_pair_activate(ctx, pair),
        SimctlCommand::Keychain { device, action } => exec_keychain(ctx, device, action),
        SimctlCommand::ListApps { device, json } => exec_listapps(ctx, device, *json),
        SimctlCommand::AppInfo { device, bundle_id } => exec_appinfo(ctx, device, bundle_id),
        SimctlCommand::GetEnv { device, variable } => exec_getenv(ctx, device, variable),
        SimctlCommand::Help { subcommand } => exec_help(subcommand.as_deref()),
        SimctlCommand::Version => exec_version(),
        SimctlCommand::XcTest { action } => crate::xctest::exec_xctest(ctx, action),
        SimctlCommand::A11y { action } => crate::a11y::exec_a11y(ctx, action),
        SimctlCommand::WebInspector { action } => {
            crate::web_inspector::exec_web_inspector(ctx, action)
        }
        SimctlCommand::Profile { action } => crate::profiler::exec_profile(ctx, action),
        SimctlCommand::Net { action } => crate::net_mock::exec_net(ctx, action),
        SimctlCommand::DebugServer { action } => crate::gdb_stub::exec_debugserver(ctx, action),
        _ => SimctlOutcome::err(1, "unhandled Stage I simctl command"),
    }
}

const HELP_OF_HELP: &str = "Prints the usage for a given subcommand.";

fn exec_help(subcommand: Option<&str>) -> SimctlOutcome {
    let Some(name) = subcommand else {
        return SimctlOutcome::ok_text(render_simctl_help());
    };
    match command_help(name) {
        // Apple prints this on standard error, although nothing went wrong.
        Some(help) => SimctlOutcome {
            stderr: help,
            ..SimctlOutcome::ok_text(String::new())
        },
        None if name == "help" => SimctlOutcome {
            exit_code: 0,
            ..wrong_usage("help", HELP_OF_HELP)
        },
        // As Apple's tool, which doesn't repeat the unknown name.
        None => wrong_usage("help", HELP_OF_HELP),
    }
}

/// The form of `what`, which some tools read the version from.
fn exec_version() -> SimctlOutcome {
    let version = env!("CARGO_PKG_VERSION");
    SimctlOutcome::ok_text(format!("@(#)PROGRAM:simctl  PROJECT:xsim-{version}\n"))
}

/// Execute `simctl clone <device> <new name>`.
pub(crate) fn exec_clone(ctx: &SimctlContext, device_sel: &str, new_name: &str) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let source = match resolve_device(&state.set.devices, &state.booted_flags, device_sel) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let _guard = match crate::execute::offline_guard(ctx, &source) {
        Ok(guard) => guard,
        Err(mut err) => {
            err.stderr = err
                .stderr
                .replace("Unable to lookup in", "Unable to clone device in");
            return err;
        }
    };
    let new_udid = match generate_uuid_v4_upper() {
        Ok(u) => u,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let src_layout = device_layout(&ctx.paths, &source.udid);
    let dst_layout = device_layout(&ctx.paths, &new_udid);
    if let Err(err) = fs::create_dir_all(&dst_layout.device_dir) {
        return SimctlOutcome::err(1, format!("create cloned device dir: {err}"));
    }
    let copy_res = if src_layout.data_dir.exists() {
        clone_data_tree(&src_layout.data_dir, &dst_layout.data_dir, ctx.engine)
    } else {
        ensure_device_dir(&dst_layout.data_dir, ctx.engine)
    };
    if let Err(err) = copy_res {
        drop(remove_dir_tree(&dst_layout.device_dir, ctx.engine));
        return SimctlOutcome::err(1, err);
    }
    let stored = StoredDevice {
        udid: new_udid.clone(),
        name: new_name.to_owned(),
        device_type_identifier: source.device_type_identifier,
        runtime_identifier: source.runtime_identifier,
        created_at_epoch_s: now_epoch_secs(),
        last_booted_at: None,
    };
    if let Err(err) = update_device_set(&ctx.paths, |set| {
        set.devices.push(stored);
        Ok(())
    }) {
        drop(remove_dir_tree(&dst_layout.device_dir, ctx.engine));
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(format!("{new_udid}\n"))
}

/// Execute `simctl rename <device> <name>`, in any state of the device.
pub(crate) fn exec_rename(ctx: &SimctlContext, device_sel: &str, name: &str) -> SimctlOutcome {
    let mut exit_code = 1;
    let result = update_device_set(&ctx.paths, |set| {
        let flags = booted_flags_for_selector(&ctx.paths, &set.devices, device_sel)?;
        let udid = resolve_device(&set.devices, &flags, device_sel)
            .map(|dev| dev.udid.clone())
            .map_err(|(code, message)| {
                exit_code = code;
                message
            })?;
        for dev in set.devices.iter_mut().filter(|dev| dev.udid == udid) {
            name.clone_into(&mut dev.name);
        }
        Ok(())
    });
    match result {
        Ok(()) => SimctlOutcome::ok_text(String::new()),
        Err(err) => SimctlOutcome::err(exit_code, err),
    }
}

/// Execute `simctl pair <watch device> <phone device>`.
pub(crate) fn exec_pair(ctx: &SimctlContext, watch_sel: &str, phone_sel: &str) -> SimctlOutcome {
    let mut refused = None;
    let result = update_device_set(&ctx.paths, |set| {
        // Boot flags are positional and must refer to this locked device ordering.
        let flags = if watch_sel == "booted" || phone_sel == "booted" {
            load_reconciled_state(ctx)?.booted_flags
        } else {
            Vec::new()
        };
        let mut resolve = |selector| {
            resolve_device(&set.devices, &flags, selector).map_err(|(code, message)| {
                refused = Some(SimctlOutcome::err(code, message));
                String::new()
            })
        };
        let watch = resolve(watch_sel)?;
        let phone = resolve(phone_sel)?;
        validate_watch_phone_pair(set, watch, phone)
            .inspect_err(|reason| refused = Some(not_pairable(reason)))?;
        let pair_udid = generate_uuid_v4_upper()?;
        deactivate_related_pairs(&mut set.pairs, &watch.udid, &phone.udid);
        set.pairs.push(StoredPair {
            pair_udid: pair_udid.clone(),
            watch_udid: watch.udid.clone(),
            phone_udid: phone.udid.clone(),
            active: true,
        });
        Ok(pair_udid)
    });
    match result {
        Ok(pair_udid) => SimctlOutcome::ok_text(format!("{pair_udid}\n")),
        Err(err) => refused.unwrap_or_else(|| SimctlOutcome::err(1, err)),
    }
}

fn not_pairable(reason: &str) -> SimctlOutcome {
    let lines = ["Unable to pair devices", reason];
    let cause = NsError::new("com.apple.CoreSimulator.SimDevicePairingTest", 2);
    NsError::sim(403).outcome_from(&lines, cause, &lines)
}

/// Execute `simctl unpair <pair>`.
pub(crate) fn exec_unpair(ctx: &SimctlContext, pair_sel: &str) -> SimctlOutcome {
    let _guard = match lock_device_set(&ctx.paths) {
        Ok(g) => g,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let mut set = match load_device_set(&ctx.paths) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let target_udid = match resolve_pair(&set.pairs, pair_sel) {
        Ok(p) => p.pair_udid.clone(),
        Err(err) => return SimctlOutcome::err(EXIT_INVALID_DEVICE, err),
    };
    set.pairs.retain(|p| p.pair_udid != target_udid);
    if let Err(err) = save_device_set(&ctx.paths, &set) {
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(String::new())
}

/// Execute `simctl pair_activate <pair>`.
pub(crate) fn exec_pair_activate(ctx: &SimctlContext, pair_sel: &str) -> SimctlOutcome {
    let _guard = match lock_device_set(&ctx.paths) {
        Ok(g) => g,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let mut set = match load_device_set(&ctx.paths) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let target = match resolve_pair(&set.pairs, pair_sel) {
        Ok(p) => p.clone(),
        Err(err) => return SimctlOutcome::err(EXIT_INVALID_DEVICE, err),
    };
    deactivate_related_pairs(&mut set.pairs, &target.watch_udid, &target.phone_udid);
    for pair in &mut set.pairs {
        if pair.pair_udid == target.pair_udid {
            pair.active = true;
        }
    }
    if let Err(err) = save_device_set(&ctx.paths, &set) {
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(String::new())
}

/// Execute `simctl keychain <device> <action>`.
pub(crate) fn exec_keychain(
    ctx: &SimctlContext,
    device_sel: &str,
    action: &KeychainAction,
) -> SimctlOutcome {
    let (device, record, state, runtimes) = match resolve_device_and_session(ctx, device_sel) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    match (state, record) {
        (SessionState::Booted, Some(rec)) => {
            exec_keychain_resolved(ctx, &BootedSession::new(&device, &rec, &runtimes), action)
        }
        (SessionState::Booted, None) => SimctlOutcome::err(
            crate::EXIT_UNSUPPORTED,
            "simctl keychain: in-guest appctl bridge is unavailable",
        ),
        (SessionState::Booting, _) => not_booted("Booting"),
        (SessionState::Standby, _) => not_booted("Standby"),
        (SessionState::Dead, _) => match crate::execute::offline_guard(ctx, &device) {
            Ok(_guard) => apply_keychain(ctx, &device, action, None),
            Err(err) => err,
        },
    }
}

pub(crate) fn exec_keychain_resolved(
    ctx: &SimctlContext,
    session: &BootedSession<'_>,
    action: &KeychainAction,
) -> SimctlOutcome {
    match session.appctl("keychain") {
        Ok(bridge) => apply_keychain(ctx, session.device, action, Some((session.record, &bridge))),
        Err(err) => err,
    }
}

fn apply_keychain(
    ctx: &SimctlContext,
    device: &StoredDevice,
    action: &KeychainAction,
    live: Option<(&SessionRecord, &str)>,
) -> SimctlOutcome {
    let data_dir = device_layout(&ctx.paths, &device.udid).data_dir;
    let dir = data_dir.join("Library/Keychains");
    if let Err(err) = crate::safe_path::reject_symlink_ancestors(&data_dir, &dir) {
        return SimctlOutcome::err(1, err);
    }
    if let Err(err) = ensure_device_dir(&dir, ctx.engine) {
        return SimctlOutcome::err(1, err);
    }
    let _guard = match lock_file(&dir.join(".xsim-keychain.lock")) {
        Ok(lock) => lock,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    match action {
        KeychainAction::Reset => {
            if let Some((rec, bridge)) = live {
                if let Err(err) =
                    invoke_appctl(rec, bridge, "keychain", &["keychain-reset".to_owned()])
                {
                    return err;
                }
                let certs_dir = dir.join("xsim-certs");
                match crate::safe_path::ensure_confined_dir_exists(&data_dir, &certs_dir) {
                    Ok(true) => {
                        if let Err(err) = remove_dir_tree(&certs_dir, ctx.engine) {
                            return SimctlOutcome::err(1, err);
                        }
                    }
                    Ok(false) => {}
                    Err(err) => return SimctlOutcome::err(1, err),
                }
                SimctlOutcome::ok_text(String::new())
            } else {
                reset_keychain_dir(&dir, ctx.engine)
            }
        }
        KeychainAction::AddRootCert { path } => install_certs(ctx, &dir, path, "root", live),
        KeychainAction::AddCert { path } => install_certs(ctx, &dir, path, "cert", live),
    }
}

/// Execute `simctl listapps <device> [--json]`.
pub(crate) fn exec_listapps(ctx: &SimctlContext, device_sel: &str, json: bool) -> SimctlOutcome {
    match booted_device_apps(ctx, device_sel) {
        Ok(mut apps) => {
            apps.retain(|_, app| !app.hidden);
            if json {
                return json_outcome(&apps);
            }
            SimctlOutcome::ok_text(format_openstep_apps_plist(&apps))
        }
        Err(err) => err,
    }
}

/// Execute `simctl appinfo <device> <app bundle identifier>`.
fn exec_appinfo(ctx: &SimctlContext, device_sel: &str, bundle_id: &str) -> SimctlOutcome {
    let apps = match booted_device_apps(ctx, device_sel) {
        Ok(apps) => apps,
        Err(err) => return err,
    };
    let mut out = String::from("{\n");
    match apps.get(bundle_id) {
        Some(app) => push_plist_app(&mut out, "    ", app),
        // Apple describes an app that isn't there by its name alone.
        None => push_plist_kv(&mut out, "    ", "CFBundleIdentifier", bundle_id),
    }
    out.push_str("}\n");
    SimctlOutcome::ok_text(out)
}

fn booted_device_apps(
    ctx: &SimctlContext,
    device_sel: &str,
) -> Result<BTreeMap<String, ListedAppEntry>, SimctlOutcome> {
    let (device, _rec, sess_state, runtimes) = resolve_device_and_session(ctx, device_sel)
        .map_err(|(code, msg)| SimctlOutcome::err(code, msg))?;
    if sess_state != SessionState::Booted {
        let state_label = active_state_label(sess_state).unwrap_or("Shutdown");
        return Err(not_booted(state_label));
    }
    let runtime_root =
        find_device_runtime(&runtimes, &device).map(|rt| rt.manifest.runtime_root.clone());
    Ok(collect_installed_apps(
        &device_layout(&ctx.paths, &device.udid).data_dir,
        runtime_root.as_deref(),
    ))
}

/// Execute `simctl getenv <device> <variable name>`.
/// What is known of the environment before the start.
fn stopped_env(
    ctx: &SimctlContext,
    device: &StoredDevice,
    runtime: Option<&xsim_runtime::DiscoveredRuntime>,
) -> BTreeMap<String, String> {
    let home = device_layout(&ctx.paths, &device.udid).data_dir;
    let mut env = vec![
        ("HOME", home.display().to_string()),
        ("CFFIXED_USER_HOME", home.display().to_string()),
        ("SIMULATOR_DEVICE_NAME", device.name.clone()),
        ("SIMULATOR_UDID", device.udid.to_ascii_uppercase()),
    ];
    if let Some(runtime) = runtime {
        let build = &runtime.build_version;
        env.push(("SIMULATOR_RUNTIME_BUILD_VERSION", build.clone()));
        env.push(("SIMULATOR_RUNTIME_VERSION", runtime.version.clone()));
    }
    env.into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

pub(crate) fn exec_getenv(ctx: &SimctlContext, device_sel: &str, variable: &str) -> SimctlOutcome {
    let (device, maybe_rec, sess_state, runtimes) =
        match resolve_device_and_session(ctx, device_sel) {
            Ok(tuple) => tuple,
            Err((code, msg)) => return SimctlOutcome::err(code, msg),
        };
    let env_map = match (sess_state, &maybe_rec) {
        (SessionState::Booted, Some(rec)) => read_spawn_env_map(&rec.session_dir),
        (SessionState::Dead, _) => {
            stopped_env(ctx, &device, find_device_runtime(&runtimes, &device))
        }
        _ => return not_booted(active_state_label(sess_state).unwrap_or("Shutdown")),
    };
    match env_map.get(variable) {
        Some(val) => SimctlOutcome::ok_text(format!("{val}\n")),
        None if sess_state == SessionState::Dead => NsError::sim(405).outcome(&[&format!(
            "Unable to getenv(\"{variable}\") while not booting or booted.  Current state: Shutdown"
        )]),
        None => SimctlOutcome {
            exit_code: 0,
            stdout: String::new(),
            stderr: format!("'{variable}' not found\n"),
            raw_stdout: None,
        },
    }
}

/// Build the `pairs` object map for `simctl list`.
pub(crate) fn build_pair_map(state: &LoadedState) -> BTreeMap<String, PairJsonEntry> {
    let mut out = BTreeMap::new();
    for pair in &state.set.pairs {
        let Some(watch) = state.set.devices.iter().find(|d| d.udid == pair.watch_udid) else {
            continue;
        };
        let Some(phone) = state.set.devices.iter().find(|d| d.udid == pair.phone_udid) else {
            continue;
        };
        let watch_state = device_state_for_udid(state, &watch.udid);
        let phone_state = device_state_for_udid(state, &phone.udid);
        let pair_state = if !pair.active {
            "(inactive)".to_owned()
        } else if watch_state == "Booted" && phone_state == "Booted" {
            "(active, connected)".to_owned()
        } else {
            "(active, disconnected)".to_owned()
        };
        out.insert(
            pair.pair_udid.clone(),
            PairJsonEntry {
                watch: PairDeviceSummary {
                    name: watch.name.clone(),
                    udid: watch.udid.clone(),
                    state: watch_state,
                },
                phone: PairDeviceSummary {
                    name: phone.name.clone(),
                    udid: phone.udid.clone(),
                    state: phone_state,
                },
                state: pair_state,
            },
        );
    }
    out
}

/// Append plain-text `== Device Pairs ==` lines matching `xcrun simctl list`.
pub(crate) fn append_plain_pairs(out: &mut String, pairs: &BTreeMap<String, PairJsonEntry>) {
    out.push_str("== Device Pairs ==\n");
    for (pair_udid, entry) in pairs {
        out.push_str(pair_udid);
        out.push(' ');
        out.push_str(&entry.state);
        out.push('\n');
        append_pair_endpoint(out, "Watch", &entry.watch);
        append_pair_endpoint(out, "Phone", &entry.phone);
    }
}

fn append_pair_endpoint(out: &mut String, label: &str, dev: &PairDeviceSummary) {
    out.push_str("    ");
    out.push_str(label);
    out.push_str(": ");
    out.push_str(&dev.name);
    out.push_str(" (");
    out.push_str(&dev.udid);
    out.push_str(") (");
    out.push_str(&dev.state);
    out.push_str(")\n");
}

fn device_state_for_udid(state: &LoadedState, udid: &str) -> String {
    let idx = state.set.devices.iter().position(|d| d.udid == udid);
    let sess_state = idx
        .and_then(|i| state.session_states.get(i).copied())
        .unwrap_or(SessionState::Dead);
    active_state_label(sess_state)
        .unwrap_or("Shutdown")
        .to_owned()
}

fn is_watch_device(device: &StoredDevice) -> bool {
    let dt = &device.device_type_identifier;
    if dt.contains("Apple-Watch") {
        return true;
    }
    if dt.contains("iPhone")
        || dt.contains("iPad")
        || dt.contains("Apple-TV")
        || dt.contains("Apple-Vision")
    {
        return false;
    }
    device.name.to_ascii_lowercase().contains("watch")
}

fn is_phone_device(device: &StoredDevice) -> bool {
    let dt = &device.device_type_identifier;
    if dt.contains("iPhone") {
        return true;
    }
    if dt.contains("Apple-Watch")
        || dt.contains("iPad")
        || dt.contains("Apple-TV")
        || dt.contains("Apple-Vision")
    {
        return false;
    }
    device.name.to_ascii_lowercase().contains("iphone")
}

fn validate_watch_phone_pair(
    set: &DeviceSet,
    watch: &StoredDevice,
    phone: &StoredDevice,
) -> Result<(), String> {
    if !is_watch_device(watch) {
        return Err(format!(
            "Invalid watch device: {} ({})",
            watch.name, watch.udid
        ));
    }
    if !is_phone_device(phone) {
        return Err(format!(
            "Invalid companion phone device: {} ({})",
            phone.name, phone.udid
        ));
    }
    if watch.udid == phone.udid {
        return Err("Watch and phone devices must be distinct".to_owned());
    }
    let dup = set
        .pairs
        .iter()
        .any(|p| p.watch_udid == watch.udid && p.phone_udid == phone.udid);
    if dup {
        return Err("Devices are already paired".to_owned());
    }
    Ok(())
}

fn deactivate_related_pairs(pairs: &mut [StoredPair], watch_udid: &str, phone_udid: &str) {
    for pair in pairs {
        if pair.watch_udid == watch_udid || pair.phone_udid == phone_udid {
            pair.active = false;
        }
    }
}

fn reset_keychain_dir(
    keychains_dir: &Path,
    engine: xsim_runtime::ContainerEngine,
) -> SimctlOutcome {
    let certs_dir = keychains_dir.join("xsim-certs");
    if certs_dir.exists()
        && let Err(err) = remove_dir_tree(&certs_dir, engine)
    {
        return SimctlOutcome::err(1, err);
    }
    for name in ["TrustStore.sqlite3", "keychain-2.db"]
        .into_iter()
        .flat_map(|base| ["", "-wal", "-shm", "-journal"].map(|suffix| format!("{base}{suffix}")))
    {
        let candidate = keychains_dir.join(name);
        if candidate.exists()
            && let Err(err) = fs::remove_file(&candidate)
        {
            return SimctlOutcome::err(1, format!("remove {}: {err}", candidate.display()));
        }
    }
    SimctlOutcome::ok_text(String::new())
}

fn install_certs(
    ctx: &SimctlContext,
    keychains_dir: &Path,
    path: &Path,
    kind: &str,
    live: Option<(&SessionRecord, &str)>,
) -> SimctlOutcome {
    let raw = if path == Path::new("-") {
        let Some(stdin_bytes) = ctx.stdin_bytes.as_deref() else {
            return SimctlOutcome::err(EXIT_USAGE, "missing certificate bytes on stdin");
        };
        stdin_bytes.to_vec()
    } else {
        match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let name = path.file_name().unwrap_or_default().display();
                return NsError::new("NSCocoaErrorDomain", 260).request(
                    "Simulator device failed to complete the requested operation.",
                    &format!("The file “{name}” couldn’t be opened because there is no such file."),
                    "The file doesn’t exist.",
                );
            }
            Err(err) => return not_a_certificate(&format!("{}: {err}", path.display())),
        }
    };
    // Preserve offline staging of opaque DER sequences accepted by the original
    // keychain importer. Only X.509 certificates can enter trustd or the live bridge.
    if live.is_none() && is_opaque_der_sequence(&raw) {
        if let Err(err) = write_cert_artifacts(keychains_dir, &[raw], kind, ctx.engine) {
            return SimctlOutcome::err(1, err);
        }
        let mut outcome = SimctlOutcome::ok_text(String::new());
        outcome
            .stderr
            .push_str("simctl keychain: staged non-X.509 DER only, trust store unchanged\n");
        return outcome;
    }
    let ders = match parse_certificates(&raw) {
        Ok(list) => list,
        Err(err) => return not_a_certificate(&err),
    };
    let rows: Result<Vec<_>, _> = ders.iter().map(|der| trust_row(der)).collect();
    let rows = match rows {
        Ok(rows) => rows,
        Err(err) => return not_a_certificate(&err),
    };
    let result = write_cert_artifacts(keychains_dir, &ders, kind, ctx.engine).and_then(|()| {
        if live.is_none() || kind != "root" {
            write_trust_store(keychains_dir, &rows)?;
        }
        Ok(())
    });
    if let Err(err) = result {
        return SimctlOutcome::err(1, err);
    }
    if let Some((record, bridge)) = live {
        for der in ders {
            let name = format!("stage-cert-{}.der", nonce_tag());
            let (host, guest) = match stage_log_file(record, &name, &der) {
                Ok(paths) => paths,
                Err(err) => return SimctlOutcome::err(1, err),
            };
            let args = ["keychain-add-root".to_owned(), guest];
            let reply = invoke_appctl(record, bridge, "keychain", &args);
            drop(fs::remove_file(host));
            if let Err(err) = reply {
                return err;
            }
        }
    }
    SimctlOutcome::ok_text(String::new())
}

fn not_a_certificate(detail: &str) -> SimctlOutcome {
    NsError::posix(22).request(
        "Simulator device failed to complete the requested operation.",
        &format!("Failed to read certificate ({detail})"),
        "Certificate is not a supported CER or PEM certificate file",
    )
}

struct TrustRow<'a> {
    sha256: [u8; 32],
    subj: Vec<u8>,
    data: &'a [u8],
}

fn trust_row(der: &[u8]) -> Result<TrustRow<'_>, String> {
    let subj = normalized_subject(der)
        .ok_or_else(|| "invalid X.509 certificate: malformed DER or subject".to_owned())?;
    Ok(TrustRow {
        sha256: Sha256::digest(der).into(),
        subj,
        data: der,
    })
}

fn write_trust_store(dir: &Path, rows: &[TrustRow<'_>]) -> Result<(), String> {
    use rusqlite::{Connection, OpenFlags, params};

    let path = dir.join("TrustStore.sqlite3");
    let mut settings = Vec::new();
    plist::Value::Array(Vec::new())
        .to_writer_xml(&mut settings)
        .map_err(|e| e.to_string())?;
    let write = || -> rusqlite::Result<()> {
        let mut db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS tsettings(
            sha256 BLOB NOT NULL DEFAULT '', subj BLOB NOT NULL DEFAULT '',
            tset BLOB, data BLOB, uuid BLOB NOT NULL DEFAULT '', UNIQUE(sha256,uuid));
            CREATE INDEX IF NOT EXISTS isubj ON tsettings(subj);",
        )?;
        for row in rows {
            tx.execute(
                "INSERT OR REPLACE INTO tsettings(sha256,subj,tset,data,uuid)
                VALUES(?1,?2,?3,?4,x'')",
                params![row.sha256, row.subj, settings, row.data],
            )?;
        }
        tx.commit()
    };
    write().map_err(|e| format!("write TrustStore.sqlite3: {e}"))?;
    crate::io_cmd::open_path(&path, rustix::fs::OFlags::RDONLY)
        .and_then(|file| file.set_permissions(fs::Permissions::from_mode(0o666)))
        .map_err(|e| format!("set TrustStore.sqlite3 permissions: {e}"))
}

fn write_cert_artifacts(
    keychains_dir: &Path,
    ders: &[Vec<u8>],
    kind: &str,
    engine: xsim_runtime::ContainerEngine,
) -> Result<(), String> {
    let certs_dir = keychains_dir.join("xsim-certs");
    ensure_device_dir(&certs_dir, engine)?;
    let index_path = certs_dir.join("index.json");
    let mut index = load_cert_index(&index_path)?;
    let pem_name = if kind == "root" {
        "extra-roots.pem"
    } else {
        "extra-certs.pem"
    };
    let pem_path = certs_dir.join(pem_name);
    let mut pem_bundle = match fs::read_to_string(&pem_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(format!("read {pem_name}: {err}")),
    };
    for der in ders {
        let digest = fnv1a_hex(der);
        let file_name = format!("{kind}-{digest}.der");
        write_atomic(&certs_dir.join(&file_name), der)?;
        if !index
            .entries
            .iter()
            .any(|e| e.kind == kind && e.digest == digest)
        {
            index.entries.push(CertIndexEntry {
                kind: kind.to_owned(),
                file: file_name,
                digest,
            });
            pem_bundle.push_str(&encode_pem_cert(der));
        }
    }
    let json = serde_json::to_string_pretty(&index)
        .map_err(|err| format!("serialize cert index: {err}"))?;
    write_atomic(&pem_path, pem_bundle.as_bytes())?;
    write_atomic(&index_path, json.as_bytes())
}

fn load_cert_index(index_path: &Path) -> Result<CertIndex, String> {
    match fs::read_to_string(index_path) {
        Ok(raw) => serde_json::from_str(&raw).map_err(|err| format!("parse cert index: {err}")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(CertIndex {
            schema: "xsim.keychain.v1".to_owned(),
            entries: Vec::new(),
        }),
        Err(err) => Err(format!("read cert index: {err}")),
    }
}

fn parse_certificates(raw: &[u8]) -> Result<Vec<Vec<u8>>, String> {
    if let Ok(text) = std::str::from_utf8(raw)
        && text.contains("-----BEGIN ")
    {
        return parse_pem_certificates(text);
    }
    Ok(vec![raw.to_vec()])
}

fn parse_pem_certificates(text: &str) -> Result<Vec<Vec<u8>>, String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(begin) = rest.find(PEM_BEGIN_CERT) {
        let after_begin = rest
            .get(begin + PEM_BEGIN_CERT.len()..)
            .ok_or_else(|| "truncated PEM header".to_owned())?;
        let Some(end) = after_begin.find(PEM_END_CERT) else {
            return Err("unterminated PEM certificate block".to_owned());
        };
        let b64 = after_begin
            .get(..end)
            .ok_or_else(|| "invalid PEM slice".to_owned())?;
        let der = decode_base64(b64)?;
        out.push(der);
        rest = after_begin
            .get(end + PEM_END_CERT.len()..)
            .unwrap_or_default();
    }
    if out.is_empty() {
        return Err("no PEM certificate blocks found".to_owned());
    }
    Ok(out)
}

// Reject indefinite lengths, non-minimal long lengths and truncated fields.
fn take_der<'a>(input: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
    let [actual, first, rest @ ..] = *input else {
        return None;
    };
    if *actual != tag {
        return None;
    }
    let (len, body) = if *first < 128 {
        (usize::from(*first), rest)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > size_of::<usize>() || rest.first() == Some(&0) {
            return None;
        }
        let (bytes, body) = rest.split_at_checked(count)?;
        let len = bytes.iter().fold(0usize, |n, b| (n << 8) | usize::from(*b));
        if len < 128 {
            return None;
        }
        (len, body)
    };
    let (content, tail) = body.split_at_checked(len)?;
    *input = tail;
    Some(content)
}

fn append_der(out: &mut Vec<u8>, tag: u8, body: &[u8]) -> Option<()> {
    out.push(tag);
    if body.len() < 128 {
        out.push(u8::try_from(body.len()).ok()?);
    } else {
        let bytes = body.len().to_be_bytes();
        let start = bytes.iter().position(|b| *b != 0)?;
        let len = bytes.get(start..)?;
        out.push(0x80 | u8::try_from(len.len()).ok()?);
        out.extend_from_slice(len);
    }
    out.extend_from_slice(body);
    Some(())
}

fn is_opaque_der_sequence(mut der: &[u8]) -> bool {
    const MIN_STAGED_DER_BYTES: usize = 8;
    if der.len() < MIN_STAGED_DER_BYTES {
        return false;
    }
    let Some(mut fields) = take_der(&mut der, 0x30) else {
        return false;
    };
    // X.509 begins with a TBSCertificate SEQUENCE. Never downgrade malformed certificates.
    if !der.is_empty() || fields.is_empty() || fields.first() == Some(&0x30) {
        return false;
    }
    while let Some(&tag) = fields.first() {
        if tag == 0 || take_der(&mut fields, tag).is_none() {
            return false;
        }
    }
    true
}

// trustd indexes normalized Name contents, excluding the outer SEQUENCE header.
fn normalized_subject(mut der: &[u8]) -> Option<Vec<u8>> {
    let mut cert = take_der(&mut der, 0x30)?;
    let mut tbs = take_der(&mut cert, 0x30)?;
    take_der(&mut cert, 0x30)?; // signature algorithm
    take_der(&mut cert, 0x03)?; // signature
    if !der.is_empty() || !cert.is_empty() {
        return None;
    }
    if tbs.first() == Some(&0xa0) {
        take_der(&mut tbs, 0xa0)?; // explicit version
    }
    for tag in [0x02, 0x30, 0x30, 0x30] {
        // serial, algorithm, issuer, validity
        take_der(&mut tbs, tag)?;
    }
    let mut subject = take_der(&mut tbs, 0x30)?;
    take_der(&mut tbs, 0x30)?; // subjectPublicKeyInfo
    let mut normalized = Vec::new();
    while !subject.is_empty() {
        let mut set = take_der(&mut subject, 0x31)?;
        let mut attributes = Vec::new();
        while !set.is_empty() {
            let attr = take_der(&mut set, 0x30)?;
            append_der(&mut attributes, 0x30, &normalize_attribute(attr)?)?;
        }
        append_der(&mut normalized, 0x31, &attributes)?;
    }
    Some(normalized)
}

fn normalize_attribute(mut attr: &[u8]) -> Option<Vec<u8>> {
    let oid = take_der(&mut attr, 0x06)?;
    let tag = *attr.first()?;
    let value = take_der(&mut attr, tag)?;
    if !attr.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    append_der(&mut out, 0x06, oid)?;
    if tag == 0x13 {
        // PrintableString folds case and runs of whitespace.
        let text = std::str::from_utf8(value).ok()?;
        let words: Vec<_> = text.split_ascii_whitespace().collect();
        append_der(
            &mut out,
            tag,
            words.join(" ").to_ascii_uppercase().as_bytes(),
        )?;
    } else {
        append_der(&mut out, tag, value)?;
    }
    Some(out)
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let filtered: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if filtered.is_empty() || !filtered.len().is_multiple_of(4) {
        return Err("invalid base64 certificate encoding".to_owned());
    }
    let mut out = Vec::with_capacity((filtered.len() / 4) * 3);
    let (chunks, _) = filtered.as_chunks::<4>();
    for &[c0, c1, c2, c3] in chunks {
        let v0 = b64_val(c0)?;
        let v1 = b64_val(c1)?;
        out.push((v0 << 2) | (v1 >> 4));
        if c2 != b'=' {
            let v2 = b64_val(c2)?;
            out.push((v1 << 4) | (v2 >> 2));
            if c3 != b'=' {
                let v3 = b64_val(c3)?;
                out.push((v2 << 6) | v3);
            }
        } else if c3 != b'=' {
            return Err("invalid base64 padding".to_owned());
        }
    }
    Ok(out)
}

fn b64_val(byte: u8) -> Result<u8, String> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err("invalid base64 character".to_owned()),
    }
}

fn encode_pem_cert(der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let b0 = usize::from(chunk.first().copied().unwrap_or(0));
        let b1 = usize::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = usize::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        push_b64_char(&mut b64, TABLE, (triple >> 18) & 0x3f);
        push_b64_char(&mut b64, TABLE, (triple >> 12) & 0x3f);
        if chunk.len() > 1 {
            push_b64_char(&mut b64, TABLE, (triple >> 6) & 0x3f);
        } else {
            b64.push('=');
        }
        if chunk.len() > 2 {
            push_b64_char(&mut b64, TABLE, triple & 0x3f);
        } else {
            b64.push('=');
        }
    }
    let mut out = format!("{PEM_BEGIN_CERT}\n");
    for line in b64.as_bytes().chunks(64) {
        if let Ok(s) = std::str::from_utf8(line) {
            out.push_str(s);
            out.push('\n');
        }
    }
    out.push_str(PEM_END_CERT);
    out.push('\n');
    out
}

fn push_b64_char(buf: &mut String, table: &[u8; 64], idx: usize) {
    if let Some(ch) = table.get(idx).copied() {
        buf.push(char::from(ch));
    }
}

fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        h1 ^= u64::from(*byte);
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
    }
    let mut hasher = DefaultHasher::new();
    bytes.len().hash(&mut hasher);
    h1.hash(&mut hasher);
    let h2 = hasher.finish();
    format!("{h1:016x}{h2:016x}")
}

fn read_spawn_env_map(session_dir: &Path) -> BTreeMap<String, String> {
    let Ok(raw) = fs::read_to_string(session_dir.join("spawn-env.json")) else {
        return BTreeMap::new();
    };
    serde_json::from_str::<SpawnEnv>(&raw).map_or_default(|env| env.env)
}

pub(crate) fn collect_installed_apps(
    data_dir: &Path,
    runtime_root: Option<&Path>,
) -> BTreeMap<String, ListedAppEntry> {
    let mut apps = BTreeMap::new();
    let mut containers = DataContainers::new(data_dir);
    let user_apps_root = data_dir.join("Containers/Bundle/Application");
    if let Ok(entries) = fs::read_dir(&user_apps_root) {
        for container in entries.flatten() {
            scan_app_dir(&container.path(), "User", &mut containers, &mut apps);
        }
    }
    if let Some(rt) = runtime_root {
        scan_app_dir(
            &rt.join("Applications"),
            "System",
            &mut containers,
            &mut apps,
        );
        let springboard = rt.join("System/Library/CoreServices/SpringBoard.app");
        if springboard.is_dir() {
            record_app_bundle(&springboard, "System", &mut containers, &mut apps);
            if let Some(app) = apps.get_mut("com.apple.springboard") {
                app.hidden = true;
            }
        }
    }
    apps
}

fn scan_app_dir(
    dir: &Path,
    app_type: &str,
    containers: &mut DataContainers<'_>,
    out: &mut BTreeMap<String, ListedAppEntry>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("app") && path.is_dir() {
            record_app_bundle(&path, app_type, containers, out);
        }
    }
}

fn record_app_bundle(
    app_path: &Path,
    app_type: &str,
    containers: &mut DataContainers<'_>,
    out: &mut BTreeMap<String, ListedAppEntry>,
) {
    let plist_path = app_path.join("Info.plist");
    let Ok(plist::Value::Dictionary(dict)) = read_app_plist(&plist_path) else {
        return;
    };
    let Some(bundle_id) = dict_str(&dict, "CFBundleIdentifier") else {
        return;
    };
    let entry = build_listed_app_entry(app_path, app_type, containers, &bundle_id, &dict);
    out.insert(entry.cf_bundle_identifier.clone(), entry);
}

fn dict_str(dict: &plist::Dictionary, key: &str) -> Option<String> {
    dict.get(key)
        .and_then(plist::Value::as_string)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn build_listed_app_entry(
    app_path: &Path,
    app_type: &str,
    containers: &mut DataContainers<'_>,
    bundle_id: &str,
    dict: &plist::Dictionary,
) -> ListedAppEntry {
    let stem = app_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("App")
        .to_owned();
    let bundle_name = dict_str(dict, "CFBundleName").unwrap_or_else(|| stem.clone());
    let display_name = localized_name(app_path)
        .or_else(|| dict_str(dict, "CFBundleDisplayName"))
        .unwrap_or_else(|| bundle_name.clone());
    let executable = dict_str(dict, "CFBundleExecutable").unwrap_or(stem);
    let version = dict_str(dict, "CFBundleVersion")
        .or_else(|| dict_str(dict, "CFBundleShortVersionString"))
        .unwrap_or_else(|| "1".to_owned());
    let data_container = Some(containers.resolve(bundle_id))
        .filter(|p| p.exists())
        .map(|p| folder_url(&p));
    // Some of Apple's apps run outside of the sandbox. iOS knows no containers of theirs, not even groups.
    let sandboxed = app_type == "User" || data_container.is_some();
    let group_containers = crate::app_groups::containers(containers.device_data_dir, app_path)
        .into_iter()
        .filter(|_| sandboxed)
        .map(|(name, path)| (name, folder_url(&path)))
        .collect();
    let user_folder = app_path.parent().filter(|_| app_type == "User");
    let sb_app_tags = app_tags(dict);
    let hidden = sb_app_tags.iter().any(|tag| tag == "hidden")
        || dict
            .get("LSApplicationLaunchProhibited")
            .and_then(plist::Value::as_boolean)
            .unwrap_or(false);
    ListedAppEntry {
        application_type: app_type.to_owned(),
        bundle: folder_url(app_path),
        bundle_container: user_folder.map(folder_url),
        cf_bundle_display_name: display_name,
        cf_bundle_executable: executable,
        cf_bundle_identifier: bundle_id.to_owned(),
        cf_bundle_name: bundle_name,
        cf_bundle_version: version,
        data_container,
        group_containers,
        path: app_path.display().to_string(),
        sb_app_tags,
        hidden,
    }
}

fn app_tags(dict: &plist::Dictionary) -> Vec<String> {
    let tags = dict.get("SBAppTags").and_then(plist::Value::as_array);
    tags.into_iter()
        .flatten()
        .filter_map(|tag| tag.as_string().map(str::to_owned))
        .collect()
}

/// The English name of an app, which can differ from the one in its `Info.plist`.
fn localized_name(app_path: &Path) -> Option<String> {
    let name = |path: &Path| {
        let strings = read_app_plist(path).ok()?;
        dict_str(strings.as_dictionary()?, "CFBundleDisplayName")
    };
    name(&app_path.join("en.lproj/InfoPlist.strings"))
        .or_else(|| name(&app_path.join("Base.lproj/InfoPlist.strings")))
}

fn folder_url(path: &Path) -> String {
    let url = url::Url::from_directory_path(path);
    url.map_or_else(|()| format!("file://{}/", path.display()), String::from)
}

fn format_openstep_apps_plist(apps: &BTreeMap<String, ListedAppEntry>) -> String {
    let mut out = String::from("{\n");
    for (bundle_id, app) in apps {
        out.push_str("    ");
        out.push_str(&format_openstep_atom(bundle_id));
        out.push_str(" =     {\n");
        push_plist_app(&mut out, "        ", app);
        out.push_str("    };\n");
    }
    out.push_str("}\n");
    out
}

fn push_plist_app(out: &mut String, indent: &str, app: &ListedAppEntry) {
    let mut push = |key, value: &str| push_plist_kv(out, indent, key, value);
    push("ApplicationType", &app.application_type);
    push("Bundle", &app.bundle);
    if let Some(folder) = &app.bundle_container {
        push("BundleContainer", folder);
    }
    push("CFBundleDisplayName", &app.cf_bundle_display_name);
    push("CFBundleExecutable", &app.cf_bundle_executable);
    push("CFBundleIdentifier", &app.cf_bundle_identifier);
    push("CFBundleName", &app.cf_bundle_name);
    push("CFBundleVersion", &app.cf_bundle_version);
    if let Some(dc) = &app.data_container {
        push("DataContainer", dc);
    }
    push_plist_groups(out, indent, &app.group_containers);
    push_plist_kv(out, indent, "Path", &app.path);
    push_plist_tags(out, indent, &app.sb_app_tags);
}

fn push_plist_tags(out: &mut String, indent: &str, tags: &[String]) {
    for part in [indent, "SBAppTags = ", indent, "(\n"] {
        out.push_str(part);
    }
    for (index, tag) in tags.iter().enumerate() {
        let comma = if index + 1 < tags.len() { "," } else { "" };
        push_fmt(
            out,
            format_args!("{indent}    {}{comma}\n", format_openstep_atom(tag)),
        );
    }
    out.push_str(indent);
    out.push_str(");\n");
}

fn push_plist_kv(out: &mut String, indent: &str, key: &str, value: &str) {
    out.push_str(indent);
    out.push_str(&format_openstep_atom(key));
    out.push_str(" = ");
    out.push_str(&format_openstep_atom(value));
    out.push_str(";\n");
}

fn push_plist_groups(out: &mut String, indent: &str, groups: &BTreeMap<String, String>) {
    // Apple's old property list style repeats the indentation before the brace.
    for part in [indent, "GroupContainers = ", indent, "{\n"] {
        out.push_str(part);
    }
    for (key, value) in groups {
        push_plist_kv(out, &format!("{indent}    "), key, value);
    }
    out.push_str(indent);
    out.push_str("};\n");
}

fn format_openstep_atom(val: &str) -> String {
    let bare = !val.is_empty() && val.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if bare {
        return val.to_owned();
    }
    let escaped = val.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[cfg(test)]
mod trust_store_tests {
    use super::*;

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated temporary test fixture")]
    fn refuse_symlink_database() {
        let dir = std::env::temp_dir().join(format!("trust-{}", nonce_tag()));
        fs::create_dir(&dir).unwrap();
        let target = dir.join("other");
        std::os::unix::fs::symlink(&target, dir.join("TrustStore.sqlite3")).unwrap();
        let result = write_trust_store(&dir, &[]);
        let untouched = !target.exists();
        fs::remove_dir_all(dir).unwrap();
        assert!(result.is_err() && untouched);
    }
}

#[cfg(test)]
mod app_list_tests {
    use super::*;

    fn seed_app(app: &Path, keys: &str) {
        fs::create_dir_all(app.join("en.lproj")).unwrap();
        fs::write(
            app.join("Info.plist"),
            format!("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>{keys}</dict></plist>"),
        )
        .unwrap();
    }

    #[test]
    fn system_apps_have_their_shown_name_and_know_whether_they_are_hidden() {
        let dir = PathBuf::from(format!("/tmp/apps {}", nonce_tag()));
        let (data, runtime) = (dir.join("data"), dir.join("runtime"));
        let apps = runtime.join("Applications");
        seed_app(
            &apps.join("Bridge.app"),
            "<key>CFBundleIdentifier</key><string>a.watch</string><key>CFBundleDisplayName</key><string>Old</string><key>SBAppTags</key><array><string>watch-companion</string><string>b</string></array>",
        );
        fs::write(
            apps.join("Bridge.app/en.lproj/InfoPlist.strings"),
            "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>CFBundleDisplayName</key><string>Watch</string></dict></plist>",
        )
        .unwrap();
        seed_app(
            &apps.join("Service.app"),
            "<key>CFBundleIdentifier</key><string>a.service</string><key>SBAppTags</key><array><string>hidden</string></array>",
        );
        seed_app(
            &apps.join("Stickers.app"),
            "<key>CFBundleIdentifier</key><string>a.stickers</string><key>LSApplicationLaunchProhibited</key><true/>",
        );
        seed_app(
            &runtime.join("System/Library/CoreServices/SpringBoard.app"),
            "<key>CFBundleIdentifier</key><string>com.apple.springboard</string>",
        );
        let found = collect_installed_apps(&data, Some(&runtime));
        let hidden: Vec<_> = found.values().map(|app| app.hidden).collect();
        assert_eq!(hidden, [true, true, false, true]);
        let watch = &found["a.watch"];
        assert_eq!(watch.cf_bundle_display_name, "Watch");
        assert_eq!(watch.bundle_container, None);
        // A space in a path is not a space in a URL.
        assert!(watch.bundle.starts_with("file:///"), "{}", watch.bundle);
        assert!(watch.bundle.contains("/apps%20"), "{}", watch.bundle);
        let mut text = String::new();
        push_plist_tags(&mut text, "  ", &watch.sb_app_tags);
        assert_eq!(
            text,
            "  SBAppTags =   (\n      \"watch-companion\",\n      b\n  );\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
