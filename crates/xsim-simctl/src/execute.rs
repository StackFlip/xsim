//! Execution engine dispatching `SimctlCommand` into device store, OCI session, and Apple-format output.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use xsim_core::env::XsimPaths;
use xsim_runtime::{ContainerEngine, DiscoveredRuntime, discover_prepared_runtimes};

use crate::session::{
    boot_device, extract_simctl_child_env, is_session_live, launch_app_in_device,
    probe_serve_health, record_video_device, screenshot_device, shutdown_device,
    spawn_in_device_with_env, wait_for_boot_ready,
};
use crate::store::{
    DeviceSet, SessionRecord, StoredDevice, device_layout, find_app_bundle, generate_uuid_v4_upper,
    load_device_set, load_session_record, now_epoch_secs, resolve_device, resolve_runtime,
    save_device_set,
};
use crate::{
    AppContainerKind, DeleteTarget, DeviceEntry, DeviceListJson, DeviceTypeEntry,
    DeviceTypeListJson, EXIT_INVALID_DEVICE, EXIT_INVALID_STATE, EXIT_OK, EXIT_UNSUPPORTED,
    EXIT_USAGE, EraseTarget, FullListJson, IoAction, ListFilter, RuntimeEntry, RuntimeListJson,
    SimctlCommand, SupportedDeviceTypeEntry,
};

/// Host execution context passed by `xsim cli` into [`execute_simctl`].
#[derive(Debug, Clone)]
pub struct SimctlContext {
    pub paths: XsimPaths,
    pub engine: ContainerEngine,
    pub env_vars: BTreeMap<String, String>,
}

/// Result of executing one `xsim simctl` invocation (`stdout` or raw PNG bytes + `stderr` + exit code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimctlOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub raw_stdout: Option<Vec<u8>>,
}

impl SimctlOutcome {
    fn ok_text(stdout: String) -> Self {
        Self {
            exit_code: EXIT_OK,
            stdout,
            stderr: String::new(),
            raw_stdout: None,
        }
    }

    fn err(exit_code: i32, msg: impl Into<String>) -> Self {
        let mut s = msg.into();
        if !s.ends_with('\n') {
            s.push('\n');
        }
        Self {
            exit_code,
            stdout: String::new(),
            stderr: s,
            raw_stdout: None,
        }
    }
}

struct LoadedState {
    runtimes: Vec<DiscoveredRuntime>,
    set: DeviceSet,
    live_sessions: Vec<Option<SessionRecord>>,
    booted_flags: Vec<bool>,
}

fn load_reconciled_state(ctx: &SimctlContext) -> Result<LoadedState, String> {
    let runtimes = discover_prepared_runtimes(&ctx.paths.runtimes_dir)?;
    let set = load_device_set(&ctx.paths)?;
    let mut live_sessions = Vec::with_capacity(set.devices.len());
    let mut booted_flags = Vec::with_capacity(set.devices.len());
    for dev in &set.devices {
        let maybe_rec = load_session_record(&ctx.paths, &dev.udid)?;
        let active = match maybe_rec {
            Some(rec) if is_session_live(&rec) => Some(rec),
            Some(stale) => {
                let path = device_layout(&ctx.paths, &stale.udid).session_json;
                drop(fs::remove_file(path));
                None
            }
            None => None,
        };
        booted_flags.push(active.is_some());
        live_sessions.push(active);
    }
    Ok(LoadedState {
        runtimes,
        set,
        live_sessions,
        booted_flags,
    })
}

/// Execute a parsed [`SimctlCommand`] cleanly against `XSIM_RUNTIMES_DIR` and `XSIM_STATE_DIR`.
#[must_use]
pub fn execute_simctl(cmd: &SimctlCommand, ctx: &SimctlContext) -> SimctlOutcome {
    match cmd {
        SimctlCommand::List {
            filter,
            available_only,
            json,
        } => exec_list(ctx, *filter, *available_only, *json),
        SimctlCommand::Create {
            name,
            device_type,
            runtime,
        } => exec_create(ctx, name, device_type, runtime.as_deref()),
        SimctlCommand::Delete { target } => exec_delete(ctx, target),
        SimctlCommand::Erase { target } => exec_erase(ctx, target),
        SimctlCommand::Boot { device, fresh } => exec_boot(ctx, device, *fresh),
        SimctlCommand::Shutdown { device } => exec_shutdown(ctx, device),
        SimctlCommand::BootStatus {
            device,
            boot_if_needed,
        } => exec_bootstatus(ctx, device, *boot_if_needed),
        SimctlCommand::Spawn {
            device,
            binary,
            args,
        } => exec_spawn(ctx, device, binary, args),
        SimctlCommand::Launch {
            device,
            bundle_id,
            args,
        } => exec_launch(ctx, device, bundle_id, args),
        SimctlCommand::Terminate { device, bundle_id } => exec_terminate(ctx, device, bundle_id),
        SimctlCommand::Install { device, app_path } => exec_install(ctx, device, app_path),
        SimctlCommand::Uninstall { device, bundle_id } => exec_uninstall(ctx, device, bundle_id),
        SimctlCommand::GetAppContainer {
            device,
            bundle_id,
            kind,
        } => exec_get_app_container(ctx, device, bundle_id, *kind),
        SimctlCommand::Io { device, action } => exec_io(ctx, device, action),
        SimctlCommand::OpenUrl { device, url } => exec_openurl(ctx, device, url),
    }
}

