//! Execution engine dispatching `SimctlCommand` into device store, OCI session, and Apple-format output.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use xsim_core::env::XsimPaths;
use xsim_runtime::{ContainerEngine, DiscoveredRuntime, discover_prepared_runtimes};

use crate::session::{
    boot_device, is_session_live, launch_app_in_device, probe_serve_health, screenshot_device,
    shutdown_device, spawn_in_device, wait_for_boot_ready,
};
use crate::store::{
    DeviceSet, SessionRecord, StoredDevice, device_layout, find_app_bundle, generate_uuid_v4_upper,
    load_device_set, load_session_record, now_epoch_secs, resolve_device, resolve_runtime,
    save_device_set,
};
use crate::{
    AppContainerKind, DeleteTarget, DeviceEntry, DeviceListJson, DeviceTypeEntry,
    DeviceTypeListJson, EXIT_INVALID_DEVICE, EXIT_INVALID_STATE, EXIT_OK, EXIT_UNSUPPORTED,
    EraseTarget, FullListJson, IoAction, ListFilter, RuntimeEntry, RuntimeListJson, SimctlCommand,
    SupportedDeviceTypeEntry,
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
        SimctlCommand::Terminate { device, bundle_id } => {
            exec_unwired_device_op(ctx, device, &format!("terminate {bundle_id}"))
        }
        SimctlCommand::Install { device, app_path } => exec_install(ctx, device, app_path),
        SimctlCommand::Uninstall { device, bundle_id } => exec_uninstall(ctx, device, bundle_id),
        SimctlCommand::GetAppContainer {
            device,
            bundle_id,
            kind,
        } => exec_get_app_container(ctx, device, bundle_id, *kind),
        SimctlCommand::Io { device, action } => exec_io(ctx, device, action),
        SimctlCommand::OpenUrl { device, url } => {
            exec_unwired_device_op(ctx, device, &format!("openurl {url}"))
        }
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
    match spawn_in_device(&record, binary, args) {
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
    let rt = runtimes
        .iter()
        .find(|r| r.runtime_identifier == dev.runtime_identifier);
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

fn exec_install(ctx: &SimctlContext, selector: &str, app_path: &Path) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let dev = match resolve_device(&state.set.devices, &state.booted_flags, selector) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
    if let Err(err) = crate::session::install_app(&data_dir, app_path, ctx.engine) {
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(String::new())
}

fn exec_uninstall(ctx: &SimctlContext, selector: &str, bundle_id: &str) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let dev = match resolve_device(&state.set.devices, &state.booted_flags, selector) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let rt = state
        .runtimes
        .iter()
        .find(|r| r.runtime_identifier == dev.runtime_identifier);
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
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
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let dev = match resolve_device(&state.set.devices, &state.booted_flags, selector) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let rt = state
        .runtimes
        .iter()
        .find(|r| r.runtime_identifier == dev.runtime_identifier);
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
    let bundle = match find_app_bundle(rt, &data_dir, bundle_id) {
        Ok(b) => b,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let target_path = match kind {
        AppContainerKind::App => bundle.app_dir,
        AppContainerKind::Data => {
            if let Err(err) = crate::session::ensure_device_dir(&bundle.data_dir, ctx.engine) {
                return SimctlOutcome::err(1, err);
            }
            bundle.data_dir
        }
    };
    SimctlOutcome::ok_text(format!("{}\n", target_path.display()))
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
        IoAction::RecordVideo { output_path } => SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            format!(
                "simctl io recordVideo ({}) is not yet wired to xsim-serve H.264 stream muxer",
                output_path.display()
            ),
        ),
    }
}

fn exec_unwired_device_op(ctx: &SimctlContext, selector: &str, op_label: &str) -> SimctlOutcome {
    if let Err(err_out) = resolve_booted_session(ctx, selector) {
        return err_out;
    }
    SimctlOutcome::err(
        EXIT_UNSUPPORTED,
        format!("simctl {op_label}: in-guest SpringBoard/XPC action handler is not yet wired"),
    )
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