fn exec_list(
    ctx: &SimctlContext,
    filter: ListFilter,
    available_only: bool,
    json: bool,
) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let devicetypes = build_device_type_entries(&state.runtimes);
    let runtimes = build_runtime_entries(&state.runtimes);
    let devices = build_device_map(ctx, &state, available_only);

    if !json {
        return SimctlOutcome::ok_text(format_plain_list(
            filter,
            &devicetypes,
            &runtimes,
            &devices,
            &state.runtimes,
        ));
    }
    match filter {
        ListFilter::All => json_outcome(&FullListJson {
            devicetypes,
            runtimes,
            devices,
            pairs: BTreeMap::new(),
        }),
        ListFilter::Devices => json_outcome(&DeviceListJson { devices }),
        ListFilter::Runtimes => json_outcome(&RuntimeListJson { runtimes }),
        ListFilter::DeviceTypes => json_outcome(&DeviceTypeListJson { devicetypes }),
        ListFilter::Pairs => json_outcome(&BTreeMap::from([(
            "pairs".to_owned(),
            serde_json::Value::Object(serde_json::Map::new()),
        )])),
    }
}

fn build_device_type_entries(runtimes: &[DiscoveredRuntime]) -> Vec<DeviceTypeEntry> {
    let mut out = Vec::new();
    for rt in runtimes {
        out.push(DeviceTypeEntry {
            bundle_path: rt.manifest.coresim.coresim_root.display().to_string(),
            identifier: rt.device_type_identifier.clone(),
            name: rt.device_type_name.clone(),
            product_family: rt.product_family.clone(),
        });
    }
    out.sort_by(|a, b| a.identifier.cmp(&b.identifier));
    out.dedup_by(|a, b| a.identifier == b.identifier);
    out
}

fn build_runtime_entries(runtimes: &[DiscoveredRuntime]) -> Vec<RuntimeEntry> {
    runtimes
        .iter()
        .map(|rt| RuntimeEntry {
            bundle_path: rt.prepared_dir.display().to_string(),
            buildversion: rt.build_version.clone(),
            identifier: rt.runtime_identifier.clone(),
            is_available: true,
            name: rt.runtime_name.clone(),
            platform: "iOS".to_owned(),
            supported_device_types: vec![SupportedDeviceTypeEntry {
                bundle_path: rt.manifest.coresim.coresim_root.display().to_string(),
                identifier: rt.device_type_identifier.clone(),
                name: rt.device_type_name.clone(),
                product_family: rt.product_family.clone(),
            }],
            version: rt.version.clone(),
        })
        .collect()
}

fn build_device_map(
    ctx: &SimctlContext,
    state: &LoadedState,
    available_only: bool,
) -> BTreeMap<String, Vec<DeviceEntry>> {
    let mut map: BTreeMap<String, Vec<DeviceEntry>> = BTreeMap::new();
    for (dev, &booted) in state.set.devices.iter().zip(state.booted_flags.iter()) {
        let is_available = state
            .runtimes
            .iter()
            .any(|r| r.runtime_identifier == dev.runtime_identifier);
        if available_only && !is_available {
            continue;
        }
        let layout = device_layout(&ctx.paths, &dev.udid);
        let entry = DeviceEntry {
            udid: dev.udid.clone(),
            name: dev.name.clone(),
            state: if booted { "Booted" } else { "Shutdown" }.to_owned(),
            is_available,
            availability_error: (!is_available)
                .then(|| "runtime profile not found in XSIM_RUNTIMES_DIR".to_owned()),
            device_type_identifier: Some(dev.device_type_identifier.clone()),
            data_path: Some(layout.data_dir.display().to_string()),
            log_path: Some(layout.logs_dir.display().to_string()),
            last_booted_at: dev.last_booted_at.clone(),
        };
        map.entry(dev.runtime_identifier.clone())
            .or_default()
            .push(entry);
    }
    map
}

fn format_plain_list(
    filter: ListFilter,
    devicetypes: &[DeviceTypeEntry],
    runtimes: &[RuntimeEntry],
    devices: &BTreeMap<String, Vec<DeviceEntry>>,
    discovered: &[DiscoveredRuntime],
) -> String {
    let mut out = String::new();
    if matches!(filter, ListFilter::All | ListFilter::DeviceTypes) {
        out.push_str("== Device Types ==\n");
        for dt in devicetypes {
            push_fmt(&mut out, format_args!("{} ({})\n", dt.name, dt.identifier));
        }
    }
    if matches!(filter, ListFilter::All | ListFilter::Runtimes) {
        out.push_str("== Runtimes ==\n");
        for rt in runtimes {
            let status = if rt.is_available {
                ""
            } else {
                " (unavailable)"
            };
            push_fmt(
                &mut out,
                format_args!(
                    "{} ({} - {}) - {}{status}\n",
                    rt.name, rt.version, rt.buildversion, rt.identifier
                ),
            );
        }
    }
    if matches!(filter, ListFilter::All | ListFilter::Devices) {
        out.push_str("== Devices ==\n");
        for (rt_id, list) in devices {
            let header = discovered
                .iter()
                .find(|r| r.runtime_identifier == *rt_id)
                .map_or_else(|| rt_id.clone(), |r| r.runtime_name.clone());
            push_fmt(&mut out, format_args!("-- {header} --\n"));
            for dev in list {
                let avail = if dev.is_available {
                    ""
                } else {
                    " (unavailable)"
                };
                push_fmt(
                    &mut out,
                    format_args!("    {} ({}) ({}){avail}\n", dev.name, dev.udid, dev.state),
                );
            }
        }
    }
    if matches!(filter, ListFilter::All | ListFilter::Pairs) {
        out.push_str("== Device Pairs ==\n");
    }
    out
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "in-memory String fmt::Write is infallible"
)]
fn push_fmt(out: &mut String, args: std::fmt::Arguments<'_>) {
    let _ = out.write_fmt(args);
}

fn exec_create(
    ctx: &SimctlContext,
    name: &str,
    device_type: &str,
    runtime: Option<&str>,
) -> SimctlOutcome {
    if name.trim().is_empty() {
        return SimctlOutcome::err(1, "device name cannot be empty");
    }
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let rt = match resolve_runtime(&state.runtimes, runtime) {
        Ok(r) => r,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if !rt.device_type_name.eq_ignore_ascii_case(device_type.trim())
        && !rt
            .device_type_identifier
            .eq_ignore_ascii_case(device_type.trim())
    {
        return SimctlOutcome::err(
            1,
            format!(
                "invalid device type `{device_type}` (available: `{}`, `{}`)",
                rt.device_type_name, rt.device_type_identifier
            ),
        );
    }
    let udid = match generate_uuid_v4_upper() {
        Ok(u) => u,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let layout = device_layout(&ctx.paths, &udid);
    if let Err(err) = fs::create_dir_all(&layout.data_dir) {
        return SimctlOutcome::err(1, format!("create device dir failed: {err}"));
    }
    let mut set = state.set;
    set.devices.push(StoredDevice {
        udid: udid.clone(),
        name: name.to_owned(),
        device_type_identifier: rt.device_type_identifier.clone(),
        runtime_identifier: rt.runtime_identifier.clone(),
        created_at_epoch_s: now_epoch_secs(),
        last_booted_at: None,
    });
    if let Err(err) = save_device_set(&ctx.paths, &set) {
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(format!("{udid}\n"))
}

fn exec_delete(ctx: &SimctlContext, target: &DeleteTarget) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let mut keep = Vec::new();
    let mut removed_any = false;
    for (idx, dev) in state.set.devices.iter().enumerate() {
        let is_booted = state.booted_flags.get(idx).copied().unwrap_or(false);
        let is_available = state
            .runtimes
            .iter()
            .any(|r| r.runtime_identifier == dev.runtime_identifier);
        let should_delete = match target {
            DeleteTarget::All => true,
            DeleteTarget::Unavailable => !is_available,
            DeleteTarget::Device(sel) => dev.udid.eq_ignore_ascii_case(sel) || dev.name == *sel,
        };
        if should_delete {
            if is_booted {
                return SimctlOutcome::err(
                    EXIT_INVALID_STATE,
                    format!(
                        "Unable to delete device in current state: Booted ({})",
                        dev.udid
                    ),
                );
            }
            removed_any = true;
            if let Err(err) = crate::session::remove_dir_tree(
                &device_layout(&ctx.paths, &dev.udid).device_dir,
                ctx.engine,
            ) {
                return SimctlOutcome::err(1, err);
            }
        } else {
            keep.push(dev.clone());
        }
    }
    if let DeleteTarget::Device(sel) = target
        && !removed_any
    {
        return SimctlOutcome::err(EXIT_INVALID_DEVICE, format!("Invalid device: {sel}"));
    }
    let set = DeviceSet {
        devices: keep,
        ..state.set
    };
    if let Err(err) = save_device_set(&ctx.paths, &set) {
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(String::new())
}

fn exec_erase(ctx: &SimctlContext, target: &EraseTarget) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let mut erased_any = false;
    for (idx, dev) in state.set.devices.iter().enumerate() {
        let is_booted = state.booted_flags.get(idx).copied().unwrap_or(false);
        let matches_target = match target {
            EraseTarget::All => true,
            EraseTarget::Device(sel) => dev.udid.eq_ignore_ascii_case(sel) || dev.name == *sel,
        };
        if matches_target {
            if is_booted {
                return SimctlOutcome::err(
                    EXIT_INVALID_STATE,
                    format!(
                        "Unable to erase contents and settings in current state: Booted ({})",
                        dev.udid
                    ),
                );
            }
            erased_any = true;
            let layout = device_layout(&ctx.paths, &dev.udid);
            if let Err(err) = crate::session::remove_dir_tree(&layout.session_dir, ctx.engine) {
                return SimctlOutcome::err(1, err);
            }
            if let Err(err) = fs::create_dir_all(&layout.data_dir) {
                return SimctlOutcome::err(1, format!("recreate device data dir failed: {err}"));
            }
        }
    }
    if let EraseTarget::Device(sel) = target
        && !erased_any
    {
        return SimctlOutcome::err(EXIT_INVALID_DEVICE, format!("Invalid device: {sel}"));
    }
    SimctlOutcome::ok_text(String::new())
}

fn exec_boot(ctx: &SimctlContext, selector: &str, fresh: bool) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let dev = match resolve_device(&state.set.devices, &state.booted_flags, selector) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let idx = state.set.devices.iter().position(|d| d.udid == dev.udid);
    if idx.is_some_and(|i| state.booted_flags.get(i).copied().unwrap_or(false)) {
        return SimctlOutcome::err(
            EXIT_INVALID_STATE,
            format!(
                "Unable to boot device in current state: Booted ({})",
                dev.udid
            ),
        );
    }
    let rt = match resolve_runtime(&state.runtimes, Some(&dev.runtime_identifier)) {
        Ok(r) => r,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if let Err(err) = boot_device(&ctx.paths, rt, &dev, ctx.engine, fresh, &ctx.env_vars) {
        return SimctlOutcome::err(1, err);
    }
    let mut set = state.set;
    if let Some(stored) = set.devices.iter_mut().find(|d| d.udid == dev.udid) {
        stored.last_booted_at = Some(now_epoch_secs().to_string());
    }
    if let Err(err) = save_device_set(&ctx.paths, &set) {
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(String::new())
}

fn exec_shutdown(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let dev = match resolve_device(&state.set.devices, &state.booted_flags, selector) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let Some(idx) = state.set.devices.iter().position(|d| d.udid == dev.udid) else {
        return SimctlOutcome::err(EXIT_INVALID_DEVICE, format!("Invalid device: {selector}"));
    };
    let Some(Some(record)) = state.live_sessions.get(idx) else {
        return SimctlOutcome::err(
            EXIT_INVALID_STATE,
            format!(
                "Unable to shutdown device in current state: Shutdown ({})",
                dev.udid
            ),
        );
    };
    if let Err(err) = shutdown_device(&ctx.paths, record) {
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(String::new())
}

fn exec_bootstatus(ctx: &SimctlContext, selector: &str, boot_if_needed: bool) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let dev = match resolve_device(&state.set.devices, &state.booted_flags, selector) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let idx = state.set.devices.iter().position(|d| d.udid == dev.udid);
    let active = idx.and_then(|i| state.live_sessions.get(i).and_then(Option::as_ref));
    let record = match active {
        Some(rec) => rec.clone(),
        None if boot_if_needed => {
            let rt = match resolve_runtime(&state.runtimes, Some(&dev.runtime_identifier)) {
                Ok(r) => r,
                Err(err) => return SimctlOutcome::err(1, err),
            };
            match boot_device(&ctx.paths, rt, &dev, ctx.engine, false, &ctx.env_vars) {
                Ok(rec) => rec,
                Err(err) => return SimctlOutcome::err(1, err),
            }
        }
        None => {
            return SimctlOutcome::err(
                EXIT_INVALID_STATE,
                format!("Device {} is not booted (pass -b to boot).", dev.udid),
            );
        }
    };
    if let Err(err) = wait_for_boot_ready(&record, Duration::from_secs(30)) {
        return SimctlOutcome::err(1, err);
    }
    let frames =
        probe_serve_health(&record.socket_dir.join("serve.sock")).map_or(0, |h| h.frames_received);
    SimctlOutcome::ok_text(format!(
        "Monitoring Device: {} ({})\nDevice appears ready (frames={frames}).\n",
        dev.name, dev.udid
    ))
}

fn exec_spawn(ctx: &SimctlContext, selector: &str, binary: &str, args: &[String]) -> SimctlOutcome {
    let record = match resolve_device_and_session(ctx, selector) {
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
        Ok((dev, None, _)) => {
            return SimctlOutcome::err(
                EXIT_INVALID_STATE,
                format!("Unable to spawn in state: Shutdown ({})", dev.udid),
            );
        }
        Ok((_dev, Some(rec), _)) => rec,
    };
    let child_env = extract_simctl_child_env(&ctx.env_vars);
    match spawn_in_device_with_env(&record, binary, args, &child_env) {
        Ok((code, stdout, stderr)) => SimctlOutcome {
            exit_code: code,
            stdout,
            stderr,
            raw_stdout: None,
        },
        Err(err) => SimctlOutcome::err(1, err),
    }
}

fn exec_launch(
    ctx: &SimctlContext,
    selector: &str,
    bundle_id: &str,
    args: &[String],
) -> SimctlOutcome {
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err(out) => return out,
    };
    let rt = find_device_runtime(&runtimes, &dev);
    if let Some(appctl) = appctl_darwin_path(rt) {
        return exec_launch_via_appctl(&record, &appctl, bundle_id, args);
    }
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
    let bundle = match find_app_bundle(rt, &data_dir, bundle_id) {
        Ok(b) => b,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let runtime_root = rt.map_or(data_dir.as_path(), |r| r.manifest.runtime_root.as_path());
    match launch_app_in_device(&record, &bundle, runtime_root, args) {
        Ok(pid) => SimctlOutcome::ok_text(format!("{bundle_id}: {pid}\n")),
        Err(err) => SimctlOutcome::err(1, err),
    }
}

fn exec_launch_via_appctl(
    record: &SessionRecord,
    appctl: &str,
    bundle_id: &str,
    args: &[String],
) -> SimctlOutcome {
    let mut spawn_args = Vec::with_capacity(2 + args.len());
    spawn_args.push("open".to_owned());
    spawn_args.push(bundle_id.to_owned());
    spawn_args.extend(args.iter().cloned());
    match spawn_in_device_with_env(record, appctl, &spawn_args, &BTreeMap::new()) {
        Ok((0, stdout, stderr)) => match parse_appctl_pid(&stdout) {
            Some(pid) => SimctlOutcome::ok_text(format!("{bundle_id}: {pid}\n")),
            None => SimctlOutcome::err(
                1,
                format!(
                    "simctl launch {bundle_id}: missing guest PID (`{}`) {}",
                    stdout.trim(),
                    stderr.trim()
                ),
            ),
        },
        Ok((code, stdout, stderr)) => {
            appctl_failure_outcome(code, &format!("launch {bundle_id}"), &stdout, &stderr)
        }
        Err(err) => SimctlOutcome::err(1, err),
    }
}

fn exec_terminate(ctx: &SimctlContext, selector: &str, bundle_id: &str) -> SimctlOutcome {
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err(out) => return out,
    };
    let rt = find_device_runtime(&runtimes, &dev);
    let Some(appctl) = appctl_darwin_path(rt) else {
        return SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            format!("simctl terminate {bundle_id}: in-guest appctl bridge is unavailable"),
        );
    };
    let args = ["terminate".to_owned(), bundle_id.to_owned()];
    match spawn_in_device_with_env(&record, &appctl, &args, &BTreeMap::new()) {
        Ok((0, _, _)) => SimctlOutcome::ok_text(String::new()),
        Ok((code, stdout, stderr)) => {
            appctl_failure_outcome(code, &format!("terminate {bundle_id}"), &stdout, &stderr)
        }
        Err(err) => SimctlOutcome::err(1, err),
    }
}

fn exec_install(ctx: &SimctlContext, selector: &str, app_path: &Path) -> SimctlOutcome {
    let (dev, maybe_rec, runtimes) = match resolve_device_and_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
    let rt = find_device_runtime(&runtimes, &dev);
    if let (Some(record), Some(appctl)) = (maybe_rec, appctl_darwin_path(rt)) {
        return exec_install_booted(&record, &data_dir, &appctl, app_path, ctx.engine);
    }
    if let Err(err) = crate::session::install_app(&data_dir, app_path, ctx.engine) {
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(String::new())
}

fn exec_install_booted(
    record: &SessionRecord,
    data_dir: &Path,
    appctl: &str,
    app_path: &Path,
    engine: ContainerEngine,
) -> SimctlOutcome {
    let (bundle_id, _exec) = match crate::store::read_bundle_plist(app_path) {
        Ok(info) => info,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let (stage_dir, darwin_app) =
        match crate::session::stage_bundle_for_appctl(data_dir, app_path, engine) {
            Ok(staged) => staged,
            Err(err) => return SimctlOutcome::err(1, err),
        };
    let args = ["install".to_owned(), darwin_app, bundle_id.clone()];
    let spawn_res = spawn_in_device_with_env(record, appctl, &args, &BTreeMap::new());
    drop(crate::session::remove_dir_tree(&stage_dir, engine));
    match spawn_res {
        Ok((0, _, _)) => SimctlOutcome::ok_text(String::new()),
        Ok((code, stdout, stderr)) => {
            appctl_failure_outcome(code, &format!("install {bundle_id}"), &stdout, &stderr)
        }
        Err(err) => SimctlOutcome::err(1, err),
    }
}

fn exec_uninstall(ctx: &SimctlContext, selector: &str, bundle_id: &str) -> SimctlOutcome {
    let (dev, maybe_rec, runtimes) = match resolve_device_and_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let rt = find_device_runtime(&runtimes, &dev);
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
    if let Some(rt_ref) = rt
        && let Ok(bundle) = find_app_bundle(Some(rt_ref), &data_dir, bundle_id)
        && bundle.is_system
    {
        return SimctlOutcome::err(
            1,
            format!("cannot uninstall system application `{bundle_id}`"),
        );
    }
    if let (Some(record), Some(appctl)) = (maybe_rec, appctl_darwin_path(rt)) {
        let args = ["uninstall".to_owned(), bundle_id.to_owned()];
        return match spawn_in_device_with_env(&record, &appctl, &args, &BTreeMap::new()) {
            Ok((0, _, _)) => SimctlOutcome::ok_text(String::new()),
            Ok((code, stdout, stderr)) => {
                appctl_failure_outcome(code, &format!("uninstall {bundle_id}"), &stdout, &stderr)
            }
            Err(err) => SimctlOutcome::err(1, err),
        };
    }
    if let Err(err) = crate::session::uninstall_app(rt, &data_dir, bundle_id, ctx.engine) {
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(String::new())
}

fn exec_get_app_container(
    ctx: &SimctlContext,
    selector: &str,
    bundle_id: &str,
    kind: AppContainerKind,
) -> SimctlOutcome {
    let (dev, maybe_rec, runtimes) = match resolve_device_and_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let rt = find_device_runtime(&runtimes, &dev);
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
    if let (Some(record), Some(appctl)) = (maybe_rec, appctl_darwin_path(rt))
        && let Some(outcome) =
            exec_get_app_container_booted(&record, &data_dir, rt, &appctl, bundle_id, kind)
    {
        return outcome;
    }
    exec_get_app_container_offline(rt, &data_dir, bundle_id, kind, ctx.engine)
}

fn exec_get_app_container_booted(
    record: &SessionRecord,
    data_dir: &Path,
    rt: Option<&DiscoveredRuntime>,
    appctl: &str,
    bundle_id: &str,
    kind: AppContainerKind,
) -> Option<SimctlOutcome> {
    let kind_str = match kind {
        AppContainerKind::App => "app",
        AppContainerKind::Data => "data",
    };
    let args = [
        "container".to_owned(),
        bundle_id.to_owned(),
        kind_str.to_owned(),
    ];
    let Ok((0, stdout, _)) = spawn_in_device_with_env(record, appctl, &args, &BTreeMap::new())
    else {
        return None;
    };
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    let runtime_root = rt.map_or(data_dir, |r| r.manifest.runtime_root.as_path());
    match map_darwin_container_path(trimmed, data_dir, runtime_root) {
        Ok(host_path) => Some(SimctlOutcome::ok_text(format!("{}\n", host_path.display()))),
        Err(err) => Some(SimctlOutcome::err(1, err)),
    }
}

fn exec_get_app_container_offline(
    rt: Option<&DiscoveredRuntime>,
    data_dir: &Path,
    bundle_id: &str,
    kind: AppContainerKind,
    engine: ContainerEngine,
) -> SimctlOutcome {
    let bundle = match find_app_bundle(rt, data_dir, bundle_id) {
        Ok(b) => b,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let target_path = match kind {
        AppContainerKind::App => bundle.app_dir,
        AppContainerKind::Data => {
            if let Err(err) = crate::session::ensure_device_dir(&bundle.data_dir, engine) {
                return SimctlOutcome::err(1, err);
            }
            bundle.data_dir
        }
    };
    SimctlOutcome::ok_text(format!("{}\n", target_path.display()))
}

fn find_device_runtime<'a>(
    runtimes: &'a [DiscoveredRuntime],
    dev: &StoredDevice,
) -> Option<&'a DiscoveredRuntime> {
    runtimes
        .iter()
        .find(|r| r.runtime_identifier == dev.runtime_identifier)
}

fn appctl_darwin_path(rt: Option<&DiscoveredRuntime>) -> Option<String> {
    let runtime = rt?;
    if runtime.prepared_dir.join("bridges/xsim-appctl").is_file() {
        return Some("/Volumes/SystemRoot/var/lib/xsim/prepared/bridges/xsim-appctl".to_owned());
    }
    None
}

fn parse_appctl_pid(stdout: &str) -> Option<u32> {
    let marker = "pid=";
    let pos = stdout.find(marker)?;
    let after = stdout.get(pos + marker.len()..)?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u32>().ok().filter(|&n| n > 0)
}

fn map_darwin_container_path(
    darwin_path: &str,
    device_data_dir: &Path,
    runtime_root: &Path,
) -> Result<PathBuf, String> {
    let trimmed = darwin_path.trim();
    for (prefix, host_base) in [
        (
            "/Volumes/SystemRoot/var/lib/xsim/session/device/data",
            device_data_dir,
        ),
        ("/Volumes/SystemRoot/var/lib/xsim/overlay", runtime_root),
        ("/Volumes/SystemRoot/ios-mount", runtime_root),
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let rel = rest.trim_start_matches('/');
            return Ok(if rel.is_empty() {
                host_base.to_path_buf()
            } else {
                host_base.join(rel)
            });
        }
    }
    Err(format!("unexpected Darwin container path `{trimmed}`"))
}

fn appctl_failure_outcome(code: i32, op_label: &str, stdout: &str, stderr: &str) -> SimctlOutcome {
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else if !stdout.trim().is_empty() {
        stdout.trim()
    } else {
        "in-guest xsim-appctl failed"
    };
    SimctlOutcome::err(
        if code == 0 { 1 } else { code },
        format!("simctl {op_label}: {detail}"),
    )
}

fn exec_io(ctx: &SimctlContext, selector: &str, action: &IoAction) -> SimctlOutcome {
    let (_dev, record, _runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err(out) => return out,
    };
    match action {
        IoAction::Screenshot { output_path } => {
            let sock = record.socket_dir.join("serve.sock");
            match screenshot_device(&sock, output_path) {
                Ok(Some(raw_bytes)) => SimctlOutcome {
                    exit_code: EXIT_OK,
                    stdout: String::new(),
                    stderr: String::new(),
                    raw_stdout: Some(raw_bytes),
                },
                Ok(None) => SimctlOutcome::ok_text(format!(
                    "Wrote screenshot to: {}\n",
                    output_path.display()
                )),
                Err(err) => SimctlOutcome::err(1, err),
            }
        }
        IoAction::RecordVideo {
            output_path,
            force,
            duration_secs,
        } => {
            let sock = record.socket_dir.join("serve.sock");
            let dur = duration_secs.map(Duration::from_secs);
            match record_video_device(&sock, output_path, *force, dur) {
                Ok(stats) => SimctlOutcome::ok_text(format!(
                    "Wrote video to: {} (frames={}, bytes={})\n",
                    output_path.display(),
                    stats.frames_written,
                    stats.bytes_written
                )),
                Err(err) => SimctlOutcome::err(1, err),
            }
        }
    }
}

fn is_valid_openurl_scheme(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let Some((scheme, _rest)) = trimmed.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn exec_openurl(ctx: &SimctlContext, selector: &str, url: &str) -> SimctlOutcome {
    if !is_valid_openurl_scheme(url) {
        return SimctlOutcome::err(
            EXIT_USAGE,
            format!("simctl openurl: invalid URL `{url}` (missing URL scheme)"),
        );
    }
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err(out) => return out,
    };
    let rt = find_device_runtime(&runtimes, &dev);
    let Some(appctl) = appctl_darwin_path(rt) else {
        return SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            format!("simctl openurl {url}: in-guest appctl bridge is unavailable"),
        );
    };
    let args = ["openurl".to_owned(), url.trim().to_owned()];
    match spawn_in_device_with_env(&record, &appctl, &args, &BTreeMap::new()) {
        Ok((0, _, _)) => SimctlOutcome::ok_text(String::new()),
        Ok((code, stdout, stderr)) => {
            appctl_failure_outcome(code, &format!("openurl {url}"), &stdout, &stderr)
        }
        Err(err) => SimctlOutcome::err(1, err),
    }
}

type DeviceSessionTuple = (StoredDevice, Option<SessionRecord>, Vec<DiscoveredRuntime>);

fn resolve_device_and_session(
    ctx: &SimctlContext,
    selector: &str,
) -> Result<DeviceSessionTuple, (i32, String)> {
    let state = load_reconciled_state(ctx).map_err(|e| (1, e))?;
    let dev = resolve_device(&state.set.devices, &state.booted_flags, selector)?.clone();
    let idx = state.set.devices.iter().position(|d| d.udid == dev.udid);
    let rec = idx.and_then(|i| state.live_sessions.get(i).and_then(Option::clone));
    Ok((dev, rec, state.runtimes))
}

fn resolve_booted_session(
    ctx: &SimctlContext,
    selector: &str,
) -> Result<(StoredDevice, SessionRecord, Vec<DiscoveredRuntime>), SimctlOutcome> {
    let (dev, maybe_rec, runtimes) =
        resolve_device_and_session(ctx, selector).map_err(|(c, m)| SimctlOutcome::err(c, m))?;
    let Some(rec) = maybe_rec else {
        return Err(SimctlOutcome::err(
            EXIT_INVALID_STATE,
            format!(
                "Unable to perform operation in current state: Shutdown ({})",
                dev.udid
            ),
        ));
    };
    Ok((dev, rec, runtimes))
}

fn json_outcome<T: Serialize>(val: &T) -> SimctlOutcome {
    match serde_json::to_string_pretty(val) {
        Ok(body) => SimctlOutcome::ok_text(format!("{body}\n")),
        Err(err) => SimctlOutcome::err(1, format!("JSON serialization failed: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xsim_runtime::{CatalogMeta, CoreSimMeta, OverlayMeta, PreparedRuntimeManifest};

    #[test]
    fn parses_appctl_pid_and_maps_darwin_container_paths() {
        assert_eq!(parse_appctl_pid("pid=2939\n"), Some(2939));
        assert_eq!(parse_appctl_pid("pid=0\n"), None);
        assert_eq!(parse_appctl_pid("no pid"), None);

        let data_dir = Path::new("/tmp/state/devices/U/session/device/data");
        let rt_root = Path::new("/tmp/prepared/RuntimeRoot");
        assert_eq!(
            map_darwin_container_path(
                "/Volumes/SystemRoot/var/lib/xsim/session/device/data/Containers/Bundle/Application/UUID/Foo.app",
                data_dir,
                rt_root,
            ),
            Ok(data_dir.join("Containers/Bundle/Application/UUID/Foo.app"))
        );
        assert_eq!(
            map_darwin_container_path(
                "/Volumes/SystemRoot/var/lib/xsim/overlay/Applications/Preferences.app",
                data_dir,
                rt_root,
            ),
            Ok(rt_root.join("Applications/Preferences.app"))
        );
        assert!(map_darwin_container_path("/var/mobile/unknown", data_dir, rt_root).is_err());
    }

    #[test]
    fn detects_appctl_bridge_presence_in_prepared_dir() {
        let nanos = now_epoch_secs();
        let prep = PathBuf::from(format!("/tmp/xsim-exec-appctl-{nanos}"));
        let bridges = prep.join("bridges");
        assert!(fs::create_dir_all(&bridges).is_ok());
        let rt = DiscoveredRuntime {
            prepared_dir: prep.clone(),
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            runtime_name: "iOS 26.5".to_owned(),
            version: "26.5".to_owned(),
            build_version: "23F77".to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
            device_type_name: "iPhone 17e".to_owned(),
            product_family: "iPhone".to_owned(),
            manifest: PreparedRuntimeManifest {
                schema: "xsim-prepared-runtime-v1".to_owned(),
                engine: "podman".to_owned(),
                image: "localhost/xsim-runtime:wave6.27e".to_owned(),
                runtime_root: prep.join("RuntimeRoot"),
                runtime_version: "26.5".to_owned(),
                runtime_build: "23F77".to_owned(),
                coresim: CoreSimMeta {
                    coresim_root: PathBuf::from("/tmp/cs"),
                    coresimulator_version: Some("1".to_owned()),
                    device_type_name: "iPhone 17e".to_owned(),
                    model_identifier: Some("iPhone18,5".to_owned()),
                },
                dyld_cache: None,
                catalog: CatalogMeta {
                    catalog_sha256: "0".repeat(64),
                    entitlements_sha256: "0".repeat(64),
                },
                overlay: OverlayMeta {
                    overlay_dir: prep.join("overlay"),
                },
                bridges: None,
            },
        };
        assert_eq!(appctl_darwin_path(Some(&rt)), None);
        assert!(fs::write(bridges.join("xsim-appctl"), b"").is_ok());
        assert_eq!(
            appctl_darwin_path(Some(&rt)),
            Some("/Volumes/SystemRoot/var/lib/xsim/prepared/bridges/xsim-appctl".to_owned())
        );
        assert!(fs::remove_dir_all(&prep).is_ok());
    }

    #[test]
    fn terminate_requires_booted_device_without_faking() {
        let nanos = now_epoch_secs();
        let state_dir = PathBuf::from(format!("/tmp/xsim-exec-term-{nanos}"));
        let ctx = SimctlContext {
            paths: XsimPaths {
                apple_store: PathBuf::from("/tmp/apple"),
                runtimes_dir: PathBuf::from("/tmp/empty-rt"),
                state_dir: state_dir.clone(),
            },
            engine: ContainerEngine::Podman,
            env_vars: BTreeMap::new(),
        };
        assert!(fs::create_dir_all(&state_dir).is_ok());
        let out = execute_simctl(
            &SimctlCommand::Terminate {
                device: "booted".to_owned(),
                bundle_id: "dev.stackflip.Test".to_owned(),
            },
            &ctx,
        );
        assert_eq!(out.exit_code, EXIT_INVALID_DEVICE);
        assert!(fs::remove_dir_all(&state_dir).is_ok());
    }

    #[test]
    fn openurl_validates_scheme_and_requires_booted_device() {
        let nanos = now_epoch_secs();
        let state_dir = PathBuf::from(format!("/tmp/xsim-exec-openurl-{nanos}"));
        let ctx = SimctlContext {
            paths: XsimPaths {
                apple_store: PathBuf::from("/tmp/apple"),
                runtimes_dir: PathBuf::from("/tmp/empty-rt"),
                state_dir: state_dir.clone(),
            },
            engine: ContainerEngine::Podman,
            env_vars: BTreeMap::new(),
        };
        assert!(fs::create_dir_all(&state_dir).is_ok());
        let bad = execute_simctl(
            &SimctlCommand::OpenUrl {
                device: "booted".to_owned(),
                url: "not-a-url".to_owned(),
            },
            &ctx,
        );
        assert_eq!(bad.exit_code, EXIT_USAGE);
        let no_dev = execute_simctl(
            &SimctlCommand::OpenUrl {
                device: "booted".to_owned(),
                url: "https://stackflip.dev".to_owned(),
            },
            &ctx,
        );
        assert_eq!(no_dev.exit_code, EXIT_INVALID_DEVICE);
        assert!(fs::remove_dir_all(&state_dir).is_ok());
    }
}
