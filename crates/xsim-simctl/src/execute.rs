//! Execution engine dispatching `SimctlCommand` into device store, OCI session, and Apple-format output.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use xsim_core::env::XsimPaths;
use xsim_runtime::{
    ContainerEngine, DiscoveredRuntime, discover_prepared_runtimes,
    ensure_runtimes_dir_complete_for_pruning,
};

use crate::apple_json::{self, Slashes};
use crate::boot_status::{Report, Step};
use crate::dates::utc_seconds;
use crate::disk_usage::DiskUsage;
use crate::ns_error::{self, NsError, wrong_state};
use crate::parse_error::{SimctlParseError, invalid_device, wrong_usage};
use crate::session::{
    SessionState, inspect_session_state, inspect_standby_fast, resume_device, resume_device_fast,
    shutdown_device, spawn_in_device_with_env, standby_device, wait_for_boot_ready_since,
};
use crate::store::{
    DeviceSet, FileLock, SessionRecord, StoredDevice, device_layout, find_app_bundle,
    generate_uuid_v4_upper, load_device_set, load_session_record, now_epoch_secs, resolve_device,
    resolve_runtime_in_dir, update_device_set,
};
use crate::{
    AppContainerKind, BootOptions, DeleteTarget, DeviceEntry, DeviceListJson, DeviceTypeEntry,
    DeviceTypeListJson, EXIT_INVALID_DEVICE, EXIT_INVALID_DEVICE_TYPE, EXIT_INVALID_RUNTIME,
    EXIT_INVALID_STATE, EXIT_OK, EXIT_UNSUPPORTED, EraseTarget, FullListJson, IoAction, ListFilter,
    RuntimeEntry, RuntimeListJson, SimctlCommand, TemplateAction,
};

/// Host execution context passed by `xsim cli` into [`execute_simctl`].
#[derive(Debug, Clone)]
pub struct SimctlContext {
    pub paths: XsimPaths,
    pub engine: ContainerEngine,
    pub env_vars: BTreeMap<String, String>,
    pub stdin_bytes: Option<Vec<u8>>,
}

/// Result of executing one `xsim simctl` invocation (`stdout`, `stderr` and exit code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimctlOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl SimctlOutcome {
    pub(crate) fn with_warnings(mut self, warnings: &str) -> Self {
        self.stderr.insert_str(0, warnings);
        self
    }

    pub(crate) fn ok_text(stdout: String) -> Self {
        Self {
            exit_code: EXIT_OK,
            stdout,
            stderr: String::new(),
        }
    }

    pub(crate) fn err(exit_code: i32, msg: impl Into<String>) -> Self {
        let mut s = msg.into();
        if !s.ends_with('\n') {
            s.push('\n');
        }
        Self {
            exit_code,
            stdout: String::new(),
            stderr: s,
        }
    }
}

struct DeviceSessionSet {
    set: DeviceSet,
    live_sessions: Vec<Option<SessionRecord>>,
    session_states: Vec<SessionState>,
    booted_flags: Vec<bool>,
}

pub(crate) struct LoadedState {
    pub(crate) runtimes: Vec<DiscoveredRuntime>,
    pub(crate) set: DeviceSet,
    /// See [`crate::store::runtimes_used`].
    pub(crate) runtimes_used: BTreeMap<String, u64>,
    pub(crate) live_sessions: Vec<Option<SessionRecord>>,
    pub(crate) session_states: Vec<SessionState>,
    pub(crate) booted_flags: Vec<bool>,
}

fn reconcile_session(
    paths: &XsimPaths,
    udid: &str,
) -> Result<(Option<SessionRecord>, SessionState), String> {
    reconcile_record(paths, load_session_record(paths, udid)?)
}

// Keep malformed records visible as errors. Only a cleanup failure is local
// to one device during a fleet scan. Its session stays on disk for retry.
fn reconcile_fleet_member(
    paths: &XsimPaths,
    udid: &str,
) -> Result<(Option<SessionRecord>, SessionState), String> {
    let record = load_session_record(paths, udid)?;
    Ok(reconcile_record(paths, record).unwrap_or_else(|err| {
        drop(writeln!(
            std::io::stderr(),
            "warning: cleanup of {udid} failed: {}",
            err.trim()
        ));
        (None, SessionState::Dead)
    }))
}

fn reconcile_record(
    paths: &XsimPaths,
    record: Option<SessionRecord>,
) -> Result<(Option<SessionRecord>, SessionState), String> {
    let Some(record) = record else {
        return Ok((None, SessionState::Dead));
    };
    match inspect_session_state(&record) {
        state @ (SessionState::Booting | SessionState::Booted | SessionState::Standby) => {
            Ok((Some(record), state))
        }
        SessionState::Dead => {
            shutdown_device(paths, &record)?;
            Ok((None, SessionState::Dead))
        }
    }
}

fn reconcile_sessions(paths: &XsimPaths, set: DeviceSet) -> Result<DeviceSessionSet, String> {
    let mut live_sessions = Vec::with_capacity(set.devices.len());
    let mut session_states = Vec::with_capacity(set.devices.len());
    let mut booted_flags = Vec::with_capacity(set.devices.len());
    for dev in &set.devices {
        let (active, sess_state) = reconcile_fleet_member(paths, &dev.udid)?;
        booted_flags.push(sess_state == SessionState::Booted);
        session_states.push(sess_state);
        live_sessions.push(active);
    }
    Ok(DeviceSessionSet {
        set,
        live_sessions,
        session_states,
        booted_flags,
    })
}

fn load_inventory(paths: &XsimPaths) -> Result<(Vec<DiscoveredRuntime>, DeviceSet), String> {
    let runtimes = discover_prepared_runtimes(&paths.runtimes_dir)?;
    Ok((runtimes, load_device_set(paths)?))
}

pub(crate) fn load_reconciled_state(ctx: &SimctlContext) -> Result<LoadedState, String> {
    let (runtimes, set) = load_inventory(&ctx.paths)?;
    let sessions = reconcile_sessions(&ctx.paths, set)?;
    Ok(LoadedState {
        runtimes,
        set: sessions.set,
        runtimes_used: crate::store::runtimes_used(&ctx.paths),
        live_sessions: sessions.live_sessions,
        session_states: sessions.session_states,
        booted_flags: sessions.booted_flags,
    })
}

/// Execute a parsed [`SimctlCommand`] cleanly against `XSIM_RUNTIMES_DIR` and `XSIM_STATE_DIR`.
#[must_use]
pub fn execute_simctl(cmd: &SimctlCommand, ctx: &SimctlContext) -> SimctlOutcome {
    execute_simctl_with_stdio(cmd, ctx, false)
}

/// Execute a parsed [`SimctlCommand`], streaming live progress/logs directly to `stderr`/`stdout`.
#[must_use]
pub fn execute_simctl_streaming(cmd: &SimctlCommand, ctx: &SimctlContext) -> SimctlOutcome {
    execute_simctl_with_stdio(cmd, ctx, true)
}

fn execute_simctl_with_stdio(
    cmd: &SimctlCommand,
    ctx: &SimctlContext,
    stream_stdio: bool,
) -> SimctlOutcome {
    match cmd {
        SimctlCommand::List {
            filter,
            search,
            available_only,
            json,
            verbose,
        } => exec_list(
            ctx,
            (*filter, *verbose),
            search.as_deref(),
            *available_only,
            *json,
        ),
        SimctlCommand::Create {
            name,
            device_type,
            runtime,
            no_template,
            locale,
        } => exec_create(
            ctx,
            name,
            device_type,
            runtime.as_deref(),
            *no_template,
            locale.as_deref(),
        ),
        SimctlCommand::Delete { target } => exec_delete(ctx, target),
        SimctlCommand::Erase { target } => exec_erase(ctx, target),
        SimctlCommand::Boot { device, options } => exec_boot(ctx, device, options, stream_stdio),
        SimctlCommand::Prewarm { device } => exec_prewarm(ctx, device),
        SimctlCommand::Standby { device } => exec_standby(ctx, device),
        SimctlCommand::Shutdown { devices, standby } => shutdown(ctx, devices, *standby),
        SimctlCommand::Template { action } => exec_template(ctx, action),
        SimctlCommand::Runtime { action } => {
            crate::runtime_cmd::exec_runtime(ctx, action, stream_stdio)
        }
        SimctlCommand::BootStatus {
            device,
            boot_if_needed,
        } => exec_bootstatus(ctx, device, *boot_if_needed, stream_stdio),
        SimctlCommand::Spawn {
            device,
            binary,
            args,
            options,
        } => crate::spawn::exec_spawn(ctx, device, (binary, args), options, stream_stdio),
        SimctlCommand::Launch {
            device,
            bundle_id,
            args,
            options,
        } => crate::launch::exec_launch(ctx, device, bundle_id, args, options, stream_stdio),
        SimctlCommand::Terminate { device, bundle_id } => exec_terminate(ctx, device, bundle_id),
        SimctlCommand::Install { device, app_path } => exec_install(ctx, device, app_path),
        SimctlCommand::Uninstall { device, bundle_id } => exec_uninstall(ctx, device, bundle_id),
        SimctlCommand::GetAppContainer {
            device,
            bundle_id,
            kind,
        } => exec_get_app_container(ctx, device, bundle_id, kind),
        SimctlCommand::AddFile { device, paths } => crate::io_cmd::add_files(ctx, device, paths),
        SimctlCommand::Diff(opts) => crate::visual::execute(opts),
        SimctlCommand::Io { device, action } => exec_io(ctx, device, action, stream_stdio),
        SimctlCommand::OpenUrl { device, url } => exec_openurl(ctx, device, url),
        other => execute_developer_command(ctx, other, stream_stdio),
    }
}

fn execute_developer_command(
    ctx: &SimctlContext,
    cmd: &SimctlCommand,
    stream_stdio: bool,
) -> SimctlOutcome {
    match cmd {
        SimctlCommand::Preset { device, preset } => preset.execute(ctx, device),
        SimctlCommand::Snapshot { action, json } => crate::snapshot::execute(ctx, action, *json),
        SimctlCommand::PbCopy { device } => crate::dev_ops::exec_pbcopy(ctx, device),
        SimctlCommand::PbPaste { device } => crate::dev_ops::exec_pbpaste(ctx, device),
        SimctlCommand::PbSync {
            source,
            destination,
            verbose,
        } => crate::pbsync::exec(ctx, source, destination, *verbose),
        SimctlCommand::Ui { device, action } => crate::dev_ops::exec_ui(ctx, device, action),
        SimctlCommand::Biometric { device, action } => {
            crate::dev_ops::exec_biometric(ctx, device, *action)
        }
        SimctlCommand::StatusBar { device, action } => {
            crate::dev_ops::exec_status_bar(ctx, device, action)
        }
        SimctlCommand::Location { device, action } => {
            crate::dev_ops::exec_location(ctx, device, action)
        }
        SimctlCommand::Push {
            device,
            bundle_id,
            payload_path,
        } => crate::dev_ops::exec_push(ctx, device, bundle_id.as_deref(), payload_path),
        SimctlCommand::Privacy {
            device,
            action,
            service,
            bundle_id,
        } => crate::dev_ops::exec_privacy(ctx, device, *action, service, bundle_id.as_deref()),
        SimctlCommand::AddMedia { device, paths } => {
            crate::dev_ops::exec_addmedia(ctx, device, paths)
        }
        SimctlCommand::JsonTo { target, command } => {
            crate::json_target::execute(ctx, command, target, stream_stdio)
        }
        SimctlCommand::Device(command) => crate::device_cmds::execute(ctx, command, stream_stdio),
        SimctlCommand::Log { device, action } => {
            crate::dev_ops::exec_log(ctx, device, action, stream_stdio)
        }
        other => crate::extra_cmds::execute_stage_i_cmd(ctx, other),
    }
}

fn exec_list(
    ctx: &SimctlContext,
    (filter, verbose): (ListFilter, bool),
    search: Option<&str>,
    available_only: bool,
    json: Option<Slashes>,
) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let runtimes = build_runtime_entries(&state);
    let mut devicetypes = build_device_type_entries(&state.runtimes);
    let mut devices = build_device_map(ctx, &state, &runtimes, available_only);
    if json.is_some() && matches!(filter, ListFilter::All | ListFilter::Devices) {
        add_sizes(ctx, devices.values_mut().flatten());
    }
    let mut pair_entries = crate::extra_cmds::build_pair_map(&state);
    let mut runtimes = runtimes;
    if let Some(term) = search {
        let term = term.to_lowercase();
        let found = |line: String| line.to_lowercase().contains(&term);
        devicetypes.retain(|entry| found(device_type_line(entry)));
        runtimes.retain(|entry| found(runtime_line(entry)));
        // The runtimes stay, as empty groups.
        for group in devices.values_mut() {
            group.retain(|entry| found(device_line(entry)));
        }
        pair_entries.retain(|udid, pair| {
            found(format!(
                "{udid} {} {} {}",
                pair.state, pair.watch.name, pair.phone.name
            ))
        });
    }

    let Some(slashes) = json else {
        let mut text = format_plain_list(
            (filter, verbose),
            &devicetypes,
            &runtimes,
            &devices,
            &state.runtimes,
        );
        if matches!(filter, ListFilter::All | ListFilter::Pairs) {
            crate::extra_cmds::append_plain_pairs(&mut text, &pair_entries);
        }
        return SimctlOutcome::ok_text(text);
    };
    let pairs_json: BTreeMap<String, serde_json::Value> = pair_entries
        .iter()
        .filter_map(|(k, v)| serde_json::to_value(v).ok().map(|jv| (k.clone(), jv)))
        .collect();
    match filter {
        ListFilter::All => apple_json::outcome(
            &FullListJson {
                devicetypes,
                runtimes,
                devices,
                pairs: pairs_json,
            },
            slashes,
        ),
        ListFilter::Devices => apple_json::outcome(&DeviceListJson { devices }, slashes),
        ListFilter::Runtimes => apple_json::outcome(&RuntimeListJson { runtimes }, slashes),
        ListFilter::DeviceTypes => {
            apple_json::outcome(&DeviceTypeListJson { devicetypes }, slashes)
        }
        ListFilter::Pairs => apple_json::outcome(
            &crate::extra_cmds::PairsListJson {
                pairs: pair_entries,
            },
            slashes,
        ),
    }
}

fn build_device_type_entries(runtimes: &[DiscoveredRuntime]) -> Vec<DeviceTypeEntry> {
    let mut seen = BTreeSet::new();
    runtimes
        .iter()
        .flat_map(crate::device_types::installed)
        .filter(|entry| seen.insert(entry.identifier.clone()))
        .collect()
}

/// Add how much disk space each simulator takes.
fn add_sizes<'a>(ctx: &SimctlContext, devices: impl Iterator<Item = &'a mut DeviceEntry>) {
    let mut usage = DiskUsage::load(&ctx.paths.state_dir, now_epoch_secs());
    for device in devices {
        let mut size = |path: &Option<String>| usage.recent(Path::new(path.as_ref()?));
        device.data_path_size = size(&device.data_path);
        device.log_path_size = size(&device.log_path);
    }
    usage.save();
}

/// When a simulator last started with this runtime.
pub(crate) fn last_used(state: &LoadedState, runtime: &DiscoveredRuntime) -> Option<String> {
    last_used_seconds(state, runtime).map(utc_seconds)
}

/// When a simulator with this runtime last started, in seconds since 1970.
pub(crate) fn last_used_seconds(state: &LoadedState, runtime: &DiscoveredRuntime) -> Option<u64> {
    let devices = state.set.devices.iter();
    devices
        .filter(|dev| dev.runtime_identifier == runtime.runtime_identifier)
        .filter_map(|dev| dev.last_booted_at.as_deref()?.parse().ok())
        .chain(
            state
                .runtimes_used
                .get(&runtime.runtime_identifier)
                .copied(),
        )
        .max()
}

fn build_runtime_entries(state: &LoadedState) -> Vec<RuntimeEntry> {
    let runtimes = state.runtimes.iter();
    runtimes
        .map(|rt| RuntimeEntry {
            bundle_path: rt.prepared_dir.display().to_string(),
            buildversion: rt.build_version.clone(),
            identifier: rt.runtime_identifier.clone(),
            is_available: true,
            is_internal: false,
            last_usage: last_used(state, rt)
                .map(|date| (rt.manifest.simulator_arch.as_str().to_owned(), date))
                .into_iter()
                .collect(),
            name: rt.runtime_name.clone(),
            platform: "iOS".to_owned(),
            runtime_root: rt.manifest.runtime_root.display().to_string(),
            supported_architectures: vec![rt.manifest.simulator_arch.as_str().to_owned()],
            supported_device_types: crate::device_types::installed(rt)
                .into_iter()
                .map(crate::device_types::summary)
                .collect(),
            version: rt.version.clone(),
        })
        .collect()
}

fn build_device_map(
    ctx: &SimctlContext,
    state: &LoadedState,
    runtimes: &[RuntimeEntry],
    available_only: bool,
) -> BTreeMap<String, Vec<DeviceEntry>> {
    let mut map: BTreeMap<String, Vec<DeviceEntry>> = BTreeMap::new();
    for (dev, &sess_state) in state.set.devices.iter().zip(state.session_states.iter()) {
        let is_available = runtimes.iter().any(|r| {
            r.identifier == dev.runtime_identifier
                && r.supported_device_types
                    .iter()
                    .any(|t| t.identifier == dev.device_type_identifier)
        });
        if available_only && !is_available {
            continue;
        }
        let state_label = active_state_label(sess_state).unwrap_or("Shutdown");
        let layout = device_layout(&ctx.paths, &dev.udid);
        let entry = DeviceEntry {
            udid: dev.udid.clone(),
            name: dev.name.clone(),
            state: state_label.to_owned(),
            is_available,
            availability_error: (!is_available)
                .then(|| "runtime profile not found in XSIM_RUNTIMES_DIR".to_owned()),
            device_type_identifier: Some(dev.device_type_identifier.clone()),
            data_path: Some(layout.data_dir.display().to_string()),
            data_path_size: None,
            log_path: Some(layout.logs_dir.display().to_string()),
            log_path_size: None,
            // Stored as seconds since 1970.
            last_booted_at: dev.last_booted_at.as_ref().map(|stored| {
                let seconds = stored.parse().ok();
                seconds.map_or_else(|| stored.clone(), utc_seconds)
            }),
        };
        map.entry(dev.runtime_identifier.clone())
            .or_default()
            .push(entry);
    }
    map
}

fn format_plain_list(
    (filter, verbose): (ListFilter, bool),
    devicetypes: &[DeviceTypeEntry],
    runtimes: &[RuntimeEntry],
    devices: &BTreeMap<String, Vec<DeviceEntry>>,
    discovered: &[DiscoveredRuntime],
) -> String {
    let mut out = String::new();
    if matches!(filter, ListFilter::All | ListFilter::DeviceTypes) {
        out.push_str("== Device Types ==\n");
        for dt in devicetypes {
            push_line(&mut out, &device_type_line(dt));
        }
    }
    if matches!(filter, ListFilter::All | ListFilter::Runtimes) {
        out.push_str("== Runtimes ==\n");
        for rt in runtimes {
            push_line(&mut out, &runtime_line(rt));
        }
    }
    if matches!(filter, ListFilter::All | ListFilter::Devices) {
        out.push_str("== Devices ==\n");
        for (rt_id, list) in devices {
            let header = discovered
                .iter()
                .find(|r| r.runtime_identifier == *rt_id)
                .map_or_else(|| rt_id.clone(), |r| device_group(r, verbose));
            push_line(&mut out, &format!("-- {header} --"));
            for dev in list {
                push_line(&mut out, &format!("    {}", device_line(dev)));
            }
        }
    }
    out
}

/// The title of the devices of a runtime. `-v` adds the build and where the runtime is.
fn device_group(runtime: &DiscoveredRuntime, verbose: bool) -> String {
    let name = &runtime.runtime_name;
    if !verbose {
        return name.clone();
    }
    let folder = runtime.prepared_dir.display();
    format!("{name} ({}) [{folder}]", runtime.build_version)
}

fn device_type_line(entry: &DeviceTypeEntry) -> String {
    format!("{} ({})", entry.name, entry.identifier)
}

fn runtime_line(entry: &RuntimeEntry) -> String {
    format!(
        "{} ({} - {}) - {}{}{}",
        entry.name,
        entry.version,
        entry.buildversion,
        entry.identifier,
        if entry.is_available { "" } else { " " },
        availability(entry.is_available)
    )
}

/// Apple puts a space after the state, also when nothing follows.
fn device_line(entry: &DeviceEntry) -> String {
    format!(
        "{} ({}) ({}) {}",
        entry.name,
        entry.udid,
        entry.state,
        availability(entry.is_available)
    )
}

fn availability(is_available: bool) -> &'static str {
    if is_available { "" } else { "(unavailable)" }
}

fn push_line(out: &mut String, line: &str) {
    out.push_str(line);
    out.push('\n');
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "in-memory String fmt::Write is infallible"
)]
pub(crate) fn push_fmt(out: &mut String, args: std::fmt::Arguments<'_>) {
    let _ = out.write_fmt(args);
}

fn create_device_data(
    ctx: &SimctlContext,
    runtime: &DiscoveredRuntime,
    data_dir: &Path,
    no_template: bool,
) -> Result<(), String> {
    let eligible = !no_template
        && !crate::template::flag_enabled(&ctx.env_vars, "XSIM_DISABLE_GOLDEN_TEMPLATE");
    if eligible
        && let Some((src, _guard)) =
            crate::template::lock_matching_template(&ctx.paths, runtime, ctx.engine)?
    {
        return crate::template::clone_data_tree(&src, data_dir, ctx.engine);
    }
    fs::create_dir_all(data_dir).map_err(|err| format!("create device dir failed: {err}"))?;
    if eligible {
        fs::write(data_dir.with_file_name("seed-pending"), [])
            .map_err(|e| format!("mark unseeded device: {e}"))?;
    }
    Ok(())
}

fn chosen_runtime_note(rt: &DiscoveredRuntime) -> String {
    let (name, id) = (&rt.runtime_name, &rt.runtime_identifier);
    let (version, build) = (&rt.version, &rt.build_version);
    format!("No runtime specified, using '{name} ({version} - {build}) - {id}'\n")
}

pub(crate) fn exec_create(
    ctx: &SimctlContext,
    name: &str,
    device_type: &str,
    runtime: Option<&str>,
    no_template: bool,
    locale: Option<&str>,
) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let rt = match resolve_runtime_in_dir(&state.runtimes, runtime, &ctx.paths.runtimes_dir) {
        Ok(r) => r,
        Err(err) => {
            let message = match runtime {
                // Without any runtime, say how to get one.
                Some(name) if state.runtimes.is_empty() => {
                    format!("Invalid runtime: {name}\n{err}")
                }
                Some(name) => format!("Invalid runtime: {name}"),
                None => err,
            };
            return SimctlOutcome::err(EXIT_INVALID_RUNTIME, message);
        }
    };
    let Some(rt) = crate::device_types::select(rt, device_type) else {
        return SimctlOutcome::err(
            EXIT_INVALID_DEVICE_TYPE,
            format!("Invalid device type: {device_type}"),
        );
    };
    let note = runtime.map_or_else(|| chosen_runtime_note(&rt), |_| String::new());
    let udid = match generate_uuid_v4_upper() {
        Ok(u) => u,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let layout = device_layout(&ctx.paths, &udid);
    if let Err(err) = create_device_data(ctx, &rt, &layout.data_dir, no_template) {
        drop(crate::session::remove_dir_tree(
            &layout.device_dir,
            ctx.engine,
        ));
        return SimctlOutcome::err(1, err);
    }
    if let Some(id) = locale
        && let Err(err) = crate::dev_ops::write_locale(&layout.data_dir, id)
    {
        drop(crate::session::remove_dir_tree(
            &layout.device_dir,
            ctx.engine,
        ));
        return err;
    }
    let stored = StoredDevice {
        udid: udid.clone(),
        name: name.to_owned(),
        device_type_identifier: rt.device_type_identifier,
        runtime_identifier: rt.runtime_identifier,
        created_at_epoch_s: now_epoch_secs(),
        last_booted_at: None,
    };
    if let Err(err) = update_device_set(&ctx.paths, |set| {
        set.devices.push(stored);
        Ok(())
    }) {
        drop(crate::session::remove_dir_tree(
            &layout.device_dir,
            ctx.engine,
        ));
        return SimctlOutcome::err(1, err);
    }
    SimctlOutcome::ok_text(format!("{udid}\n")).with_warnings(&note)
}

// Keep the entire selection locked through the mutation and registry update.
fn lock_selection<'a>(
    ctx: &SimctlContext,
    devices: impl Iterator<Item = &'a StoredDevice>,
    operation: &str,
) -> Result<Vec<(String, FileLock)>, SimctlOutcome> {
    let mut locked = Vec::new();
    for dev in devices {
        let layout = device_layout(&ctx.paths, &dev.udid);
        crate::snapshot::ensure_device_directory(ctx, dev, &layout.device_dir)
            .map_err(|e| SimctlOutcome::err(1, e))?;
        let guard = crate::template::try_device_lock(&layout)
            .map_err(|e| SimctlOutcome::err(1, e))?
            .ok_or_else(|| wrong_state(operation, "Busy"))?;
        let record =
            load_session_record(&ctx.paths, &dev.udid).map_err(|e| SimctlOutcome::err(1, e))?;
        let state = record
            .as_ref()
            .map_or(SessionState::Dead, inspect_session_state);
        if let Some(label) = active_state_label(state) {
            return Err(wrong_state(operation, label));
        }
        locked.push((dev.udid.clone(), guard));
    }
    Ok(locked)
}

fn reap_delete_tombstones(ctx: &SimctlContext) -> String {
    let registry = match crate::store::lock_device_set(&ctx.paths) {
        Ok(file) => file,
        Err(err) => return format!("warning: clean device tombstones: {err}\n"),
    };
    crate::session::reap_abandoned_dirs(
        &ctx.paths.state_dir.join("devices"),
        ".deleted-",
        registry,
        |path| crate::session::remove_dir_tree(path, ctx.engine),
    )
}

pub(crate) fn exec_delete(ctx: &SimctlContext, target: &DeleteTarget) -> SimctlOutcome {
    let warnings = reap_delete_tombstones(ctx);
    delete_devices(ctx, target).with_warnings(&warnings)
}

pub(crate) fn booted_flags_for_selector(
    paths: &XsimPaths,
    devices: &[StoredDevice],
    selector: &str,
) -> Result<Vec<bool>, String> {
    if selector != "booted" {
        return Ok(vec![false; devices.len()]);
    }
    let mut flags = Vec::with_capacity(devices.len());
    for dev in devices {
        let is_booted = load_session_record(paths, &dev.udid)?
            .is_some_and(|rec| inspect_session_state(&rec) == SessionState::Booted);
        flags.push(is_booted);
    }
    Ok(flags)
}

fn select_devices_for_delete<'a>(
    ctx: &SimctlContext,
    set: &'a DeviceSet,
    target: &DeleteTarget,
) -> Result<Vec<&'a StoredDevice>, SimctlOutcome> {
    match target {
        DeleteTarget::All => Ok(set.devices.iter().collect()),
        DeleteTarget::Unavailable => {
            ensure_runtimes_dir_complete_for_pruning(&ctx.paths.runtimes_dir)
                .map_err(|e| SimctlOutcome::err(1, e))?;
            let runtimes = discover_prepared_runtimes(&ctx.paths.runtimes_dir)
                .map_err(|e| SimctlOutcome::err(1, e))?;
            Ok(set
                .devices
                .iter()
                .filter(|dev| {
                    !runtimes
                        .iter()
                        .any(|r| r.runtime_identifier == dev.runtime_identifier)
                })
                .collect())
        }
        DeleteTarget::Devices(selectors) => named_devices(ctx, set, selectors),
    }
}

/// Lock the devices to delete. A running one is stopped first, as on a Mac, but only when none of them is busy.
fn stop_and_lock(
    ctx: &SimctlContext,
    selected: Vec<&StoredDevice>,
) -> Result<Vec<(String, FileLock)>, SimctlOutcome> {
    const OPERATION: &str = "delete device";
    let failure = |err: String| SimctlOutcome::err(1, err);
    let mut running = Vec::new();
    let mut stopped = Vec::with_capacity(selected.len());
    for dev in selected {
        let record = load_session_record(&ctx.paths, &dev.udid).map_err(failure)?;
        match record.filter(|rec| inspect_session_state(rec) != SessionState::Dead) {
            Some(record) => {
                let lock = crate::template::try_device_lock(&device_layout(&ctx.paths, &dev.udid));
                if lock.map_err(failure)?.is_none() {
                    return Err(wrong_state(OPERATION, "Busy"));
                }
                running.push((dev, record));
            }
            None => stopped.push(dev),
        }
    }
    let mut locked = lock_selection(ctx, stopped.into_iter(), OPERATION)?;
    for (_, record) in &running {
        shutdown_device(&ctx.paths, record).map_err(failure)?;
    }
    let running = running.into_iter().map(|(dev, _)| dev);
    locked.extend(lock_selection(ctx, running, OPERATION)?);
    Ok(locked)
}

fn delete_devices(ctx: &SimctlContext, target: &DeleteTarget) -> SimctlOutcome {
    let set = match load_device_set(&ctx.paths) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let selected = match select_devices_for_delete(ctx, &set, target) {
        Ok(devices) => devices,
        Err(err) => return err,
    };
    let locked = match stop_and_lock(ctx, selected) {
        Ok(locked) => locked,
        Err(err) => return err,
    };
    let tombstones = match detach_devices(&ctx.paths, &locked) {
        Ok(paths) => paths,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    // Keep the device locks until the old directory inodes have been unlinked.
    let mut errors = Vec::new();
    for path in tombstones {
        if let Err(err) = crate::session::remove_dir_tree(&path, ctx.engine) {
            errors.push(err);
        }
    }
    if errors.is_empty() {
        SimctlOutcome::ok_text(String::new())
    } else {
        SimctlOutcome::err(1, errors.join("\n"))
    }
}

// Hold the registry lock across renames and publication so lazy initialization
// cannot recreate a detached directory. Restore all names if publication fails.
fn detach_devices(
    paths: &XsimPaths,
    locked: &[(String, FileLock)],
) -> Result<Vec<PathBuf>, String> {
    let registry = crate::store::lock_device_set(paths)?;
    let mut set = load_device_set(paths)?;
    let mut moved = Vec::new();
    let result = (|| {
        for (udid, _) in locked {
            let from = device_layout(paths, udid).device_dir;
            let to = from.with_file_name(format!(".deleted-{}", generate_uuid_v4_upper()?));
            fs::rename(&from, &to).map_err(|e| format!("detach {}: {e}", from.display()))?;
            moved.push((from, to));
            set.devices.retain(|dev| dev.udid != *udid);
        }
        set.pairs.retain(|pair| {
            set.devices.iter().any(|d| d.udid == pair.watch_udid)
                && set.devices.iter().any(|d| d.udid == pair.phone_udid)
        });
        crate::store::save_device_set(paths, &set)
    })();
    if let Err(mut err) = result {
        for (from, to) in moved.into_iter().rev() {
            if let Err(e) = fs::rename(&to, &from) {
                write!(
                    err,
                    "; restore {} from {}: {e}",
                    from.display(),
                    to.display()
                )
                .ok();
            }
        }
        return Err(err);
    }
    // A concurrent fork can retain the descriptor until exec. Explicitly
    // unlock first, with descriptor close as the fallback.
    drop(registry.unlock());
    Ok(moved.into_iter().map(|(_, to)| to).collect())
}

fn exec_erase(ctx: &SimctlContext, target: &EraseTarget) -> SimctlOutcome {
    let warnings = reap_delete_tombstones(ctx);
    erase_devices(ctx, target).with_warnings(&warnings)
}

fn select_devices_for_erase<'a>(
    ctx: &SimctlContext,
    set: &'a DeviceSet,
    target: &EraseTarget,
) -> Result<Vec<&'a StoredDevice>, SimctlOutcome> {
    match target {
        EraseTarget::All => Ok(set.devices.iter().collect()),
        EraseTarget::Devices(selectors) => named_devices(ctx, set, selectors),
    }
}

/// The devices that `selectors` name, each one once.
fn named_devices<'a>(
    ctx: &SimctlContext,
    set: &'a DeviceSet,
    selectors: &[String],
) -> Result<Vec<&'a StoredDevice>, SimctlOutcome> {
    let mut selected: Vec<&StoredDevice> = Vec::with_capacity(selectors.len());
    for sel in selectors {
        let flags = booted_flags_for_selector(&ctx.paths, &set.devices, sel)
            .map_err(|e| SimctlOutcome::err(1, e))?;
        let dev = resolve_device(&set.devices, &flags, sel)
            .map_err(|(code, msg)| SimctlOutcome::err(code, msg))?;
        if selected.iter().all(|known| known.udid != dev.udid) {
            selected.push(dev);
        }
    }
    Ok(selected)
}

fn erase_devices(ctx: &SimctlContext, target: &EraseTarget) -> SimctlOutcome {
    let set = match load_device_set(&ctx.paths) {
        Ok(set) => set,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let selected = match select_devices_for_erase(ctx, &set, target) {
        Ok(devices) => devices,
        Err(err) => return err,
    };
    let locked = match lock_selection(ctx, selected.into_iter(), "erase contents and settings") {
        Ok(locked) => locked,
        Err(err) => return err,
    };
    for (udid, _) in &locked {
        let layout = device_layout(&ctx.paths, udid);
        if let Err(err) = crate::session::remove_dir_tree(&layout.session_dir, ctx.engine) {
            return SimctlOutcome::err(1, err);
        }
        for file in [
            layout.session_json,
            layout.device_dir.join(crate::preset::CONFIG),
        ] {
            if let Err(err) = fs::remove_file(&file)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return SimctlOutcome::err(1, format!("remove {} failed: {err}", file.display()));
            }
        }
        let net_dir = layout.device_dir.join("net");
        if net_dir.exists()
            && let Err(err) = fs::remove_dir_all(&net_dir)
        {
            return SimctlOutcome::err(1, format!("remove device net dir failed: {err}"));
        }
        if let Err(err) = fs::create_dir_all(&layout.data_dir) {
            return SimctlOutcome::err(1, format!("recreate device data dir failed: {err}"));
        }
    }
    SimctlOutcome::ok_text(String::new())
}

pub(crate) fn active_state_label(state: SessionState) -> Option<&'static str> {
    match state {
        SessionState::Booting => Some("Booting"),
        SessionState::Booted => Some("Booted"),
        SessionState::Standby => Some("Standby"),
        SessionState::Dead => None,
    }
}

fn touch_last_booted_at(ctx: &SimctlContext, udid: &str) -> SimctlOutcome {
    note_start(ctx, udid).map_or_else(
        |err| SimctlOutcome::err(1, err),
        |()| SimctlOutcome::ok_text(String::new()),
    )
}

/// Remember when a simulator last started, and with it when its runtime was last used.
fn note_start(ctx: &SimctlContext, udid: &str) -> Result<(), String> {
    update_device_set(&ctx.paths, |set| {
        if let Some(stored) = set.devices.iter_mut().find(|d| d.udid == udid) {
            let now = now_epoch_secs();
            stored.last_booted_at = Some(now.to_string());
            crate::store::note_runtime_used(&ctx.paths, &stored.runtime_identifier, now)?;
        }
        Ok(())
    })
}

fn select_unique_device_index(
    devices: &[StoredDevice],
    selector: &str,
) -> Result<Option<usize>, SimctlOutcome> {
    if let Some(pos) = devices
        .iter()
        .position(|d| d.udid.eq_ignore_ascii_case(selector))
    {
        return Ok(Some(pos));
    }
    let name_matches: Vec<usize> = devices
        .iter()
        .enumerate()
        .filter_map(|(idx, dev)| (dev.name == selector).then_some(idx))
        .collect();
    match name_matches.as_slice() {
        [only] => Ok(Some(*only)),
        [] => Err(SimctlOutcome::err(
            EXIT_INVALID_DEVICE,
            invalid_device("boot", selector),
        )),
        _ => Ok(None),
    }
}

fn try_fast_boot_from_standby(ctx: &SimctlContext, selector: &str) -> Option<SimctlOutcome> {
    if selector.eq_ignore_ascii_case("booted") {
        return None;
    }
    let set = match load_device_set(&ctx.paths) {
        Ok(s) => s,
        Err(err) => return Some(SimctlOutcome::err(1, err)),
    };
    let dev_idx = match select_unique_device_index(&set.devices, selector) {
        Ok(Some(idx)) => idx,
        Ok(None) => return None,
        Err(out) => return Some(out),
    };
    let udid = set.devices.get(dev_idx)?.udid.clone();
    let rec = match load_session_record(&ctx.paths, &udid) {
        Ok(Some(r)) => r,
        Ok(None) => return None,
        Err(err) => return Some(SimctlOutcome::err(1, err)),
    };
    let (state, input_connected) =
        inspect_standby_fast(&rec).unwrap_or_else(|| (inspect_session_state(&rec), false));
    match state {
        SessionState::Booting => Some(wrong_state("boot device", "Booting")),
        SessionState::Standby => {
            let res = match rec.cgroup_freeze_path.as_deref() {
                Some(freeze_path) if input_connected => {
                    resume_device_fast(&ctx.paths, &rec, freeze_path)
                }
                _ => resume_device(&ctx.paths, &rec),
            };
            if let Err(err) = res {
                return Some(SimctlOutcome::err(1, err));
            }
            Some(touch_last_booted_at(ctx, &udid))
        }
        SessionState::Booted => Some(wrong_state("boot device", "Booted")),
        SessionState::Dead => shutdown_device(&ctx.paths, &rec)
            .err()
            .map(|err| SimctlOutcome::err(1, err)),
    }
}

/// A simulator starts with a processor type of its runtime or not at all.
fn refuse_boot_arch(requested: Option<&str>, own: &str) -> Option<SimctlOutcome> {
    let requested = requested.filter(|arch| *arch != own)?;
    let reason = format!(
        "Requested architecture ({requested}) is not one of the devices supported architectures: ({own})"
    );
    Some(NsError::posix(22).outcome(&[&reason, "Invalid argument"]))
}

fn exec_boot(
    ctx: &SimctlContext,
    selector: &str,
    options: &BootOptions,
    stream_stdio: bool,
) -> SimctlOutcome {
    let fresh = options.fresh;
    if !fresh && let Some(out) = try_fast_boot_from_standby(ctx, selector) {
        return out;
    }
    let (runtimes, set) = match load_inventory(&ctx.paths) {
        Ok(inventory) => inventory,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if selector == "booted" {
        for dev in &set.devices {
            match reconcile_fleet_member(&ctx.paths, &dev.udid) {
                Ok((_, SessionState::Booted)) => return already_booted(),
                Ok(_) => {}
                Err(err) => return SimctlOutcome::err(1, err),
            }
        }
        return SimctlOutcome::err(EXIT_INVALID_DEVICE, "No devices are booted.");
    }
    let dev = match resolve_device(&set.devices, &[], selector) {
        Ok(d) => d,
        Err((code, msg)) if msg == invalid_device("", selector) => {
            return SimctlOutcome::err(code, invalid_device("boot", selector));
        }
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let (active_rec, sess_state) = match reconcile_session(&ctx.paths, &dev.udid) {
        Ok(session) => session,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    match sess_state {
        SessionState::Booting => return wrong_state("boot device", "Booting"),
        SessionState::Booted => return already_booted(),
        SessionState::Standby => {
            let Some(rec) = active_rec.as_ref() else {
                return SimctlOutcome::err(1, "missing standby session record");
            };
            if !fresh {
                if let Err(err) = resume_device(&ctx.paths, rec) {
                    return SimctlOutcome::err(1, err);
                }
                return touch_last_booted_at(ctx, &dev.udid);
            }
            if let Err(err) = shutdown_device(&ctx.paths, rec) {
                return SimctlOutcome::err(1, err);
            }
        }
        SessionState::Dead => {}
    }
    let rt = match resolve_runtime_in_dir(
        &runtimes,
        Some(&dev.runtime_identifier),
        &ctx.paths.runtimes_dir,
    ) {
        Ok(r) => r,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if let Some(refused) =
        refuse_boot_arch(options.arch.as_deref(), rt.manifest.simulator_arch.as_str())
    {
        return refused;
    }
    run_boot_with_progress(ctx, rt, dev, fresh, stream_stdio)
}

fn already_booted() -> SimctlOutcome {
    wrong_state("boot device", "Booted")
}

fn run_boot_with_progress(
    ctx: &SimctlContext,
    rt: &DiscoveredRuntime,
    dev: &StoredDevice,
    fresh: bool,
    stream_stdio: bool,
) -> SimctlOutcome {
    use std::io::{IsTerminal as _, Write as _};
    // Apple's tool is silent while it starts a simulator. Only a person at a terminal sees more here.
    let watched = stream_stdio && std::io::stderr().is_terminal();
    let mut progress = String::new();
    let mut emit = |line: &str| {
        if watched {
            let mut err_lock = std::io::stderr().lock();
            drop(err_lock.write_all(line.as_bytes()));
            drop(err_lock.write_all(b"\n"));
            drop(err_lock.flush());
        } else {
            progress.push_str(line);
            progress.push('\n');
        }
    };
    if let Err(err) = boot_and_flush(ctx, rt, dev, fresh, &mut emit) {
        return SimctlOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("{progress}{err}\n"),
        };
    }
    emit(&format!(
        "[boot 5/5] Simulator {} ({}) ready.",
        dev.name, dev.udid
    ));
    SimctlOutcome::ok_text(String::new())
}

fn boot_and_flush(
    ctx: &SimctlContext,
    rt: &DiscoveredRuntime,
    dev: &StoredDevice,
    fresh: bool,
    on_progress: &mut dyn FnMut(&str),
) -> Result<(SessionRecord, crate::session::BootWatch), String> {
    let (record, watch) = crate::preset::boot_with_progress(ctx, rt, dev, fresh, on_progress)?;
    if let Err(err) = flush_pending_offline_apps(ctx, &record, rt) {
        return Err(rollback_boot(ctx, &record, err));
    }
    note_start(ctx, &dev.udid)?;
    Ok((record, watch))
}

fn rollback_boot(ctx: &SimctlContext, record: &SessionRecord, err: String) -> String {
    match shutdown_device(&ctx.paths, record) {
        Ok(()) => err,
        Err(cleanup) => format!("{err}; shutdown failed: {cleanup}"),
    }
}

fn flush_pending_offline_apps(
    ctx: &SimctlContext,
    record: &SessionRecord,
    rt: &DiscoveredRuntime,
) -> Result<(), String> {
    let data_dir = device_layout(&ctx.paths, &record.udid).data_dir;
    let pending_root = data_dir.join(crate::session::PENDING_OFFLINE_INSTALLS_REL);
    let pending = collect_pending_app_bundles(&pending_root);
    if pending.is_empty() {
        return Ok(());
    }
    let Some(appctl) = appctl_darwin_path(Some(rt)) else {
        return Err(
            "simctl boot: offline-installed apps queued, but in-guest xsim-appctl is unavailable"
                .to_owned(),
        );
    };
    for (bundle_dir, app_path) in pending {
        let prepared = crate::ipa::PreparedInstallApp::borrowed(&app_path);
        let out = exec_install_booted(record, &data_dir, &appctl, &prepared, ctx.engine);
        if out.exit_code != 0 {
            let detail = if out.stderr.trim().is_empty() {
                format!("exit code {}", out.exit_code)
            } else {
                out.stderr.trim().to_owned()
            };
            return Err(format!(
                "register offline-installed app `{}` failed: {detail}",
                app_path.display()
            ));
        }
        crate::session::remove_dir_tree(&bundle_dir, ctx.engine)?;
    }
    if pending_root.is_dir()
        && fs::read_dir(&pending_root).is_ok_and(|mut entries| entries.next().is_none())
    {
        drop(crate::session::remove_dir_tree(&pending_root, ctx.engine));
    }
    Ok(())
}

fn collect_pending_app_bundles(pending_root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(pending_root) else {
        return found;
    };
    for entry in entries.flatten() {
        let bundle_dir = entry.path();
        if !bundle_dir.is_dir() {
            continue;
        }
        if let Ok(inner) = fs::read_dir(&bundle_dir) {
            for item in inner.flatten() {
                let p = item.path();
                if p.is_dir() && p.extension().is_some_and(|ext| ext == "app") {
                    found.push((bundle_dir, p));
                    break;
                }
            }
        }
    }
    found.sort();
    found
}

fn exec_standby(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    let sessions =
        match load_device_set(&ctx.paths).and_then(|set| reconcile_sessions(&ctx.paths, set)) {
            Ok(s) => s,
            Err(err) => return SimctlOutcome::err(1, err),
        };
    let dev = match resolve_device(&sessions.set.devices, &sessions.booted_flags, selector) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let Some(idx) = sessions.set.devices.iter().position(|d| d.udid == dev.udid) else {
        return SimctlOutcome::err(EXIT_INVALID_DEVICE, format!("Invalid device: {selector}"));
    };
    let sess_state = sessions
        .session_states
        .get(idx)
        .copied()
        .unwrap_or(SessionState::Dead);
    match sess_state {
        SessionState::Booting => wrong_state("standby", "Booting"),
        SessionState::Standby => wrong_state("standby device", "Standby"),
        SessionState::Dead => wrong_state("standby device", "Shutdown"),
        SessionState::Booted => {
            let Some(Some(record)) = sessions.live_sessions.get(idx) else {
                return SimctlOutcome::err(1, "missing active session record");
            };
            if let Err(err) = standby_device(&ctx.paths, record) {
                return SimctlOutcome::err(1, err);
            }
            SimctlOutcome::ok_text(String::new())
        }
    }
}

/// A fresh device must finish migration before the home screen can settle.
const PREWARM_FRESH_SECS: u64 = 180;
const PREWARM_MIGRATED_SECS: u64 = 60;
const PREWARM_DEFERRED_MAX: Duration = Duration::from_secs(12);
const SESSION_LIVENESS_INTERVAL: Duration = Duration::from_secs(1);
const PREWARM_HOME_POLL: Duration = Duration::from_millis(200);
const PREWARM_DEFERRED_POLL: Duration = Duration::from_millis(100);
/// Upper bound for the registration of late services, normally about 2 s after Home.
const BOOTSTATUS_SERVICES_MAX: Duration = Duration::from_secs(15);
const PREWARM_FRAME_POLL: Duration = Duration::from_millis(20);
/// Upper bound for the post-deferred-jobs readiness confirmation.
const PREWARM_FINAL_CHECK_MAX: Duration = Duration::from_millis(200);

fn default_prewarm_settle_secs(data_dir: &Path) -> u64 {
    if data_dir.join(crate::template::MIGRATION_PLIST).is_file() {
        PREWARM_MIGRATED_SECS
    } else {
        PREWARM_FRESH_SECS
    }
}

fn prewarm_settle_secs(data_dir: &Path, env_vars: &BTreeMap<String, String>) -> u64 {
    env_vars
        .get("XSIM_PREWARM_SETTLE_SECS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| default_prewarm_settle_secs(data_dir))
}

fn wait_for_prewarm_settle(
    paths: &XsimPaths,
    record: &SessionRecord,
    timeout_secs: u64,
) -> Result<(), String> {
    let layout = device_layout(paths, &record.udid);
    let timeout = Duration::from_secs(timeout_secs);
    let home_ready = layout.session_dir.join("home-ready");
    let start = Instant::now();
    let mut last_alive_check = start;
    while !home_ready.is_file() {
        if start.elapsed() >= timeout {
            return Err(format!(
                "timed out after {timeout_secs}s waiting for `{}`. Increase XSIM_PREWARM_SETTLE_SECS and retry",
                home_ready.display()
            ));
        }
        if last_alive_check.elapsed() >= SESSION_LIVENESS_INTERVAL {
            last_alive_check = Instant::now();
            check_waiting_session(record, timeout.saturating_sub(start.elapsed()), "prewarm")?;
        }
        thread::sleep(PREWARM_HOME_POLL.min(timeout.saturating_sub(start.elapsed())));
    }
    let boot_phases = layout.session_dir.join("boot-phases.json");
    wait_for_deferred_jobs(&boot_phases, record, PREWARM_DEFERRED_MAX)?;
    bounded_prewarm_final_check(&record.socket_dir.join("serve.sock"));
    Ok(())
}

/// Bound the health and engine probes by the time left in the current phase.
fn check_waiting_session(
    record: &SessionRecord,
    remaining: Duration,
    operation: &str,
) -> Result<(), String> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let session = record.clone();
    thread::spawn(move || {
        let _sent = tx.send(inspect_session_state(&session));
    });
    let state = rx
        .recv_timeout(remaining)
        .map_err(|err| format!("{operation} session check failed: {err}"))?;
    if state == SessionState::Dead {
        return Err(format!(
            "container `{}` exited during {operation}",
            record.container_name
        ));
    }
    crate::session::ended_graphics_program(record).map_or(Ok(()), Err)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferredJobsStatus {
    Pending,
    Settled,
    Failed(i64),
}

impl DeferredJobsStatus {
    /// An explicit exit code takes precedence over the staged job list.
    pub(crate) fn from_phases(phases: &serde_json::Value) -> Self {
        if let Some(rc) = phases
            .pointer("/phases_ms/chronod_rc")
            .and_then(serde_json::Value::as_i64)
            && rc != 0
        {
            return Self::Failed(rc);
        }
        match phases
            .pointer("/phases_ms/deferred_rc")
            .and_then(serde_json::Value::as_i64)
        {
            Some(0) => Self::Settled,
            Some(rc) => Self::Failed(rc),
            None if phases
                .get("deferred_jobs")
                .and_then(serde_json::Value::as_array)
                .is_some_and(Vec::is_empty) =>
            {
                Self::Settled
            }
            None => Self::Pending,
        }
    }
}

fn deferred_jobs_status(boot_phases_json: &str) -> DeferredJobsStatus {
    serde_json::from_str::<serde_json::Value>(boot_phases_json)
        .map_or(DeferredJobsStatus::Pending, |phases| {
            DeferredJobsStatus::from_phases(&phases)
        })
}

fn wait_for_deferred_jobs(
    boot_phases: &Path,
    record: &SessionRecord,
    timeout: Duration,
) -> Result<(), String> {
    let start = Instant::now();
    let mut next_alive_check = start;
    while start.elapsed() < timeout {
        let status = fs::read_to_string(boot_phases).map_or(DeferredJobsStatus::Pending, |json| {
            deferred_jobs_status(&json)
        });
        if let DeferredJobsStatus::Failed(rc) = status {
            return Err(format!(
                "prewarm deferred or chronod jobs failed with rc={rc}"
            ));
        }
        if Instant::now() >= next_alive_check {
            check_waiting_session(record, timeout.saturating_sub(start.elapsed()), "prewarm")?;
            next_alive_check = Instant::now() + SESSION_LIVENESS_INTERVAL;
        }
        if status == DeferredJobsStatus::Settled {
            return Ok(());
        }
        thread::sleep(PREWARM_DEFERRED_POLL.min(timeout.saturating_sub(start.elapsed())));
    }
    Err(format!(
        "timed out after {}s waiting for deferred jobs in `{}`",
        timeout.as_secs(),
        boot_phases.display()
    ))
}

/// After deferred jobs settle, give the display a bounded chance to publish its first frame.
fn bounded_prewarm_final_check(serve_sock: &Path) {
    let start = Instant::now();
    let remaining = || PREWARM_FINAL_CHECK_MAX.saturating_sub(start.elapsed());
    while !remaining().is_zero() {
        if crate::session::timed_get(serve_sock, "/health", remaining()).is_ok_and(|body| {
            serde_json::from_slice::<crate::session::ServeHealth>(&body)
                .is_ok_and(|health| health.frames_received >= 1)
        }) {
            return;
        }
        thread::sleep(PREWARM_FRAME_POLL.min(remaining()));
    }
}

pub(crate) fn exec_prewarm(ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let dev = match resolve_device(&state.set.devices, &state.booted_flags, selector) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let idx = state.set.devices.iter().position(|d| d.udid == dev.udid);
    let sess_state = idx
        .and_then(|i| state.session_states.get(i).copied())
        .unwrap_or(SessionState::Dead);
    match sess_state {
        SessionState::Booting => return wrong_state("prewarm device", "Booting"),
        SessionState::Standby => return SimctlOutcome::ok_text(String::new()),
        SessionState::Booted => {
            return wrong_state("prewarm device", "Booted");
        }
        SessionState::Dead => {}
    }
    let rt = match resolve_runtime_in_dir(
        &state.runtimes,
        Some(&dev.runtime_identifier),
        &ctx.paths.runtimes_dir,
    ) {
        Ok(r) => r,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let data = device_layout(&ctx.paths, &dev.udid).data_dir;
    let capture = (!data.join(crate::template::MIGRATION_PLIST).is_file()).then_some((&dev, rt));
    let settle_timeout_secs = prewarm_settle_secs(&data, &ctx.env_vars);
    let (record, _watch) = match boot_and_flush(ctx, rt, &dev, false, &mut |_| {}) {
        Ok(record) => record,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    finish_prewarm(ctx, &record, settle_timeout_secs, capture)
}

fn finish_prewarm(
    ctx: &SimctlContext,
    record: &SessionRecord,
    settle_timeout_secs: u64,
    capture: Option<(&StoredDevice, &DiscoveredRuntime)>,
) -> SimctlOutcome {
    let frozen = match wait_for_prewarm_settle(&ctx.paths, record, settle_timeout_secs)
        .and_then(|()| standby_device(&ctx.paths, record))
    {
        Ok(frozen) => frozen,
        Err(err) => return SimctlOutcome::err(1, rollback_boot(ctx, record, err)),
    };
    let mut result = touch_last_booted_at(ctx, &record.udid);
    if let Some((dev, runtime)) = capture
        && let Err(err) = crate::template::auto_capture(
            &ctx.paths,
            ctx.engine,
            dev,
            Some(runtime),
            &ctx.env_vars,
            Some(&frozen),
        )
    {
        writeln!(
            result.stderr,
            "warning: golden template capture failed: {err}"
        )
        .ok();
    }
    result
}

fn exec_template(ctx: &SimctlContext, action: &TemplateAction) -> SimctlOutcome {
    match action {
        TemplateAction::Capture { device } => {
            let state = match load_reconciled_state(ctx) {
                Ok(s) => s,
                Err(err) => return SimctlOutcome::err(1, err),
            };
            let dev = match resolve_device(&state.set.devices, &state.booted_flags, device) {
                Ok(d) => d.clone(),
                Err((code, msg)) => return SimctlOutcome::err(code, msg),
            };
            let idx = state.set.devices.iter().position(|d| d.udid == dev.udid);
            let sess_state = idx
                .and_then(|i| state.session_states.get(i).copied())
                .unwrap_or(SessionState::Dead);
            if let Some(state_name) = active_state_label(sess_state) {
                return wrong_state("capture template", state_name);
            }
            let launchd_sha = resolve_runtime_in_dir(
                &state.runtimes,
                Some(&dev.runtime_identifier),
                &ctx.paths.runtimes_dir,
            )
            .ok()
            .and_then(|rt| rt.manifest.launchd_sim_sha256.clone());
            match crate::template::capture_template(&ctx.paths, ctx.engine, &dev, launchd_sha) {
                Ok(entry) => SimctlOutcome::ok_text(format!("{}\n", entry.key)),
                Err(err) => SimctlOutcome::err(1, err),
            }
        }
        TemplateAction::List { json } => {
            let entries = match crate::template::list_templates(&ctx.paths) {
                Ok(list) => list,
                Err(err) => return SimctlOutcome::err(1, err),
            };
            if *json {
                return json_outcome(&entries);
            }
            let mut out = String::new();
            for entry in &entries {
                push_fmt(
                    &mut out,
                    format_args!("{}\t{}\n", entry.key, entry.source_udid),
                );
            }
            SimctlOutcome::ok_text(out)
        }
        TemplateAction::Delete { target } => {
            match crate::template::delete_template(&ctx.paths, ctx.engine, target) {
                Ok(_) => SimctlOutcome::ok_text(String::new()),
                Err(err) => SimctlOutcome::err(1, err),
            }
        }
    }
}

fn shutdown_all_devices(ctx: &SimctlContext, state: &LoadedState, standby: bool) -> SimctlOutcome {
    let mut warnings = String::new();
    for (idx, dev) in state.set.devices.iter().enumerate() {
        let Some(Some(record)) = state.live_sessions.get(idx) else {
            continue;
        };
        if standby {
            if state.session_states.get(idx).copied() == Some(SessionState::Booted)
                && let Err(err) = standby_device(&ctx.paths, record)
            {
                return SimctlOutcome::err(1, err);
            }
            continue;
        }
        if let Err(err) = shutdown_device(&ctx.paths, record) {
            return SimctlOutcome::err(1, err);
        }
        finish_shutdown(ctx, state, record, dev, &mut warnings);
    }
    let mut outcome = SimctlOutcome::ok_text(String::new());
    outcome.stderr = warnings;
    outcome
}

/// The answer to arguments that make no sense. These two commands look for the device before the rest.
#[must_use]
pub fn refuse(error: &SimctlParseError, args: &[String], paths: &XsimPaths) -> SimctlOutcome {
    let unknown_device = |device: &String| {
        let set = load_device_set(paths).ok()?;
        let flags = booted_flags_for_selector(paths, &set.devices, device).ok()?;
        resolve_device(&set.devices, &flags, device).err()
    };
    if let [command, device, _action, ..] = args
        && matches!(command.as_str(), "location" | "status_bar")
        && let Some((code, message)) = unknown_device(device)
    {
        return SimctlOutcome::err(code, message);
    }
    error.outcome()
}

/// Every device has to exist before the first one stops. Then all are tried, also after a failure.
fn shutdown(ctx: &SimctlContext, selectors: &[String], standby: bool) -> SimctlOutcome {
    if let [selector] = selectors {
        return exec_shutdown(ctx, selector, standby);
    }
    let set = match load_device_set(&ctx.paths) {
        Ok(set) => set,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let devices = match named_devices(ctx, &set, selectors) {
        Ok(devices) => devices,
        Err(refused) => return refused,
    };
    let mut warnings = String::new();
    let mut failed = false;
    for device in devices {
        let outcome = exec_shutdown(ctx, &device.udid, standby);
        if outcome.exit_code == 0 {
            warnings.push_str(&outcome.stderr);
        } else {
            failed = true;
        }
    }
    if failed {
        // Apple's words, also for this command.
        let reason = "Errors encountered while erasing multiple devices.";
        return NsError::sim(405)
            .outcome(&[reason])
            .with_warnings(&warnings);
    }
    SimctlOutcome::ok_text(String::new()).with_warnings(&warnings)
}

pub(crate) fn exec_shutdown(ctx: &SimctlContext, selector: &str, standby: bool) -> SimctlOutcome {
    let state = match load_reconciled_state(ctx) {
        Ok(s) => s,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    if selector.eq_ignore_ascii_case("all") {
        return shutdown_all_devices(ctx, &state, standby);
    }
    if standby {
        return exec_standby(ctx, selector);
    }
    if selector == "booted" && !state.booted_flags.contains(&true) {
        return SimctlOutcome::ok_text(String::new());
    }
    let dev = match resolve_device(&state.set.devices, &state.booted_flags, selector) {
        Ok(d) => d.clone(),
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let Some(idx) = state.set.devices.iter().position(|d| d.udid == dev.udid) else {
        return SimctlOutcome::err(EXIT_INVALID_DEVICE, format!("Invalid device: {selector}"));
    };
    let Some(Some(record)) = state.live_sessions.get(idx) else {
        return wrong_state("shutdown device", "Shutdown");
    };
    if let Err(err) = shutdown_device(&ctx.paths, record) {
        return SimctlOutcome::err(1, err);
    }
    let mut outcome = SimctlOutcome::ok_text(String::new());
    finish_shutdown(ctx, &state, record, &dev, &mut outcome.stderr);
    outcome
}

fn finish_shutdown(
    ctx: &SimctlContext,
    state: &LoadedState,
    record: &SessionRecord,
    dev: &StoredDevice,
    warnings: &mut String,
) {
    let engine = ContainerEngine::parse_name(&record.engine).unwrap_or(ctx.engine);
    let runtime = find_device_runtime(&state.runtimes, dev);
    if let Err(err) = crate::template::maybe_auto_capture_template(
        &ctx.paths,
        engine,
        dev,
        runtime,
        &ctx.env_vars,
    ) {
        writeln!(warnings, "warning: golden template capture failed: {err}").ok();
    }
    // Prepare after capture, while the device is idle. Keep the boot-time
    // fallback for clones, unclean stops and unavailable runtime images.
    if let Some(rt) = runtime {
        let layout = device_layout(&ctx.paths, &dev.udid);
        with_stopped_device(&layout, |data| {
            let image = crate::session::resolve_detached_image(rt, &ctx.env_vars);
            crate::icon_cache::prepare(engine, data, &image, &mut |msg| {
                writeln!(warnings, "warning: {msg}").ok();
            });
        });
    }
}

fn with_stopped_device(layout: &crate::store::DeviceLayout, prepare: impl FnOnce(&Path)) {
    // A new boot can win the lock after the session was removed.
    if let Ok(Some(_guard)) = crate::template::try_device_lock(layout)
        && matches!(layout.session_json.try_exists(), Ok(false))
    {
        prepare(&layout.data_dir);
    }
}

const DEFAULT_BOOTSTATUS_TIMEOUT_SECS: u64 = 120;
const BOOTSTATUS_HOME_POLL: Duration = Duration::from_millis(50);
const BOOTSTATUS_FRAME_PROBE: Duration = Duration::from_millis(200);

fn positive_seconds(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok().filter(|&n| n > 0)
}

fn bootstatus_timeout(env: &BTreeMap<String, String>, warnings: &mut String) -> Duration {
    if let Some(raw) = env
        .get("XSIM_BOOTSTATUS_TIMEOUT_SECS")
        .filter(|s| !s.trim().is_empty())
    {
        if let Some(secs) = positive_seconds(raw) {
            return Duration::from_secs(secs);
        }
        warnings.push_str(
            "xsim: warning: invalid XSIM_BOOTSTATUS_TIMEOUT_SECS (expected positive seconds)\n",
        );
    }
    let secs = env
        .get("XSIM_BOOT_TIMEOUT_SECS")
        .and_then(|raw| positive_seconds(raw))
        .unwrap_or(DEFAULT_BOOTSTATUS_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

fn bootstatus_frames(record: &SessionRecord) -> String {
    let socket = record.socket_dir.join("serve.sock");
    crate::session::timed_get(socket, "/health", BOOTSTATUS_FRAME_PROBE)
        .ok()
        .and_then(|body| serde_json::from_slice::<crate::session::ServeHealth>(&body).ok())
        .map_or_else(
            || "unavailable".to_owned(),
            |h| h.frames_received.to_string(),
        )
}

/// Arm before checking the marker so publication cannot fall between
/// the existence check and the wait. Polling still covers lost events.
fn home_watch(dir: &Path) -> Option<std::os::fd::OwnedFd> {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).ok()?;
    let flags =
        WatchFlags::CREATE | WatchFlags::MOVED_TO | WatchFlags::ONLYDIR | WatchFlags::DONT_FOLLOW;
    inotify::add_watch(&fd, dir, flags).ok()?;
    Some(fd)
}

/// Directory changes only wake the caller. The marker and transport
/// checks remain authoritative, including after queue overflow.
fn home_changed(fd: &std::os::fd::OwnedFd, delay: Duration) -> Option<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    let timeout = Timespec::try_from(delay).ok()?;
    if poll(&mut fds, Some(&timeout)).ok()? == 0 {
        return Some(false);
    }
    let mut events = [0_u8; 4096];
    rustix::io::read(fd, &mut events[..]).ok().map(|n| n > 0)
}

/// Report a Home confirmed without migration and failed deferred jobs once Home is ready.
fn push_ready_warnings(phases: &serde_json::Value, warnings: &mut String) {
    if phases
        .pointer("/phases_ms/live_home_ms")
        .is_some_and(serde_json::Value::is_number)
    {
        warnings
            .push_str("xsim: warning: confirmed live SpringBoard Home without a migration plist\n");
    }
    if let DeferredJobsStatus::Failed(rc) = DeferredJobsStatus::from_phases(phases) {
        push_fmt(
            warnings,
            format_args!("xsim: warning: deferred bootstrap exited with code {rc}\n"),
        );
    }
}

/// Contacts, location, the pasteboard and other services are registered just after Home. An app
/// that asks earlier is told that they do not exist, so wait for them. Slow registration only warns.
fn wait_for_late_services(phases_path: &Path, max: Duration, warnings: &mut String) {
    let start = Instant::now();
    loop {
        let Some(phases) = fs::read(phases_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        else {
            return;
        };
        let staged = phases
            .get("deferred_jobs")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|jobs| !jobs.is_empty());
        let pending =
            staged && DeferredJobsStatus::from_phases(&phases) == DeferredJobsStatus::Pending;
        let remaining = max.saturating_sub(start.elapsed());
        if pending && !remaining.is_zero() {
            thread::sleep(BOOTSTATUS_HOME_POLL.min(remaining));
            continue;
        }
        push_ready_warnings(&phases, warnings);
        if pending {
            push_fmt(
                warnings,
                format_args!(
                    "xsim: warning: Home is ready, but some services are not registered after {}s\n",
                    max.as_secs()
                ),
            );
        }
        return;
    }
}

fn wait_for_bootstatus_home(
    record: &SessionRecord,
    session_dir: &Path,
    start: Instant,
    timeout: Duration,
    warnings: &mut String,
) -> Result<(), String> {
    let marker = session_dir.join("home-ready");
    let phases_path = session_dir.join("boot-phases.json");
    let mut watch = home_watch(session_dir);
    let mut home_timeout = None;
    let mut last_check = start;
    loop {
        let ready = marker.is_file();
        if home_timeout.is_none()
            && let Ok(bytes) = fs::read(&phases_path)
            && let Ok(phases) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(ms) = phases
                .pointer("/phases_ms/home_wait_timeout_ms")
                .and_then(serde_json::Value::as_number)
        {
            home_timeout = Some(ms.clone());
            push_fmt(
                warnings,
                format_args!("xsim: warning: Home UI unseen after {ms}ms (boot-phases.json)\n"),
            );
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if ready {
            let max = BOOTSTATUS_SERVICES_MAX.min(remaining);
            wait_for_late_services(&phases_path, max, warnings);
            return Ok(());
        }
        if remaining.is_zero() {
            let detail =
                home_timeout.map_or_else(String::new, |ms| format!(", home_wait_timeout_ms={ms}"));
            return Err(format!(
                "home-ready not reached within {}s (frames={}, home_ready_exists=false{detail})",
                timeout.as_secs(),
                bootstatus_frames(record)
            ));
        }
        if last_check.elapsed() >= SESSION_LIVENESS_INTERVAL {
            last_check = Instant::now();
            if let Err(err) = check_waiting_session(record, remaining, "bootstatus")
                && start.elapsed() < timeout
            {
                return Err(err);
            }
        }
        let delay = BOOTSTATUS_HOME_POLL.min(timeout.saturating_sub(start.elapsed()));
        if watch
            .as_ref()
            .and_then(|fd| home_changed(fd, delay))
            .is_none()
        {
            watch = None;
            thread::sleep(delay.min(timeout.saturating_sub(start.elapsed())));
        }
    }
}

fn bootstatus_launch_context(ctx: &SimctlContext) -> SimctlContext {
    // Only an explicit, valid status budget overrides standalone boot's initial frame wait.
    let mut launch = ctx.clone();
    if let Some(secs) = ctx
        .env_vars
        .get("XSIM_BOOTSTATUS_TIMEOUT_SECS")
        .and_then(|raw| positive_seconds(raw))
    {
        launch
            .env_vars
            .insert("XSIM_BOOT_TIMEOUT_SECS".into(), secs.to_string());
    }
    launch
}

fn bootstatus_session(
    ctx: &SimctlContext,
    selector: &str,
    boot_if_needed: bool,
) -> Result<(SessionRecord, Option<crate::session::BootWatch>), SimctlOutcome> {
    let failure = |err: String| SimctlOutcome::err(1, err);
    let state = load_reconciled_state(ctx).map_err(failure)?;
    let dev = resolve_device(&state.set.devices, &state.booted_flags, selector)
        .map_err(|(code, msg)| SimctlOutcome::err(code, msg))?;
    let idx = state.set.devices.iter().position(|d| d.udid == dev.udid);
    let sess_state = idx
        .and_then(|i| state.session_states.get(i).copied())
        .unwrap_or(SessionState::Dead);
    let active = idx.and_then(|i| state.live_sessions.get(i).and_then(Option::as_ref));
    let record = match sess_state {
        SessionState::Booting | SessionState::Booted => active
            .cloned()
            .ok_or_else(|| SimctlOutcome::err(1, "missing booted session record"))?,
        SessionState::Standby if boot_if_needed => {
            let rec =
                active.ok_or_else(|| SimctlOutcome::err(1, "missing standby session record"))?;
            let resumed = resume_device(&ctx.paths, rec).map_err(failure)?;
            note_start(ctx, &dev.udid).map_err(failure)?;
            resumed
        }
        SessionState::Standby => {
            return Err(SimctlOutcome::err(
                EXIT_INVALID_STATE,
                format!("Device {} is in standby (pass -b to resume).", dev.udid),
            ));
        }
        SessionState::Dead if boot_if_needed => {
            let rt = resolve_runtime_in_dir(
                &state.runtimes,
                Some(&dev.runtime_identifier),
                &ctx.paths.runtimes_dir,
            )
            .map_err(failure)?;
            let launch = bootstatus_launch_context(ctx);
            let (record, watch) =
                boot_and_flush(&launch, rt, dev, false, &mut |_| {}).map_err(failure)?;
            return Ok((record, Some(watch)));
        }
        SessionState::Dead => {
            return Err(SimctlOutcome::err(
                EXIT_INVALID_STATE,
                format!("Device {} is not booted (pass -b to boot).", dev.udid),
            ));
        }
    };
    Ok((record, None))
}

fn wait_for_bootstatus_ready(
    record: &SessionRecord,
    session_dir: &Path,
    start: Instant,
    timeout: Duration,
    (warnings, report): (&mut String, &mut Report),
) -> Result<(), String> {
    report.step(Step::BackBoard);
    let display = wait_for_boot_ready_since(record, start, timeout);
    if display.is_err() && start.elapsed() < timeout {
        return display;
    }
    report.step(Step::SystemApp);
    // At the deadline, probe Home once even if transport readiness failed.
    let home = wait_for_bootstatus_home(record, session_dir, start, timeout, warnings);
    match (display, home) {
        (Err(display), Err(home)) => Err(format!("{display}; {home}")),
        (display, home) => display.and(home),
    }
}

/// Wait until a stopped simulator starts to boot. For a caller that can't press Ctrl-C, `timeout` is the limit.
fn wait_for_a_start(
    ctx: &SimctlContext,
    dev: &StoredDevice,
    (timeout, interactive): (Duration, bool),
    report: &mut Report,
) -> Result<(), SimctlOutcome> {
    const TICK: Duration = Duration::from_millis(200);
    let failure = |err: String| SimctlOutcome::err(1, err);
    let start = Instant::now();
    let mut waiting = false;
    loop {
        let (.., state, _) = find_device_and_session(ctx, &dev.udid)
            .map_err(|(code, msg)| SimctlOutcome::err(code, msg))?;
        if state != SessionState::Dead {
            return Ok(());
        }
        if !waiting {
            waiting = true;
            if interactive {
                // Ending the wait with Ctrl-C is no failure on a Mac.
                let always = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
                signal_hook::flag::register_conditional_shutdown(
                    signal_hook::consts::SIGINT,
                    0,
                    always,
                )
                .map_err(|err| failure(format!("cannot watch for Ctrl-C: {err}")))?;
            }
            report.print("Device is shutdown or shutting down. Waiting for boot to begin...\n");
        }
        if !interactive && start.elapsed() >= timeout {
            let seconds = timeout.as_secs();
            return Err(failure(format!(
                "Device {} did not begin to boot within {seconds}s (pass -b to boot it)",
                dev.udid
            )));
        }
        thread::sleep(TICK);
    }
}

pub(crate) fn exec_bootstatus(
    ctx: &SimctlContext,
    selector: &str,
    boot_if_needed: bool,
    interactive: bool,
) -> SimctlOutcome {
    let mut warnings = String::new();
    let timeout = bootstatus_timeout(&ctx.env_vars, &mut warnings);
    let (dev, _, state, _) = match find_device_and_session(ctx, selector) {
        Ok(found) => found,
        Err((code, msg)) => return SimctlOutcome::err(code, msg).with_warnings(&warnings),
    };
    let mut report = Report::new(&dev, interactive);
    let done = if boot_if_needed {
        if state == SessionState::Dead {
            report.print("Booting device...\n");
            report.step(Step::Booting);
        }
        Ok(())
    } else {
        wait_for_a_start(ctx, &dev, (timeout, interactive), &mut report)
    };
    let done = done.and_then(|()| {
        follow_boot(
            ctx,
            &dev,
            (boot_if_needed, timeout),
            (&mut warnings, &mut report),
        )
    });
    let mut outcome = match done {
        Ok(()) => {
            report.step(Step::Finished);
            SimctlOutcome::ok_text(String::new())
        }
        Err(outcome) => outcome,
    };
    outcome.stdout = report.rest();
    outcome.with_warnings(&warnings)
}

/// Follow the start of `dev` until the Home screen is there. With `boot`, start it first.
fn follow_boot(
    ctx: &SimctlContext,
    dev: &StoredDevice,
    (boot, timeout): (bool, Duration),
    (warnings, report): (&mut String, &mut Report),
) -> Result<(), SimctlOutcome> {
    let start = Instant::now();
    let (record, watch) = bootstatus_session(ctx, &dev.udid, boot)?;
    let layout = device_layout(&ctx.paths, &record.udid);
    let ready = wait_for_bootstatus_ready(
        &record,
        &layout.session_dir,
        start,
        timeout,
        (&mut *warnings, report),
    );
    warnings.extend(crate::memory_kills::take_warning(&layout));
    ready.map_err(|err| {
        let err = if watch.is_some() {
            rollback_boot(ctx, &record, err)
        } else {
            err
        };
        SimctlOutcome::err(1, err)
    })
}

pub(crate) fn collect_simctl_child_env(
    env_vars: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    env_vars
        .iter()
        .filter(|(k, _)| k.starts_with("SIMCTL_CHILD_"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

pub(crate) fn exec_terminate(
    ctx: &SimctlContext,
    selector: &str,
    bundle_id: &str,
) -> SimctlOutcome {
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

pub(crate) fn offline_guard(
    ctx: &SimctlContext,
    dev: &StoredDevice,
) -> Result<FileLock, SimctlOutcome> {
    let guard = crate::snapshot::device_guard(ctx, dev, crate::snapshot::DeviceAccess::Offline)
        .map_err(|e| SimctlOutcome::err(1, e))?;
    let (_, _, state, _) = resolve_device_and_session(ctx, &dev.udid)
        .map_err(|(code, msg)| SimctlOutcome::err(code, msg))?;
    if let Some(label) = active_state_label(state) {
        return Err(wrong_state("lookup", label));
    }
    Ok(guard)
}

pub(crate) fn app_mutation_guard(
    ctx: &SimctlContext,
    dev: &StoredDevice,
    state: SessionState,
) -> Result<FileLock, SimctlOutcome> {
    if state == SessionState::Dead {
        return offline_guard(ctx, dev);
    }
    crate::snapshot::device_guard(ctx, dev, crate::snapshot::DeviceAccess::Shared)
        .map_err(|e| SimctlOutcome::err(1, e))
}

/// Unpack the app in a file, folder or web address for the processor of a device, without
/// installing it.
///
/// # Errors
/// Returns why the device does not exist, or why the app cannot run on it.
pub fn prepare_app(
    ctx: &SimctlContext,
    selector: &str,
    app_path: &Path,
) -> Result<crate::ipa::PreparedInstallApp, String> {
    let (dev, _, _, runtimes) =
        resolve_device_and_session(ctx, selector).map_err(|(_, message)| message)?;
    let arch = crate::ipa::target_arch(find_device_runtime(&runtimes, &dev));
    crate::ipa::prepare_install_app(app_path, arch, &ctx.paths.state_dir.join("tmp"))
        .map_err(|e| e.to_string())
}

/// Why a command that needs a running simulator cannot do its work.
fn not_running(state: SessionState) -> Option<SimctlOutcome> {
    match state {
        SessionState::Standby => Some(wrong_state("lookup", "Standby")),
        SessionState::Dead => Some(wrong_state("lookup", "Shutdown")),
        SessionState::Booting | SessionState::Booted => None,
    }
}

fn exec_install(ctx: &SimctlContext, selector: &str, app_path: &Path) -> SimctlOutcome {
    let (dev, maybe_rec, sess_state, runtimes) = match resolve_device_and_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    if let Some(refusal) = not_running(sess_state) {
        return refusal;
    }
    let _guard = match app_mutation_guard(ctx, &dev, sess_state) {
        Ok(lock) => lock,
        Err(err) => return err,
    };
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
    let rt = find_device_runtime(&runtimes, &dev);
    let target_arch = crate::ipa::target_arch(rt);
    let scratch = ctx.paths.state_dir.join("tmp");
    let warnings = crate::ipa::reap_install_staging(&scratch);
    let install = || {
        let prepared = match crate::ipa::prepare_install_app(app_path, target_arch, &scratch) {
            Ok(prepared) => prepared,
            Err(err) => return install_failure(app_path, &err),
        };
        if let (Some(record), Some(appctl)) = (maybe_rec, appctl_darwin_path(rt)) {
            return exec_install_booted(&record, &data_dir, &appctl, &prepared, ctx.engine);
        }
        SimctlOutcome::err(EXIT_UNSUPPORTED, "in-guest appctl bridge is unavailable")
    };
    install().with_warnings(&warnings)
}

/// The app never reached the simulator.
fn install_failure(app_path: &Path, err: &std::io::Error) -> SimctlOutcome {
    const WHAT: &str = "Simulator device failed to install the application.";
    let path = app_path.display();
    if !is_web_address(app_path) && !app_path.exists() {
        let reason = "Unhandled error domain NSPOSIXErrorDomain, code 2";
        let detail = format!("lstat of {path} failed: No such file or directory");
        return NsError::posix(2).request(WHAT, &detail, reason);
    }
    let err = err.to_string();
    if app_path.is_file() {
        let detail = format!("Failed to extract {path}: {err}");
        return NsError::new("IXErrorDomain", 42).request(WHAT, &detail, "Failed to extract IPA.");
    }
    SimctlOutcome::err(1, format!("simctl install: {err}"))
}

fn is_web_address(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|path| path.starts_with("https://") || path.starts_with("http://"))
}

fn exec_install_booted(
    record: &SessionRecord,
    data_dir: &Path,
    appctl: &str,
    prepared: &crate::ipa::PreparedInstallApp,
    engine: ContainerEngine,
) -> SimctlOutcome {
    let (bundle_id, _exec) = match crate::store::read_bundle_plist(prepared.app_path()) {
        Ok(info) => info,
        Err(err) => return SimctlOutcome::err(1, err),
    };
    let (stage_dir, darwin_app) =
        match crate::session::stage_prepared_bundle_for_appctl(data_dir, prepared, engine) {
            Ok(staged) => staged,
            Err(err) => return SimctlOutcome::err(1, err),
        };
    let args = ["install".to_owned(), darwin_app, bundle_id.clone()];
    let spawn_res =
        spawn_in_device_with_env(record, appctl, &args, &crate::session::install_child_env());
    if crate::safe_path::reject_symlink_ancestors(data_dir, &stage_dir).is_ok() {
        drop(crate::session::remove_dir_tree(&stage_dir, engine));
    }
    match spawn_res {
        Ok((0, _, _)) => SimctlOutcome::ok_text(String::new()),
        Ok((code, stdout, stderr)) => {
            appctl_failure_outcome(code, &format!("install {bundle_id}"), &stdout, &stderr)
        }
        Err(err) => SimctlOutcome::err(1, err),
    }
}

fn exec_uninstall(ctx: &SimctlContext, selector: &str, bundle_id: &str) -> SimctlOutcome {
    let (dev, maybe_rec, sess_state, runtimes) = match resolve_device_and_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    if let Some(refusal) = not_running(sess_state) {
        return refusal;
    }
    let _guard = match app_mutation_guard(ctx, &dev, sess_state) {
        Ok(lock) => lock,
        Err(err) => return err,
    };
    let rt = find_device_runtime(&runtimes, &dev);
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
    if let Some(rt_ref) = rt
        && let Ok(bundle) = find_app_bundle(Some(rt_ref), &data_dir, bundle_id)
        && bundle.is_system
    {
        return NsError::new("IXErrorDomain", 22).request(
            &format!("Simulator device failed to uninstall {bundle_id}."),
            &format!(
                "App with identity [{bundle_id}/Invalid/[system-defined]] cannot be uninstalled"
            ),
            "Uninstall prohibited.",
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
    SimctlOutcome::err(EXIT_UNSUPPORTED, "in-guest appctl bridge is unavailable")
}

fn exec_get_app_container(
    ctx: &SimctlContext,
    selector: &str,
    bundle_id: &str,
    kind: &AppContainerKind,
) -> SimctlOutcome {
    let (dev, maybe_rec, sess_state, runtimes) = match resolve_device_and_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err((code, msg)) => return SimctlOutcome::err(code, msg),
    };
    let rt = find_device_runtime(&runtimes, &dev);
    let data_dir = device_layout(&ctx.paths, &dev.udid).data_dir;
    if sess_state == SessionState::Booted
        && let (Some(record), Some(appctl)) = (maybe_rec, appctl_darwin_path(rt))
        && let Some(outcome) =
            exec_get_app_container_booted(&record, &data_dir, rt, &appctl, bundle_id, kind)
    {
        return outcome;
    }
    if sess_state != SessionState::Booted {
        return ns_error::not_booted(active_state_label(sess_state).unwrap_or("Shutdown"));
    }
    exec_get_app_container_from_files(rt, &data_dir, bundle_id, kind, ctx.engine)
}

fn exec_get_app_container_booted(
    record: &SessionRecord,
    data_dir: &Path,
    rt: Option<&DiscoveredRuntime>,
    appctl: &str,
    bundle_id: &str,
    kind: &AppContainerKind,
) -> Option<SimctlOutcome> {
    let kind_str = match kind {
        AppContainerKind::App => "app",
        AppContainerKind::Data => "data",
        AppContainerKind::Groups | AppContainerKind::Group(_) => return None,
    };
    let args = [
        "container".to_owned(),
        bundle_id.to_owned(),
        kind_str.to_owned(),
    ];
    let stdout = match spawn_in_device_with_env(record, appctl, &args, &BTreeMap::new()) {
        Ok((0, stdout, _)) => stdout,
        // Some of Apple's apps have no container. A Mac prints the missing value.
        Ok((_, _, stderr)) if stderr.contains("container (data) unavailable") => {
            return Some(SimctlOutcome::ok_text("(null)\n".to_owned()));
        }
        _ => return None,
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

fn exec_get_app_container_from_files(
    rt: Option<&DiscoveredRuntime>,
    data_dir: &Path,
    bundle_id: &str,
    kind: &AppContainerKind,
    engine: ContainerEngine,
) -> SimctlOutcome {
    let Ok(bundle) = find_app_bundle(rt, data_dir, bundle_id) else {
        return ns_error::no_such_file();
    };
    let target_path = match kind {
        AppContainerKind::App => bundle.app_dir,
        AppContainerKind::Data => {
            if let Err(err) = crate::session::ensure_device_dir(&bundle.data_dir, engine) {
                return SimctlOutcome::err(1, err);
            }
            bundle.data_dir
        }
        AppContainerKind::Groups => {
            let mut lines = String::new();
            for (name, path) in crate::app_groups::containers(data_dir, &bundle.app_dir) {
                push_fmt(&mut lines, format_args!("{name}\t{}\n", path.display()));
            }
            return SimctlOutcome::ok_text(lines);
        }
        AppContainerKind::Group(name) => {
            match crate::app_groups::containers(data_dir, &bundle.app_dir).remove(name) {
                Some(path) => path,
                None => {
                    return wrong_usage(
                        "get_app_container",
                        &format!("`{bundle_id}` has no container for the app group `{name}`"),
                    );
                }
            }
        }
    };
    SimctlOutcome::ok_text(format!("{}\n", target_path.display()))
}

pub(crate) fn find_device_runtime<'a>(
    runtimes: &'a [DiscoveredRuntime],
    dev: &StoredDevice,
) -> Option<&'a DiscoveredRuntime> {
    runtimes
        .iter()
        .find(|r| r.runtime_identifier == dev.runtime_identifier)
}

pub(crate) fn appctl_darwin_path(rt: Option<&DiscoveredRuntime>) -> Option<String> {
    let runtime = rt?;
    if runtime.prepared_dir.join("bridges/xsim-appctl").is_file() {
        return Some("/Volumes/SystemRoot/var/lib/xsim/prepared/bridges/xsim-appctl".to_owned());
    }
    None
}

/// The same program under the name that iOS shows when an app wants to paste what it copied. Older prepared
/// runtimes have only `xsim-appctl`.
pub(crate) fn clipboard_darwin_path(rt: Option<&DiscoveredRuntime>) -> Option<String> {
    const NAME: &str = "CoreSimulator-Bridge";
    let appctl = appctl_darwin_path(rt)?;
    let named = rt?.prepared_dir.join("bridges").join(NAME).is_file();
    Some(match appctl.strip_suffix("xsim-appctl") {
        Some(folder) if named => format!("{folder}{NAME}"),
        _ => appctl,
    })
}

pub(crate) fn parse_appctl_pid(stdout: &str) -> Option<u32> {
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

pub(crate) fn appctl_failure_outcome(
    code: i32,
    op_label: &str,
    stdout: &str,
    stderr: &str,
) -> SimctlOutcome {
    if let Some(outcome) =
        ns_error::from_guest(op_label, stderr).or_else(|| ns_error::from_guest(op_label, stdout))
    {
        return outcome;
    }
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

fn exec_io(
    ctx: &SimctlContext,
    selector: &str,
    action: &IoAction,
    interactive: bool,
) -> SimctlOutcome {
    if *action == IoAction::Enumerate {
        return crate::io_ports::enumerate(ctx, selector);
    }
    let (dev, record, _runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err(out) => return out,
    };
    let socket = record.socket_dir.join("serve.sock");
    let cut = |mask| crate::screen_mask::Cut::new(mask, &dev.device_type_identifier);
    match action {
        IoAction::Enumerate => crate::io_ports::enumerate(ctx, &dev.udid),
        IoAction::NoSuchDisplay { name, note } => {
            let reason = format!("Device does not have a '{name}' display port");
            let mut refused = NsError::posix(22).outcome(&[&reason, "Invalid argument"]);
            refused
                .stderr
                .insert_str(0, &format!("{note}Error: {reason}\n\n"));
            refused
        }
        IoAction::Screenshot {
            output_path,
            image_type,
            mask,
            display_named,
        } => {
            let display = (!display_named).then(|| crate::capture::display_uuid(&dev.udid));
            let options = (*image_type, cut(*mask), display.as_deref());
            crate::capture::screenshot(&socket, output_path, options)
        }
        IoAction::RecordVideo {
            output_path,
            force,
            codec,
            duration_secs,
            mask,
            display_named,
        } => {
            let refused = !force && output_path.exists();
            if interactive && !display_named && !refused {
                let display = crate::capture::display_uuid(&dev.udid);
                let note = crate::capture::default_display_note(&display);
                drop(std::io::Write::write_all(
                    &mut std::io::stderr(),
                    note.as_bytes(),
                ));
            }
            let options = (*codec, duration_secs.map(Duration::from_secs), cut(*mask));
            crate::capture::record_video(&socket, output_path, *force, options, interactive)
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

fn parse_loopback_http_port(url: &str) -> Option<u16> {
    let trimmed = url.trim();
    let (scheme, after_scheme) = trimmed.split_once("://")?;
    let default_port = if scheme.eq_ignore_ascii_case("http") {
        80
    } else if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        return None;
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    let port = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (host, tail) = after_bracket.split_once(']')?;
        if host != "::1" {
            return None;
        }
        if tail.is_empty() {
            default_port
        } else {
            tail.strip_prefix(':')?.parse::<u16>().ok()?
        }
    } else if let Some((host, port_str)) = host_port.split_once(':') {
        if !(host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost"))
            || port_str.contains(':')
        {
            return None;
        }
        port_str.parse::<u16>().ok()?
    } else if host_port == "127.0.0.1" || host_port.eq_ignore_ascii_case("localhost") {
        default_port
    } else {
        return None;
    };
    (port != 0).then_some(port)
}

fn wait_podman_loopback_port_ready(container_name: &str, port: u16) {
    // `podman --network=pasta:-T,auto` polls host loopback listeners periodically;
    // waiting briefly for the container-side listening socket avoids a cold ECONNREFUSED.
    const SCRIPT: &str = "want=\":$1:0A\"; i=0; \
        while [ \"$i\" -lt 30 ]; do \
            for f in /proc/net/tcp /proc/net/tcp6; do \
                [ -r \"$f\" ] || continue; \
                while read -r _ local _ st _; do \
                    case \"$local:$st\" in *\"$want\") exit 0 ;; esac; \
                done < \"$f\"; \
            done; \
            i=$((i + 1)); \
            sleep 0.05; \
        done";
    let hex_port = format!("{port:04X}");
    drop(
        std::process::Command::new("podman")
            .args(["exec", container_name, "sh", "-c", SCRIPT, "_", &hex_port])
            .output(),
    );
}

fn exec_openurl(ctx: &SimctlContext, selector: &str, url: &str) -> SimctlOutcome {
    const MAX_ATTEMPTS: usize = 3;
    const RETRY_DELAY: Duration = Duration::from_secs(2);
    let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
        Ok(tuple) => tuple,
        Err(out) => return out,
    };
    if !is_valid_openurl_scheme(url) {
        let error = NsError::new("NSOSStatusErrorDomain", -50);
        return error.outcome_from(
            &[&format!("Simulator device failed to open {url}.")],
            error,
            &["The operation couldn’t be completed. (OSStatus error -50.)"],
        );
    }
    let rt = find_device_runtime(&runtimes, &dev);
    let Some(appctl) = appctl_darwin_path(rt) else {
        return SimctlOutcome::err(
            EXIT_UNSUPPORTED,
            format!("simctl openurl {url}: in-guest appctl bridge is unavailable"),
        );
    };
    if ContainerEngine::parse_name(&record.engine).unwrap_or(ctx.engine) == ContainerEngine::Podman
        && let Some(port) = parse_loopback_http_port(url)
    {
        wait_podman_loopback_port_ready(&record.container_name, port);
    }
    let args = ["openurl".to_owned(), url.trim().to_owned()];
    let spawn = || spawn_in_device_with_env(&record, &appctl, &args, &BTreeMap::new());
    let mut result = spawn();
    for _ in 1..MAX_ATTEMPTS {
        let Ok((code, stdout, stderr)) = &result else {
            break;
        };
        if *code == 0 || !(transient_openurl_failure(stderr) || transient_openurl_failure(stdout)) {
            break;
        }
        thread::sleep(RETRY_DELAY);
        result = spawn();
    }
    match result {
        Ok((0, _, _)) => SimctlOutcome::ok_text(String::new()),
        Ok((code, stdout, stderr)) => {
            appctl_failure_outcome(code, &format!("openurl {url}"), &stdout, &stderr)
        }
        Err(err) => SimctlOutcome::err(1, err),
    }
}

fn transient_openurl_failure(message: &str) -> bool {
    let cold_fbs = message
        .split_once("FBSOpenApplicationServiceErrorDomain Code=3")
        .is_some_and(|(_, suffix)| !suffix.starts_with(|c: char| c.is_ascii_digit()));
    cold_fbs || message.to_ascii_lowercase().contains("timed out")
}

type DeviceSessionTuple = (
    StoredDevice,
    Option<SessionRecord>,
    SessionState,
    Vec<DiscoveredRuntime>,
);

pub(crate) fn resolve_device_and_session(
    ctx: &SimctlContext,
    selector: &str,
) -> Result<DeviceSessionTuple, (i32, String)> {
    let found = find_device_and_session(ctx, selector)?;
    ensure_session_resolved(found.2)?;
    Ok(found)
}

/// Like [`resolve_device_and_session`], also while nobody can say yet whether the simulator runs, as when its
/// container engine answers too late.
fn find_device_and_session(
    ctx: &SimctlContext,
    selector: &str,
) -> Result<DeviceSessionTuple, (i32, String)> {
    let (runtimes, set) = load_inventory(&ctx.paths).map_err(|e| (1, e))?;
    if selector != "booted"
        && let Some(dev) = set
            .devices
            .iter()
            .find(|d| d.udid.eq_ignore_ascii_case(selector))
    {
        let (rec, state) = reconcile_session(&ctx.paths, &dev.udid).map_err(|e| (1, e))?;
        return Ok((dev.clone(), rec, state, runtimes));
    }

    let state = reconcile_sessions(&ctx.paths, set).map_err(|e| (1, e))?;
    let dev = resolve_device(&state.set.devices, &state.booted_flags, selector)?.clone();
    let idx = state.set.devices.iter().position(|d| d.udid == dev.udid);
    let rec = idx.and_then(|i| state.live_sessions.get(i).and_then(Option::clone));
    let sess_state = idx
        .and_then(|i| state.session_states.get(i).copied())
        .unwrap_or(SessionState::Dead);
    Ok((dev, rec, sess_state, runtimes))
}

fn ensure_session_resolved(state: SessionState) -> Result<(), (i32, String)> {
    if state == SessionState::Booting {
        let error = wrong_state("lookup", "Booting");
        return Err((error.exit_code, error.stderr));
    }
    Ok(())
}

pub(crate) fn resolve_booted_session(
    ctx: &SimctlContext,
    selector: &str,
) -> Result<(StoredDevice, SessionRecord, Vec<DiscoveredRuntime>), SimctlOutcome> {
    let (dev, maybe_rec, sess_state, runtimes) =
        resolve_device_and_session(ctx, selector).map_err(|(c, m)| SimctlOutcome::err(c, m))?;
    match (sess_state, maybe_rec) {
        (SessionState::Booted, Some(rec)) => {
            let layout = device_layout(&ctx.paths, &dev.udid);
            if let Some(warning) = crate::memory_kills::take_warning(&layout) {
                drop(std::io::stderr().write_all(warning.as_bytes()));
            }
            Ok((dev, rec, runtimes))
        }
        (SessionState::Standby, _) => Err(wrong_state("lookup", "Standby")),
        _ => Err(wrong_state("lookup", "Shutdown")),
    }
}

pub(crate) fn json_outcome<T: Serialize>(val: &T) -> SimctlOutcome {
    match serde_json::to_string_pretty(val) {
        Ok(body) => SimctlOutcome::ok_text(format!("{body}\n")),
        Err(err) => SimctlOutcome::err(1, format!("JSON serialization failed: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use crate::EXIT_USAGE;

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

    fn prepared_runtime(prep: &Path) -> DiscoveredRuntime {
        DiscoveredRuntime {
            prepared_dir: prep.to_owned(),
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
                image: "localhost/xsim-runtime:v1-dev".to_owned(),
                runtime_root: prep.join("RuntimeRoot"),
                runtime_version: "26.5".to_owned(),
                runtime_build: "23F77".to_owned(),
                simulator_arch: xsim_runtime::guest_abi::AbiGuestArch::X86_64,
                launchd_sim_sha256: None,
                ro_hash_index_sha256: None,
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
        }
    }

    #[test]
    fn a_verbose_list_tells_where_the_runtime_is() {
        let runtime = prepared_runtime(Path::new("/runtimes/ios/26.5"));
        assert_eq!(device_group(&runtime, false), "iOS 26.5");
        let verbose = device_group(&runtime, true);
        assert_eq!(verbose, "iOS 26.5 (23F77) [/runtimes/ios/26.5]");
    }

    #[test]
    fn detects_appctl_bridge_presence_in_prepared_dir() {
        let nanos = now_epoch_secs();
        let prep = PathBuf::from(format!("/tmp/xsim-exec-appctl-{nanos}"));
        let bridges = prep.join("bridges");
        assert!(fs::create_dir_all(&bridges).is_ok());
        let rt = prepared_runtime(&prep);
        assert_eq!(appctl_darwin_path(Some(&rt)), None);
        let (root, ctx, record) = selector_fixture();
        let pending = device_layout(&ctx.paths, &record.udid)
            .data_dir
            .join(crate::session::PENDING_OFFLINE_INSTALLS_REL)
            .join("id/Pending.app");
        flush_pending_offline_apps(&ctx, &record, &rt).unwrap();
        fs::create_dir_all(&pending).unwrap();
        let err = flush_pending_offline_apps(&ctx, &record, &rt).unwrap_err();
        assert!(err.contains("offline-installed apps queued"));
        assert!(pending.exists());
        fs::remove_dir_all(root).unwrap();
        assert!(fs::write(bridges.join("xsim-appctl"), b"").is_ok());
        assert_eq!(
            appctl_darwin_path(Some(&rt)),
            Some("/Volumes/SystemRoot/var/lib/xsim/prepared/bridges/xsim-appctl".to_owned())
        );
        assert_eq!(
            clipboard_darwin_path(Some(&rt)),
            appctl_darwin_path(Some(&rt))
        );
        assert!(fs::write(bridges.join("CoreSimulator-Bridge"), b"").is_ok());
        assert_eq!(
            clipboard_darwin_path(Some(&rt)),
            Some(
                "/Volumes/SystemRoot/var/lib/xsim/prepared/bridges/CoreSimulator-Bridge".to_owned()
            )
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
            stdin_bytes: None,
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
    fn openurl_requires_a_booted_device() {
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
            stdin_bytes: None,
        };
        assert!(fs::create_dir_all(&state_dir).is_ok());
        let bad = execute_simctl(
            &SimctlCommand::OpenUrl {
                device: "booted".to_owned(),
                url: "not-a-url".to_owned(),
            },
            &ctx,
        );
        // The device comes first, as on a Mac.
        assert_eq!(bad.exit_code, EXIT_INVALID_DEVICE);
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

    fn spawn_mock_serve_health(
        serve_sock: &Path,
    ) -> (
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        spawn_mock_health_response(
            serve_sock,
            r#"{"ok":true,"frames_received":5,"input_connected":true}"#,
        )
    }

    fn spawn_mock_health_response(
        serve_sock: &Path,
        body: &'static str,
    ) -> (
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = UnixListener::bind(serve_sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        assert!(listener.set_nonblocking(true).is_ok());
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut conn, _)) => {
                        let mut buf = [0_u8; 256];
                        drop(conn.read(&mut buf));
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        drop(conn.write_all(resp.as_bytes()));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (stop, handle)
    }

    fn setup_mock_standby_ctx(root: &Path, udid: &str) -> SimctlContext {
        let ctx = SimctlContext {
            paths: XsimPaths {
                apple_store: root.join("apple"),
                runtimes_dir: root.join("empty-rt"),
                state_dir: root.join("state"),
            },
            engine: ContainerEngine::Podman,
            env_vars: BTreeMap::new(),
            stdin_bytes: None,
        };
        let set = DeviceSet {
            devices: vec![StoredDevice {
                udid: udid.to_owned(),
                name: "StandbyPhone".to_owned(),
                device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e"
                    .to_owned(),
                runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
                created_at_epoch_s: 1,
                last_booted_at: None,
            }],
            ..DeviceSet::default()
        };
        assert!(crate::store::save_device_set(&ctx.paths, &set).is_ok());
        ctx
    }

    fn missing_engine(root: &Path) -> String {
        let engine = root.join("engine");
        fs::write(
            &engine,
            "#!/bin/sh\necho \"Error: no such object: $4\" >&2\nexit 1\n",
        )
        .unwrap();
        crate::test_support::make_executable(&engine).unwrap();
        engine.display().to_string()
    }

    fn selector_fixture() -> (PathBuf, SimctlContext, SessionRecord) {
        let root = PathBuf::from(format!(
            "/tmp/xsim-select-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let udid = "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE";
        let ctx = setup_mock_standby_ctx(&root, udid);
        update_device_set(&ctx.paths, |set| {
            let mut other = set.devices[0].clone();
            for id in ["second", "third"] {
                other.udid = id.to_owned();
                other.name = "Twin".to_owned();
                set.devices.push(other.clone());
            }
            Ok(())
        })
        .unwrap();
        let pid = std::process::id();
        let rec = SessionRecord {
            udid: udid.to_owned(),
            engine: missing_engine(&root),
            container_name: "mock-selector".to_owned(),
            gpud_pid: None,
            serve_pid: None,
            serve_starttime: None,
            power_pid: None,
            container_pid: Some(pid),
            container_starttime: crate::session::read_proc_starttime(pid),
            cgroup_freeze_path: None,
            standby: false,
            socket_dir: root.clone(),
            session_dir: device_layout(&ctx.paths, udid).session_dir,
        };
        crate::store::save_session_record(&ctx.paths, &rec).unwrap();
        (root, ctx, rec)
    }

    #[test]
    fn reconciliation_keeps_a_live_init_when_inspection_fails() {
        let (root, ctx, rec) = selector_fixture();
        fs::write(&rec.engine, "#!/bin/sh\necho unavailable >&2\nexit 125\n").unwrap();
        let err = reconcile_session(&ctx.paths, &rec.udid).unwrap_err();
        assert!(err.contains("unavailable"), "{err}");
        assert!(
            try_fast_boot_from_standby(&ctx, &rec.udid)
                .unwrap()
                .stderr
                .contains("unavailable")
        );
        assert_eq!(
            load_session_record(&ctx.paths, &rec.udid).unwrap(),
            Some(rec)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn home_wakeup_is_a_hint_and_drains_pending_changes() {
        let (root, _, rec) = selector_fixture();
        let dir = &rec.session_dir;
        fs::create_dir_all(dir).unwrap();
        let watch = home_watch(dir).unwrap();
        assert!(!home_changed(&watch, Duration::ZERO).unwrap());
        fs::write(dir.join("unrelated"), b"").unwrap();
        assert!(home_changed(&watch, Duration::ZERO).unwrap());
        assert!(!dir.join("home-ready").exists());
        assert!(!home_changed(&watch, Duration::ZERO).unwrap());
        fs::rename(dir.join("unrelated"), dir.join("home-ready")).unwrap();
        assert!(home_changed(&watch, Duration::ZERO).unwrap());
        wait_for_bootstatus_home(
            &rec,
            dir,
            Instant::now(),
            Duration::ZERO,
            &mut String::new(),
        )
        .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(home_watch(dir).is_none());
    }

    #[test]
    fn bootstatus_waits_for_services_registered_after_home() {
        let (root, _, rec) = selector_fixture();
        let phases = rec.session_dir.join("boot-phases.json");
        fs::create_dir_all(&rec.session_dir).unwrap();
        fs::write(rec.session_dir.join("home-ready"), b"").unwrap();
        fs::write(&phases, r#"{"phases_ms":{},"deferred_jobs":["geod"]}"#).unwrap();
        let registration = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            fs::write(
                phases.with_extension("tmp"),
                r#"{"phases_ms":{"deferred_rc":0},"deferred_jobs":["geod"]}"#,
            )
            .unwrap();
            fs::rename(phases.with_extension("tmp"), &phases).unwrap();
        });
        let (start, mut warnings) = (Instant::now(), String::new());
        wait_for_bootstatus_home(
            &rec,
            &rec.session_dir,
            start,
            Duration::from_secs(10),
            &mut warnings,
        )
        .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(200));
        assert_eq!(warnings, "");
        registration.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn late_services_warn_when_slow_or_failed_and_never_wait_without_jobs() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-late-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let phases = root.join("boot-phases.json");
        let wait = |max| {
            let (start, mut warnings) = (Instant::now(), String::new());
            wait_for_late_services(&phases, max, &mut warnings);
            (start.elapsed(), warnings)
        };
        let long = Duration::from_secs(30);
        for json in [None, Some("{"), Some("{}"), Some(r#"{"deferred_jobs":[]}"#)] {
            if let Some(json) = json {
                fs::write(&phases, json).unwrap();
            }
            let (elapsed, warnings) = wait(long);
            assert!(elapsed < Duration::from_secs(5), "{json:?}");
            assert_eq!(warnings, "", "{json:?}");
        }
        fs::write(&phases, r#"{"deferred_jobs":["geod"]}"#).unwrap();
        let (elapsed, warnings) = wait(Duration::from_millis(120));
        assert!(elapsed >= Duration::from_millis(120));
        assert!(
            warnings.contains("some services are not registered"),
            "{warnings}"
        );
        fs::write(
            &phases,
            r#"{"phases_ms":{"deferred_rc":124},"deferred_jobs":["geod"]}"#,
        )
        .unwrap();
        let (elapsed, warnings) = wait(long);
        assert!(elapsed < Duration::from_secs(5));
        assert_eq!(
            warnings,
            "xsim: warning: deferred bootstrap exited with code 124\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bootstatus_rejects_stalled_frames_and_reports_home_timeout_once() {
        let (root, mut ctx, rec) = selector_fixture();
        ctx.env_vars
            .insert("XSIM_BOOTSTATUS_TIMEOUT_SECS".into(), "1".into());
        fs::create_dir_all(&rec.session_dir).unwrap();
        fs::write(
            rec.session_dir.join("boot-phases.json"),
            r#"{"phases_ms":{"home_wait_timeout_ms":90001.25}}"#,
        )
        .unwrap();
        let (stop, server) = spawn_mock_health_response(
            &root.join("serve.sock"),
            r#"{"ok":true,"frames_received":4,"input_connected":true,"frame_black_top_pct":100}"#,
        );
        // Standalone boot still accepts this transport state without a Home marker.
        crate::session::wait_for_boot_ready(&rec, Duration::ZERO).unwrap();
        let result = exec_bootstatus(&ctx, &rec.udid, false, false);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(result.exit_code, 1);
        assert!(!result.stdout.contains("Finished"), "{}", result.stdout);
        assert_eq!(result.stderr.matches("Home UI unseen").count(), 1);
        for detail in [
            "xsim: warning: Home UI unseen after 90001.25ms (boot-phases.json)",
            "home-ready not reached within 1s",
            "frames=4",
            "home_ready_exists=false",
            "home_wait_timeout_ms=90001.25",
        ] {
            assert!(result.stderr.contains(detail), "{}", result.stderr);
        }
    }

    #[test]
    fn bootstatus_reports_both_failed_gates_with_the_full_timeout() {
        let (root, ctx, rec) = selector_fixture();
        let timeout = Duration::from_secs(180);
        let start = Instant::now().checked_sub(timeout).unwrap();
        let mut report = Report::new(&load_device_set(&ctx.paths).unwrap().devices[0], false);
        let texts = (&mut String::new(), &mut report);
        let err =
            wait_for_bootstatus_ready(&rec, &rec.session_dir, start, timeout, texts).unwrap_err();
        fs::remove_dir_all(root).unwrap();
        assert!(
            err.contains("timed out after 180s waiting for simulator readiness"),
            "{err}"
        );
        assert!(err.contains("home-ready not reached within 180s"), "{err}");
        assert!(err.contains("frames=unavailable"), "{err}");
        assert!(!err.contains("timed out after 1s"), "{err}");
    }

    #[test]
    fn bootstatus_launch_preserves_boot_budget_unless_explicitly_overridden() {
        let (root, mut ctx, _) = selector_fixture();
        for (status, boot, expected) in [
            (None, None, None), // Let standalone boot apply its 180s default.
            (None, Some("360"), Some("360")),
            (Some(""), Some("180"), Some("180")),
            (Some("bad"), None, None),
            (Some("0"), Some("180"), Some("180")),
            (Some(" 45 "), Some("360"), Some("45")),
            (Some("240"), None, Some("240")),
        ] {
            ctx.env_vars.clear();
            if let Some(value) = status {
                ctx.env_vars
                    .insert("XSIM_BOOTSTATUS_TIMEOUT_SECS".into(), value.into());
            }
            if let Some(value) = boot {
                ctx.env_vars
                    .insert("XSIM_BOOT_TIMEOUT_SECS".into(), value.into());
            }
            let launch = bootstatus_launch_context(&ctx);
            assert_eq!(
                launch
                    .env_vars
                    .get("XSIM_BOOT_TIMEOUT_SECS")
                    .map(String::as_str),
                expected
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bootstatus_home_wait_stops_on_exit_or_exhausted_budget() {
        let (root, _, rec) = selector_fixture();
        let start = Instant::now()
            .checked_sub(SESSION_LIVENESS_INTERVAL)
            .unwrap();
        let wait = |timeout| {
            wait_for_bootstatus_home(&rec, &rec.session_dir, start, timeout, &mut String::new())
                .unwrap_err()
        };
        assert!(wait(Duration::from_secs(10)).contains("exited during bootstatus"));
        let expired = wait(SESSION_LIVENESS_INTERVAL);
        assert!(expired.contains("home-ready not reached within 1s"));
        assert!(expired.contains("frames=unavailable"));
        assert!(!expired.contains("home_wait_timeout_ms"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_start_ends_when_its_graphics_program_has_ended() {
        let (root, _, mut rec) = selector_fixture();
        fs::create_dir_all(&rec.session_dir).unwrap();
        let (stop, server) = spawn_mock_health_response(
            &root.join("serve.sock"),
            r#"{"ok":true,"frames_received":0,"input_connected":false}"#,
        );
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let ended = child.id();
        child.wait().unwrap();
        let binding = rec.session_dir.join("fleet-gpud.json");
        let bind = |pid: u32| {
            let text = format!(
                r#"{{"shared":true,"registry_key":"k","scope_id":1,"control_sock":"/s","gpud_pid":{pid},"log":"/logs/k.log"}}"#
            );
            fs::write(&binding, text).unwrap();
        };
        assert_eq!(crate::session::ended_graphics_program(&rec), None);
        bind(std::process::id());
        assert_eq!(crate::session::ended_graphics_program(&rec), None);
        check_waiting_session(&rec, Duration::from_secs(10), "bootstatus").unwrap();

        bind(ended);
        let err = check_waiting_session(&rec, Duration::from_secs(10), "bootstatus").unwrap_err();
        assert!(
            err.contains("the graphics program (xsim-gpud) ended"),
            "{err}"
        );
        assert!(err.contains("/logs/k.log"), "{err}");
        let err = crate::session::wait_for_boot_ready(&rec, Duration::from_secs(5)).unwrap_err();
        assert!(
            err.contains("the graphics program (xsim-gpud) ended"),
            "{err}"
        );

        fs::remove_file(&binding).unwrap();
        rec.gpud_pid = Some(ended);
        let err = crate::session::ended_graphics_program(&rec).unwrap();
        assert!(err.contains("gpud.log"), "{err}");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bootstatus_requires_input_even_with_a_home_marker() {
        let (root, mut ctx, rec) = selector_fixture();
        ctx.env_vars
            .insert("XSIM_BOOTSTATUS_TIMEOUT_SECS".into(), "1".into());
        fs::create_dir_all(&rec.session_dir).unwrap();
        fs::write(rec.session_dir.join("home-ready"), "1").unwrap();
        let (stop, server) = spawn_mock_health_response(
            &root.join("serve.sock"),
            r#"{"ok":true,"frames_received":4,"input_connected":false}"#,
        );
        let result = exec_bootstatus(&ctx, &rec.udid, false, false);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(result.exit_code, 1);
        assert!(result.stderr.contains("1s waiting for simulator readiness"));
        assert!(!result.stdout.contains("Finished"), "{}", result.stdout);
    }

    #[test]
    fn bootstatus_reports_ready_with_migration_and_deferred_job_warnings() {
        let (root, mut ctx, rec) = selector_fixture();
        ctx.env_vars
            .insert("XSIM_BOOTSTATUS_TIMEOUT_SECS".into(), u64::MAX.to_string());
        fs::create_dir_all(&rec.session_dir).unwrap();
        fs::write(rec.session_dir.join("home-ready"), "1").unwrap();
        let (stop, server) = spawn_mock_serve_health(&root.join("serve.sock"));
        for (json, warning) in [
            ("{", ""),
            (r#"{"phases_ms":{}}"#, ""),
            (r#"{"phases_ms":{"deferred_rc":0}}"#, ""),
            (
                r#"{"phases_ms":{"live_home_ms":150000}}"#,
                "xsim: warning: confirmed live SpringBoard Home without a migration plist\n",
            ),
            (
                r#"{"phases_ms":{"deferred_rc":124}}"#,
                "xsim: warning: deferred bootstrap exited with code 124\n",
            ),
        ] {
            fs::write(rec.session_dir.join("boot-phases.json"), json).unwrap();
            let result = exec_bootstatus(&ctx, &rec.udid, false, false);
            assert_eq!(result.exit_code, 0, "{}", result.stderr);
            assert_eq!(result.stderr, warning);
            let (first, rest) = result.stdout.split_once('\n').unwrap();
            assert_eq!(
                first,
                format!("Monitoring boot status for StandbyPhone ({}).", rec.udid)
            );
            let (before, last) = rest.rsplit_once("\n[").unwrap();
            assert!(before.contains("Status=4, isTerminal=NO"), "{before}");
            assert!(last.contains("isTerminal=YES") && last.ends_with("\tFinished\n\n"));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bootstatus_timeout_prefers_status_then_boot_then_default() {
        for (status, boot, secs, warn) in [
            (None, None, 120, false),
            (None, Some(" 60 "), 60, false),
            (Some(" 25 "), Some("60"), 25, false),
            (Some(""), Some("0"), 120, false),
            (Some("0"), Some("17"), 17, true),
            (Some("-1"), Some("bad"), 120, true),
            (Some("bad"), None, 120, true),
        ] {
            let mut env = BTreeMap::new();
            if let Some(raw) = status {
                env.insert("XSIM_BOOTSTATUS_TIMEOUT_SECS".to_owned(), raw.to_owned());
            }
            if let Some(raw) = boot {
                env.insert("XSIM_BOOT_TIMEOUT_SECS".to_owned(), raw.to_owned());
            }
            let mut warnings = String::new();
            assert_eq!(
                bootstatus_timeout(&env, &mut warnings),
                Duration::from_secs(secs)
            );
            assert_eq!(
                warnings.starts_with("xsim: warning: invalid XSIM_BOOTSTATUS_TIMEOUT_SECS"),
                warn
            );
            assert_eq!(warnings.is_empty(), !warn);
            assert_eq!(warnings.ends_with('\n'), warn);
        }
    }

    #[test]
    fn locked_mutations_report_the_operation_and_state() {
        let (root, ctx, mut rec) = selector_fixture();
        let (stop, server) = spawn_mock_serve_health(&root.join("serve.sock"));
        // Use distinct devices so a concurrent fork cannot inherit a previous
        // operation's device lock and turn a Booted result into Busy.
        let erase = exec_erase(&ctx, &EraseTarget::Devices(vec![rec.udid.clone()]));
        assert_eq!(erase.exit_code, EXIT_INVALID_STATE);
        assert_eq!(erase, wrong_state("erase contents and settings", "Booted"));
        rec.udid = "second".to_owned();
        rec.session_dir = device_layout(&ctx.paths, &rec.udid).session_dir;
        crate::store::save_session_record(&ctx.paths, &rec).unwrap();
        let delete = exec_delete(&ctx, &DeleteTarget::Devices(vec![rec.udid.clone()]));
        // A running device is stopped first.
        assert_eq!(delete, SimctlOutcome::ok_text(String::new()));
        assert!(!rec.session_dir.exists());
        let third = device_layout(&ctx.paths, "third");
        fs::create_dir_all(&third.device_dir).unwrap();
        let guard = crate::template::try_device_lock(&third).unwrap().unwrap();
        let busy = exec_delete(&ctx, &DeleteTarget::Devices(vec!["third".to_owned()]));
        assert_eq!(busy.exit_code, EXIT_INVALID_STATE);
        assert_eq!(busy, wrong_state("delete device", "Busy"));
        drop(guard);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn erase_and_delete_reap_only_abandoned_tombstones() {
        let (root, ctx, _) = selector_fixture();
        let devices = ctx.paths.state_dir.join("devices");
        let orphan = devices.join(".deleted-orphan");
        let active = devices.join(".deleted-active");
        let link = devices.join(".deleted-link");
        fs::create_dir_all(orphan.join("session/data")).unwrap();
        fs::create_dir(&active).unwrap();
        std::os::unix::fs::symlink(&active, &link).unwrap();
        let guard = fs::File::open(&active).unwrap();
        guard.lock().unwrap();
        let erase = exec_erase(&ctx, &EraseTarget::Devices(vec!["second".to_owned()]));
        assert_eq!(erase.exit_code, 0, "{}", erase.stderr);
        assert!(!orphan.exists());
        assert!(active.exists());
        guard.unlock().unwrap();
        let delete = exec_delete(&ctx, &DeleteTarget::Devices(vec!["third".to_owned()]));
        assert_eq!(delete.exit_code, 0, "{}", delete.stderr);
        assert!(!active.exists());
        assert!(link.is_symlink());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn abandoned_cleanup_errors_warn_without_blocking_erase_delete_or_install()
    -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let (root, ctx, _) = selector_fixture();
        let tombstone = ctx.paths.state_dir.join("devices/.deleted-blocked");
        let staging = ctx.paths.state_dir.join("tmp/xsim-install-blocked");
        fs::create_dir_all(&tombstone)?;
        fs::create_dir_all(&staging)?;
        fs::write(staging.join("payload"), [])?;
        // Fail at lock acquisition for the tombstone and removal for staging.
        fs::set_permissions(&tombstone, fs::Permissions::from_mode(0o000))?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o500))?;
        // A privileged process can still open mode 000 directories.
        if fs::File::open(&tombstone).is_ok() {
            return fs::remove_dir_all(root);
        }
        let erase = exec_erase(&ctx, &EraseTarget::Devices(vec!["second".into()]));
        let delete = exec_delete(&ctx, &DeleteTarget::Devices(vec!["third".into()]));
        let install = crate::ipa::reap_install_staging(&ctx.paths.state_dir.join("tmp"));
        for path in [&tombstone, &staging] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        for (out, name) in [
            (erase, ".deleted-blocked"),
            (delete, ".deleted-blocked"),
            (
                SimctlOutcome::ok_text(String::new()).with_warnings(&install),
                "xsim-install-blocked",
            ),
        ] {
            assert_eq!(out.exit_code, EXIT_OK, "{out:?}");
            assert_eq!(out.stdout, "");
            assert!(
                out.stderr.starts_with("warning:") && out.stderr.contains(name),
                "{out:?}"
            );
        }
        assert!(!device_layout(&ctx.paths, "third").device_dir.exists());
        fs::remove_dir_all(root)
    }

    #[test]
    fn delete_releases_registry_before_cleaning_tombstones_and_rolls_back_failed_renames() {
        let (root, ctx, _) = selector_fixture();
        let set = load_device_set(&ctx.paths).unwrap();
        let locked = lock_selection(&ctx, set.devices.iter().skip(1), "delete device").unwrap();
        let second = device_layout(&ctx.paths, "second").device_dir;
        let third = device_layout(&ctx.paths, "third").device_dir;
        fs::write(second.join("data"), b"keep").unwrap();
        fs::remove_dir(&third).unwrap();
        assert!(detach_devices(&ctx.paths, &locked).is_err());
        assert_eq!(fs::read(second.join("data")).unwrap(), b"keep");
        assert_eq!(load_device_set(&ctx.paths).unwrap().devices.len(), 3);

        let tombstones = detach_devices(&ctx.paths, &locked[..1]).unwrap();
        assert!(!second.exists());
        assert_eq!(fs::read(tombstones[0].join("data")).unwrap(), b"keep");
        let lock = fs::File::open(ctx.paths.state_dir.join("devices/.device_set.lock")).unwrap();
        lock.try_lock().unwrap();
        assert_eq!(load_device_set(&ctx.paths).unwrap().devices.len(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_udid_reconciles_only_the_selected_session() {
        let (root, ctx, rec) = selector_fixture();
        let unrelated = device_layout(&ctx.paths, "second");
        fs::create_dir_all(&unrelated.device_dir).unwrap();
        fs::write(&unrelated.session_json, b"invalid").unwrap();
        let (stop, server) = spawn_mock_serve_health(&root.join("serve.sock"));
        let live = resolve_device_and_session(&ctx, &rec.udid.to_ascii_lowercase());
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        let (dev, active, state, _) = live.unwrap();
        assert_eq!(dev.udid, rec.udid);
        assert_eq!(active.as_ref(), Some(&rec));
        assert_eq!(state, SessionState::Booted);

        let (_, active, state, _) = resolve_device_and_session(&ctx, &rec.udid).unwrap();
        assert_eq!((active, state), (None, SessionState::Dead));
        assert!(!device_layout(&ctx.paths, &rec.udid).session_json.exists());
        assert_eq!(fs::read(&unrelated.session_json).unwrap(), b"invalid");
        let error = load_session_record(&ctx.paths, "second").unwrap_err();
        for selector in ["second", "booted", "StandbyPhone", "Twin", "unknown"] {
            assert_eq!(
                resolve_device_and_session(&ctx, selector).unwrap_err(),
                (1, error.clone())
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn list_keeps_an_unconfirmed_session_until_the_engine_reports_exit() {
        let (root, ctx, mut rec) = selector_fixture();
        let engine = root.join("engine");
        let calls = root.join("calls");
        rec.engine = engine.display().to_string();
        rec.container_pid = None;
        rec.container_starttime = None;
        rec.serve_pid = Some(std::process::id());
        rec.serve_starttime = crate::session::read_proc_starttime(std::process::id());
        crate::store::save_session_record(&ctx.paths, &rec).unwrap();
        let set_reply = |reply: &str| {
            fs::write(
                &engine,
                format!("#!/bin/sh\necho \"$1\" >> '{}'\n{reply}\n", calls.display()),
            )
            .unwrap();
            crate::test_support::make_executable(&engine).unwrap();
        };
        for reply in [
            "echo 'Error: connection failed' >&2; exit 125",
            "echo 'broken|false'",
            "echo 'Error: No such object: another' >&2; exit 1",
            "exit 0",
        ] {
            set_reply(reply);
            let out = exec_list(
                &ctx,
                (ListFilter::Devices, false),
                None,
                false,
                Some(Slashes::Escaped),
            );
            assert_eq!(out.exit_code, 0, "{}", out.stderr);
            let list: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
            assert_eq!(
                list["devices"]["com.apple.CoreSimulator.SimRuntime.iOS-26-5"][0]["state"],
                "Booting"
            );
            assert_eq!(
                exec_boot(&ctx, &rec.udid, &BootOptions::default(), false).exit_code,
                EXIT_INVALID_STATE
            );
            assert_eq!(
                load_session_record(&ctx.paths, &rec.udid).unwrap().as_ref(),
                Some(&rec)
            );
            assert!(
                fs::read_to_string(&calls)
                    .unwrap()
                    .lines()
                    .all(|cmd| cmd == "inspect")
            );
        }
        set_reply("echo 'true|false'");
        let (_, state) = reconcile_session(&ctx.paths, &rec.udid).unwrap();
        assert_eq!(state, SessionState::Booted);
        for reply in [
            "echo 'false|false'",
            "echo 'Error: No such object: mock-selector' >&2; exit 1",
            "echo 'Error: no such container' >&2; exit 125",
        ] {
            set_reply(reply);
            crate::store::save_session_record(&ctx.paths, &rec).unwrap();
            let session = reconcile_session(&ctx.paths, &rec.udid).unwrap();
            assert_eq!(session, (None, SessionState::Dead));
            assert!(!device_layout(&ctx.paths, &rec.udid).session_json.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bootstatus_waits_while_the_engine_gives_no_answer() {
        let (root, mut ctx, mut rec) = selector_fixture();
        rec.engine = root.join("no-engine").display().to_string();
        rec.container_pid = None;
        rec.container_starttime = None;
        rec.serve_pid = Some(std::process::id());
        rec.serve_starttime = crate::session::read_proc_starttime(std::process::id());
        crate::store::save_session_record(&ctx.paths, &rec).unwrap();
        let limit = ("XSIM_BOOTSTATUS_TIMEOUT_SECS".to_owned(), "1".to_owned());
        ctx.env_vars.extend([limit]);
        for boot_if_needed in [false, true] {
            let start = Instant::now();
            let out = exec_bootstatus(&ctx, &rec.udid, boot_if_needed, false);
            // It ends at the limit, and not with "Unable to lookup in current state: Booting".
            assert_eq!(out.exit_code, 1, "{}", out.stderr);
            assert!(start.elapsed() >= Duration::from_secs(1));
            assert!(
                load_session_record(&ctx.paths, &rec.udid)
                    .unwrap()
                    .is_some()
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_busy_display_server_does_not_end_the_session() {
        let (root, ctx, mut rec) = selector_fixture();
        let mut serve = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        rec.serve_pid = Some(serve.id());
        rec.serve_starttime = crate::session::read_proc_starttime(serve.id());
        crate::store::save_session_record(&ctx.paths, &rec).unwrap();
        let session_json = device_layout(&ctx.paths, &rec.udid).session_json;

        // The socket gives no usable answer, but both processes run.
        let (_, active, state, _) = resolve_device_and_session(&ctx, &rec.udid).unwrap();
        assert_eq!((active.as_ref(), state), (Some(&rec), SessionState::Booted));
        let boot = exec_boot(&ctx, &rec.udid, &BootOptions::default(), false);
        assert_eq!(boot.exit_code, EXIT_INVALID_STATE, "{}", boot.stderr);
        assert!(session_json.is_file());

        // A server that says it is shutting down is not busy.
        let sock = root.join("serve.sock");
        let (stop, server) = spawn_mock_health_response(
            &sock,
            r#"{"ok":false,"frames_received":5,"input_connected":true}"#,
        );
        assert_eq!(inspect_session_state(&rec), SessionState::Dead);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();

        // A server that crashed ends the session, even before its parent reaps it.
        serve.kill().unwrap();
        while crate::session::read_proc_starttime(serve.id()).is_some() {
            thread::yield_now();
        }
        let (_, active, state, _) = resolve_device_and_session(&ctx, &rec.udid).unwrap();
        assert_eq!((active, state), (None, SessionState::Dead));
        assert!(!session_json.exists());
        serve.wait().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_boot_ignores_invalid_unrelated_sessions() {
        let (root, ctx, rec) = selector_fixture();
        let other = device_layout(&ctx.paths, "third");
        fs::create_dir_all(&other.session_dir).unwrap();
        fs::write(other.session_json, "broken").unwrap();
        let fresh = BootOptions {
            fresh: true,
            arch: None,
        };
        let out = exec_boot(&ctx, "unknown", &fresh, false);
        assert_eq!(out.exit_code, EXIT_INVALID_DEVICE);
        let (stop, server) = spawn_mock_serve_health(&rec.socket_dir.join("serve.sock"));
        let out = exec_boot(&ctx, &rec.udid, &fresh, false);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        assert_eq!(out.exit_code, EXIT_INVALID_STATE, "{}", out.stderr);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fleet_selectors_preserve_booted_name_and_error_semantics() {
        let (root, ctx, rec) = selector_fixture();
        let (stop, server) = spawn_mock_serve_health(&root.join("serve.sock"));
        let booted = resolve_device_and_session(&ctx, "booted");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        let (dev, active, state, _) = booted.unwrap();
        assert_eq!(dev.udid, rec.udid);
        assert_eq!((active, state), (Some(rec), SessionState::Booted));
        let (named, active, state, _) = resolve_device_and_session(&ctx, "StandbyPhone").unwrap();
        assert_eq!(named, dev);
        assert_eq!((active, state), (None, SessionState::Dead));
        for (selector, message) in [
            ("booted", "No devices are booted."),
            (
                "Twin",
                "Multiple devices matched `Twin`; specify UDID instead:\n  second (iOS 26.5)\n  third (iOS 26.5)",
            ),
            ("standbyphone", "Invalid device: standbyphone"),
            ("unknown", "Invalid device: unknown"),
        ] {
            assert_eq!(
                resolve_device_and_session(&ctx, selector).unwrap_err(),
                (EXIT_INVALID_DEVICE, message.to_owned())
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn delete_and_erase_reject_ambiguous_names_and_keep_special_selectors() {
        let (root, ctx, rec) = selector_fixture();
        update_device_set(&ctx.paths, |set| {
            set.devices[2].runtime_identifier =
                "com.apple.CoreSimulator.SimRuntime.iOS-26-4".to_owned();
            Ok(())
        })
        .unwrap();
        let marker = device_layout(&ctx.paths, "second").data_dir.join("keep");
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, b"safe").unwrap();

        let del_twin = exec_delete(&ctx, &DeleteTarget::Devices(vec!["Twin".to_owned()]));
        assert_eq!(del_twin.exit_code, EXIT_INVALID_DEVICE);
        assert!(del_twin.stderr.contains("Multiple devices matched `Twin`"));
        assert!(del_twin.stderr.contains("second (iOS 26.5)"));
        assert!(del_twin.stderr.contains("third (iOS 26.4)"));
        assert!(marker.is_file());

        let erase_twin = exec_erase(&ctx, &EraseTarget::Devices(vec!["Twin".to_owned()]));
        assert_eq!(erase_twin.exit_code, EXIT_INVALID_DEVICE);
        assert!(erase_twin.stderr.contains("second (iOS 26.5)"));
        assert!(erase_twin.stderr.contains("third (iOS 26.4)"));
        assert!(marker.is_file());

        // `booted` resolves cleanly when none or one device is booted.
        let del_no_booted = exec_delete(&ctx, &DeleteTarget::Devices(vec!["booted".to_owned()]));
        assert_eq!(del_no_booted.exit_code, EXIT_INVALID_DEVICE);
        assert!(del_no_booted.stderr.contains("No devices are booted."));

        let (stop, server) = spawn_mock_serve_health(&root.join("serve.sock"));
        let erase_booted = exec_erase(&ctx, &EraseTarget::Devices(vec!["booted".to_owned()]));
        assert_eq!(
            erase_booted,
            wrong_state("erase contents and settings", "Booted")
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();

        // `delete unavailable` refuses when XSIM_RUNTIMES_DIR is missing or incomplete.
        let unavail_missing = exec_delete(&ctx, &DeleteTarget::Unavailable);
        assert_eq!(unavail_missing.exit_code, 1);
        assert!(unavail_missing.stderr.contains("delete unavailable"));
        assert_eq!(load_device_set(&ctx.paths).unwrap().devices.len(), 3);

        fs::create_dir_all(ctx.paths.runtimes_dir.join("ios/26.5/RuntimeRoot")).unwrap();
        let unavail_incomplete = exec_delete(&ctx, &DeleteTarget::Unavailable);
        assert_eq!(unavail_incomplete.exit_code, 1);
        assert!(unavail_incomplete.stderr.contains("incomplete runtime"));
        assert_eq!(load_device_set(&ctx.paths).unwrap().devices.len(), 3);

        // Once runtimes_dir is complete (with only iOS 26.5), `delete unavailable` removes only iOS 26.4.
        fs::remove_dir_all(ctx.paths.runtimes_dir.join("ios")).unwrap();
        let nested = ctx.paths.runtimes_dir.join("ios/26.5");
        fs::create_dir_all(&nested).unwrap();
        let mf = format!(
            "{{\"schema\":\"xsim-prepared-runtime-v1\",\"engine\":\"podman\",\"image\":\"img\",\"runtime_root\":\"{}\",\"runtime_version\":\"26.5\",\"runtime_build\":\"23F77\",\"coresim\":{{\"coresim_root\":\"{}\",\"device_type_name\":\"iPhone 17e\"}},\"catalog\":{{\"catalog_sha256\":\"a\",\"entitlements_sha256\":\"b\"}},\"overlay\":{{\"overlay_dir\":\"{}\"}}}}",
            root.join("rr").display(),
            root.join("cs").display(),
            root.join("ovl").display()
        );
        fs::write(nested.join("prepared-manifest.json"), mf).unwrap();
        let unavail_ok = exec_delete(&ctx, &DeleteTarget::Unavailable);
        assert_eq!(unavail_ok.exit_code, EXIT_OK, "{}", unavail_ok.stderr);
        let remaining: Vec<String> = load_device_set(&ctx.paths)
            .unwrap()
            .devices
            .into_iter()
            .map(|d| d.udid)
            .collect();
        assert_eq!(remaining, vec![rec.udid, "second".to_owned()]);

        // Unique UDID erase/delete and `delete all` succeed cleanly.
        assert_eq!(
            exec_erase(&ctx, &EraseTarget::Devices(vec!["second".to_owned()])).exit_code,
            EXIT_OK
        );
        assert_eq!(exec_delete(&ctx, &DeleteTarget::All).exit_code, EXIT_OK);
        assert_eq!(load_device_set(&ctx.paths).unwrap().devices, []);
        fs::remove_dir_all(root).unwrap();
    }

    fn list(ctx: &SimctlContext, args: &[&str]) -> String {
        let args = [&["list"], args].concat();
        let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
        let listed = execute_simctl(&crate::parse_simctl_args(&args).unwrap(), ctx);
        assert_eq!(listed.exit_code, EXIT_OK);
        listed.stdout
    }

    #[test]
    fn a_search_finds_names_identifiers_and_states_in_any_case() {
        let (root, ctx, _) = selector_fixture();
        let found = list(&ctx, &["devices", "tWIN"]);
        let header = "== Devices ==\n-- com.apple.CoreSimulator.SimRuntime.iOS-26-5 --\n";
        assert_eq!(found.lines().count(), 4, "{found}");
        assert!(found.starts_with(header) && !found.contains("StandbyPhone"));
        assert_eq!(list(&ctx, &["devices", "(SECOND)"]).lines().count(), 3);
        assert_eq!(list(&ctx, &["devices", "nothing"]), header);
        let booted: serde_json::Value =
            serde_json::from_str(&list(&ctx, &["-j", "devices", "booted"])).unwrap();
        let group = &booted["devices"]["com.apple.CoreSimulator.SimRuntime.iOS-26-5"];
        assert_eq!(
            group,
            &serde_json::json!([]),
            "a runtime stays without a match"
        );
        assert_eq!(list(&ctx, &["devices", "shutdown"]).lines().count(), 5);
        fs::remove_dir_all(root).unwrap();
    }

    fn assert_device_list_state(ctx: &SimctlContext, expected_state: &str) {
        let listed = execute_simctl(
            &SimctlCommand::List {
                filter: ListFilter::Devices,
                search: None,
                available_only: false,
                json: Some(Slashes::Escaped),
                verbose: false,
            },
            ctx,
        );
        assert_eq!(listed.exit_code, EXIT_OK);
        assert!(
            listed
                .stdout
                .contains(&format!(r#""state" : "{expected_state}""#))
        );
    }

    #[test]
    fn a_simulator_starts_only_with_its_own_processor_type() {
        for fine in [None, Some("x86_64")] {
            assert!(refuse_boot_arch(fine, "x86_64").is_none());
        }
        for other in ["arm64", "frobnicate", ""] {
            let refused = refuse_boot_arch(Some(other), "x86_64").unwrap();
            assert_eq!(refused.exit_code, 22);
            assert_eq!(
                refused.stderr,
                format!(
                    "An error was encountered processing the command (domain=NSPOSIXErrorDomain, code=22):\n\
                     Requested architecture ({other}) is not one of the devices supported architectures: (x86_64)\n\
                     Invalid argument\n"
                )
            );
        }
    }

    #[test]
    fn standby_requires_booted_device_and_reports_standby_state_errors() {
        let nanos = crate::session::read_proc_starttime(std::process::id()).unwrap_or(1);
        let root = PathBuf::from(format!(
            "/tmp/xsim-exec-standby-{nanos}-{}",
            std::process::id()
        ));
        let sock_dir = root.join("sock");
        assert!(fs::create_dir_all(&sock_dir).is_ok());
        let udid = generate_uuid_v4_upper().unwrap();
        let ctx = setup_mock_standby_ctx(&root, &udid);

        let shut_sb = execute_simctl(
            &SimctlCommand::Standby {
                device: udid.clone(),
            },
            &ctx,
        );
        assert_eq!(shut_sb.exit_code, EXIT_INVALID_STATE);
        assert!(shut_sb.stderr.contains("Shutdown"));

        let freeze_file = root.join("cgroup.freeze");
        assert!(fs::write(&freeze_file, "1\n").is_ok());
        let (srv_stop, srv_thread) = spawn_mock_serve_health(&sock_dir.join("serve.sock"));
        let rec = SessionRecord {
            udid: udid.clone(),
            engine: "podman".to_owned(),
            container_name: "xsim-mock-standby".to_owned(),
            gpud_pid: None,
            serve_pid: None,
            serve_starttime: None,
            power_pid: None,
            container_pid: Some(std::process::id()),
            container_starttime: Some(nanos),
            cgroup_freeze_path: Some(freeze_file),
            standby: true,
            socket_dir: sock_dir,
            session_dir: device_layout(&ctx.paths, &udid).session_dir,
        };
        assert!(crate::store::save_session_record(&ctx.paths, &rec).is_ok());

        assert_device_list_state(&ctx, "Standby");
        for cmd in [
            SimctlCommand::Standby {
                device: udid.clone(),
            },
            SimctlCommand::Spawn {
                device: udid.clone(),
                binary: "/usr/bin/true".to_owned(),
                args: Vec::new(),
                options: crate::SpawnOptions::default(),
            },
        ] {
            let err_out = execute_simctl(&cmd, &ctx);
            assert_eq!(err_out.exit_code, EXIT_INVALID_STATE);
            let text = err_out.stderr;
            assert!(text.contains("Standby") || text.contains("not booted"));
        }

        let resumed = execute_simctl(
            &SimctlCommand::Boot {
                device: udid,
                options: BootOptions::default(),
            },
            &ctx,
        );
        assert_eq!(resumed.exit_code, EXIT_OK, "{}", resumed.stderr);
        assert_device_list_state(&ctx, "Booted");

        srv_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        srv_thread.join().unwrap();
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn wave3_log_show_and_validation_work_without_booted_session() {
        let nanos = now_epoch_secs();
        let root = PathBuf::from(format!("/tmp/xsim-exec-wave3-{nanos}"));
        let udid = "22222222-2222-2222-2222-222222222222";
        let ctx = setup_mock_standby_ctx(&root, udid);
        let layout = device_layout(&ctx.paths, udid);
        fs::create_dir_all(&layout.host_logs_dir).unwrap();
        fs::write(
            layout.host_logs_dir.join("gpud.log"),
            "gpud ready\nSpringBoard frame=12\nother line\n",
        )
        .unwrap();

        let shown = execute_simctl(
            &SimctlCommand::Log {
                device: udid.to_owned(),
                action: crate::LogAction::Show {
                    predicate: Some("process == \"SpringBoard\"".to_owned()),
                    last: Some("10".to_owned()),
                    style: None,
                },
            },
            &ctx,
        );
        assert_eq!(shown.exit_code, EXIT_OK);
        assert!(shown.stdout.contains("SpringBoard frame=12"));
        assert!(!shown.stdout.contains("other line"));

        let bad_push = execute_simctl(
            &SimctlCommand::Push {
                device: udid.to_owned(),
                bundle_id: Some("dev.test.App".to_owned()),
                payload_path: PathBuf::from("-"),
            },
            &SimctlContext {
                stdin_bytes: Some(b"{not-json".to_vec()),
                ..ctx.clone()
            },
        );
        assert_eq!(bad_push.exit_code, 0, "a Mac says 0 too");
        assert!(bad_push.stderr.contains("code=3840"), "{}", bad_push.stderr);

        let bad_pbcopy = execute_simctl(
            &SimctlCommand::PbCopy {
                device: udid.to_owned(),
            },
            &SimctlContext {
                stdin_bytes: Some(vec![0xFF, 0xFE]),
                ..ctx.clone()
            },
        );
        assert_eq!(bad_pbcopy.exit_code, EXIT_USAGE);

        let ui_err = execute_simctl(
            &SimctlCommand::Ui {
                device: udid.to_owned(),
                action: crate::UiAction::Shake,
            },
            &ctx,
        );
        assert_eq!(ui_err.exit_code, EXIT_INVALID_STATE);
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    fn setup_template_exec_ctx(root: &Path) -> SimctlContext {
        let prep = root.join("runtimes/prepared-ios26.5");
        assert!(fs::create_dir_all(&prep).is_ok());
        let manifest_json = format!(
            concat!(
                "{{\"schema\":\"xsim-prepared-runtime-v1\",\"engine\":\"docker\",",
                "\"image\":\"localhost/xsim-runtime:v1-dev\",\"runtime_root\":\"{}\",",
                "\"runtime_version\":\"26.5\",\"runtime_build\":\"23F77\",",
                "\"coresim\":{{\"coresim_root\":\"{}\",\"device_type_name\":\"iPhone 17e\"}},",
                "\"catalog\":{{\"catalog_sha256\":\"aa\",\"entitlements_sha256\":\"bb\"}},",
                "\"overlay\":{{\"overlay_dir\":\"{}\"}}}}"
            ),
            prep.join("RuntimeRoot").display(),
            root.join("apple").display(),
            prep.join("overlay").display()
        );
        assert!(fs::write(prep.join("prepared-manifest.json"), manifest_json).is_ok());
        SimctlContext {
            paths: XsimPaths {
                apple_store: root.join("apple"),
                runtimes_dir: root.join("runtimes"),
                state_dir: root.join("state"),
            },
            engine: ContainerEngine::Docker,
            env_vars: BTreeMap::new(),
            stdin_bytes: None,
        }
    }

    fn create_migrated_device(ctx: &SimctlContext) -> String {
        let src = execute_simctl(
            &SimctlCommand::Create {
                name: "Src".to_owned(),
                device_type: "iPhone 17e".to_owned(),
                runtime: None,
                no_template: true,
                locale: None,
            },
            ctx,
        );
        assert_eq!(src.exit_code, EXIT_OK, "{}", src.stderr);
        let src_data = device_layout(&ctx.paths, src.stdout.trim()).data_dir;
        assert!(fs::create_dir_all(src_data.join("Library/Preferences")).is_ok());
        assert!(
            fs::write(
                src_data.join("Library/Preferences/com.apple.migration.plist"),
                b"m"
            )
            .is_ok()
        );
        src.stdout.trim().to_owned()
    }

    fn capture_sample_template(ctx: &SimctlContext) {
        let cap = execute_simctl(
            &SimctlCommand::Template {
                action: TemplateAction::Capture {
                    device: create_migrated_device(ctx),
                },
            },
            ctx,
        );
        assert_eq!(cap.exit_code, EXIT_OK, "{}", cap.stderr);
    }

    #[test]
    fn first_boot_can_use_template_published_after_create() -> Result<(), String> {
        let root = PathBuf::from(format!("/tmp/xsim-late-{}", generate_uuid_v4_upper()?));
        let ctx = setup_template_exec_ctx(&root);
        let runtimes = discover_prepared_runtimes(&ctx.paths.runtimes_dir)?;
        let rt = runtimes.first().ok_or("test runtime missing")?;
        let mut cases = Vec::new();
        for (name, opt_out, locale) in [
            ("eligible", false, None),
            ("disabled", true, None),
            ("customized", false, Some("fr-CA")),
        ] {
            let out = exec_create(&ctx, name, "iPhone 17e", None, opt_out, locale);
            assert_eq!(out.exit_code, EXIT_OK);
            cases.push((
                device_layout(&ctx.paths, out.stdout.trim()),
                name == "eligible",
            ));
        }
        capture_sample_template(&ctx);
        for (layout, expected) in cases {
            crate::template::seed_first_boot(&ctx.paths, rt, ctx.engine, &layout, &ctx.env_vars)?;
            assert_eq!(
                layout
                    .data_dir
                    .join(crate::template::MIGRATION_PLIST)
                    .exists(),
                expected
            );
            assert!(!layout.data_dir.with_file_name("seed-pending").exists());
        }
        fs::remove_dir_all(root).map_err(|e| e.to_string())
    }

    #[test]
    fn golden_template_auto_clones_and_respects_opt_outs() {
        let nanos = crate::session::read_proc_starttime(std::process::id()).unwrap_or(1);
        let root = PathBuf::from(format!("/tmp/xsim-exec-tpl-{nanos}-{}", std::process::id()));
        let ctx = setup_template_exec_ctx(&root);
        capture_sample_template(&ctx);

        let listed = execute_simctl(
            &SimctlCommand::Template {
                action: TemplateAction::List { json: true },
            },
            &ctx,
        );
        assert_eq!(listed.exit_code, EXIT_OK);
        assert!(listed.stdout.contains("SimRuntime.iOS-26-5"));
        assert!(listed.stdout.contains("SimDeviceType.iPhone-17e"));

        for (name, no_template, env_off, engine, expect_cloned) in [
            ("AutoClone", false, None, ContainerEngine::Docker, true),
            ("NoFlag", true, None, ContainerEngine::Docker, false),
            ("EnvOff", false, Some("1"), ContainerEngine::Docker, false),
            ("On", false, Some("ON"), ContainerEngine::Docker, false),
            ("Other", false, None, ContainerEngine::Podman, false),
        ] {
            let mut run_ctx = ctx.clone();
            run_ctx.engine = engine;
            if let Some(value) = env_off {
                run_ctx
                    .env_vars
                    .insert("XSIM_DISABLE_GOLDEN_TEMPLATE".to_owned(), value.to_owned());
            }
            let out = execute_simctl(
                &SimctlCommand::Create {
                    name: name.to_owned(),
                    device_type: "iPhone 17e".to_owned(),
                    runtime: None,
                    no_template,
                    locale: Some("fr-CA".to_owned()),
                },
                &run_ctx,
            );
            assert_eq!(out.exit_code, EXIT_OK);
            let plist = device_layout(&ctx.paths, out.stdout.trim())
                .data_dir
                .join("Library/Preferences/com.apple.migration.plist");
            assert_eq!(plist.is_file(), expect_cloned);
            let prefs = plist.with_file_name(".GlobalPreferences.plist");
            let dict = plist::Value::from_file(prefs).unwrap();
            assert_eq!(
                dict.as_dictionary().unwrap()["AppleLocale"].as_string(),
                Some("fr_CA")
            );
        }

        let del = execute_simctl(
            &SimctlCommand::Template {
                action: TemplateAction::Delete {
                    target: "all".to_owned(),
                },
            },
            &ctx,
        );
        assert_eq!(del.exit_code, EXIT_OK);
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    fn migrated_session(ctx: &SimctlContext, root: &Path) -> SessionRecord {
        let udid = create_migrated_device(ctx);
        let layout = device_layout(&ctx.paths, &udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::write(layout.session_dir.join("home-ready"), b"").unwrap();
        fs::write(
            layout.session_dir.join("boot-phases.json"),
            r#"{"deferred_jobs":[]}"#,
        )
        .unwrap();
        let sock_dir = root.join("sock");
        fs::create_dir_all(&sock_dir).unwrap();
        let pid = std::process::id();
        SessionRecord {
            udid,
            // Exercise shutdown's best-effort stop/remove without calling an OCI engine.
            engine: missing_engine(root),
            container_name: "mock-shutdown".to_owned(),
            gpud_pid: None,
            serve_pid: None,
            serve_starttime: None,
            power_pid: None,
            container_pid: Some(pid),
            container_starttime: crate::session::read_proc_starttime(pid),
            cgroup_freeze_path: None,
            standby: false,
            socket_dir: sock_dir,
            session_dir: layout.session_dir,
        }
    }

    fn shutdown_migrated_device(ctx: &SimctlContext, root: &Path) -> SimctlOutcome {
        let record = migrated_session(ctx, root);
        let udid = record.udid.clone();
        let layout = device_layout(&ctx.paths, &udid);
        let sock_dir = &record.socket_dir;
        crate::store::save_session_record(&ctx.paths, &record).unwrap();
        let (stop, server) = spawn_mock_serve_health(&sock_dir.join("serve.sock"));
        let out = execute_simctl(
            &SimctlCommand::Shutdown {
                devices: vec![udid],
                standby: false,
            },
            ctx,
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        assert!(!layout.session_json.exists());
        assert_eq!(out.exit_code, EXIT_OK, "{}", out.stderr);
        assert_eq!(out.stdout, "");
        out
    }

    fn check_contended_capture(ctx: &SimctlContext, dev: &StoredDevice, invalidate: impl FnOnce()) {
        let templates = crate::template::templates_root(&ctx.paths);
        let key = crate::template::template_key_for_engine(
            &dev.runtime_identifier,
            &dev.device_type_identifier,
            ctx.engine,
        );
        fs::create_dir_all(&templates).unwrap();
        let lock = templates.join(format!(".{key}.lock"));
        let guard = fs::File::create(&lock).unwrap();
        guard.lock().unwrap();
        let capture = || {
            crate::template::maybe_auto_capture_template(
                &ctx.paths,
                ctx.engine,
                dev,
                None,
                &ctx.env_vars,
            )
        };
        // A concurrent publisher must not stall shutdown.
        assert_eq!(capture(), Ok(None));
        invalidate();
        guard.unlock().unwrap();
        assert_eq!(capture(), Ok(None));
        assert!(!templates.join(key).exists());
    }

    #[test]
    fn auto_capture_skips_contention_and_ineligible_devices() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-reboot-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let ctx = setup_template_exec_ctx(&root);
        let mut record = migrated_session(&ctx, &root);
        let set = load_device_set(&ctx.paths).unwrap();
        let dev = set.devices.first().unwrap();
        let layout = device_layout(&ctx.paths, &dev.udid);
        let freeze = root.join("cgroup.freeze");
        record.cgroup_freeze_path = Some(freeze.clone());
        let (stop, server) = spawn_mock_serve_health(&record.socket_dir.join("serve.sock"));
        for standby in [false, true] {
            record.standby = standby;
            fs::write(&freeze, if standby { "1" } else { "0" }).unwrap();
            check_contended_capture(&ctx, dev, || {
                crate::store::save_session_record(&ctx.paths, &record).unwrap();
            });
            fs::remove_file(&layout.session_json).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();

        for path in [
            layout.data_dir.join(crate::template::MIGRATION_PLIST),
            layout.session_dir.join("home-ready"),
            layout.session_dir.join("boot-phases.json"),
        ] {
            let contents = fs::read(&path).unwrap();
            check_contended_capture(&ctx, dev, || fs::remove_file(&path).unwrap());
            fs::write(path, contents).unwrap();
        }
        check_contended_capture(&ctx, dev, || {
            fs::create_dir_all(
                layout
                    .data_dir
                    .join("Containers/Bundle/Application/installed"),
            )
            .unwrap();
        });
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prepare_only_after_shutdown_skips_busy_or_restarted_devices() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-idle-icons-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let ctx = setup_template_exec_ctx(&root);
        let record = migrated_session(&ctx, &root);
        let layout = device_layout(&ctx.paths, &record.udid);
        let mut calls = 0;
        let mut prepare = |data: &Path| {
            assert_eq!(data, layout.data_dir);
            assert!(crate::template::try_device_lock(&layout).unwrap().is_none());
            calls += 1;
        };
        let busy = crate::template::try_device_lock(&layout).unwrap().unwrap();
        with_stopped_device(&layout, &mut prepare);
        drop(busy);
        fs::write(&layout.session_json, b"new session").unwrap();
        with_stopped_device(&layout, &mut prepare);
        fs::remove_file(&layout.session_json).unwrap();
        with_stopped_device(&layout, &mut prepare);
        assert_eq!(calls, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shutdown_auto_captures_and_keeps_capture_errors_on_stderr() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-shutdown-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let ctx = setup_template_exec_ctx(&root);
        let templates = crate::template::templates_root(&ctx.paths);
        fs::create_dir_all(&ctx.paths.state_dir).unwrap();
        fs::write(&templates, b"blocked").unwrap();
        let failed = shutdown_migrated_device(&ctx, &root);
        assert!(
            failed
                .stderr
                .starts_with("warning: golden template capture failed:")
        );
        fs::remove_file(templates).unwrap();
        let captured = shutdown_migrated_device(&ctx, &root);
        assert_eq!(captured.stderr, "");
        let entries = crate::template::list_templates(&ctx.paths).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries.first().unwrap().engine.as_deref(), Some("docker"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shutdown_all_succeeds_for_zero_and_multiple_booted_devices() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-shutdown-all-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let ctx = setup_template_exec_ctx(&root);
        let empty = execute_simctl(
            &SimctlCommand::Shutdown {
                devices: vec!["all".to_owned()],
                standby: false,
            },
            &ctx,
        );
        assert_eq!(empty.exit_code, EXIT_OK, "{}", empty.stderr);
        assert_eq!(empty.stdout, "");

        let mut servers = Vec::new();
        let mut udids = Vec::new();
        for idx in 0..2 {
            let udid = create_migrated_device(&ctx);
            let layout = device_layout(&ctx.paths, &udid);
            fs::create_dir_all(&layout.session_dir).unwrap();
            let sock_dir = root.join(format!("sock-{idx}"));
            fs::create_dir_all(&sock_dir).unwrap();
            let pid = std::process::id();
            let record = SessionRecord {
                udid: udid.clone(),
                engine: missing_engine(&root),
                container_name: format!("mock-all-{idx}"),
                gpud_pid: None,
                serve_pid: None,
                serve_starttime: None,
                power_pid: None,
                container_pid: Some(pid),
                container_starttime: crate::session::read_proc_starttime(pid),
                cgroup_freeze_path: None,
                standby: false,
                socket_dir: sock_dir.clone(),
                session_dir: layout.session_dir,
            };
            crate::store::save_session_record(&ctx.paths, &record).unwrap();
            servers.push(spawn_mock_serve_health(&sock_dir.join("serve.sock")));
            udids.push(udid);
        }

        let all = execute_simctl(
            &SimctlCommand::Shutdown {
                devices: vec!["all".to_owned()],
                standby: false,
            },
            &ctx,
        );
        for (stop, server) in servers {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            server.join().unwrap();
        }
        assert_eq!(all.exit_code, EXIT_OK, "{}", all.stderr);
        for udid in udids {
            assert!(!device_layout(&ctx.paths, &udid).session_json.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prewarm_capture_rejects_partial_freeze_thaw_and_replaced_sessions() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-capture-guards-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let ctx = setup_template_exec_ctx(&root);
        let mut record = migrated_session(&ctx, &root);
        record.engine = ctx.engine.as_str().to_owned();
        record.standby = true;
        let freeze = root.join("cgroup.freeze");
        fs::write(&freeze, "1").unwrap();
        record.cgroup_freeze_path = Some(freeze);
        let (runtimes, set) = load_inventory(&ctx.paths).unwrap();
        let dev = set.devices.first().unwrap();
        let rt = find_device_runtime(&runtimes, dev).unwrap();
        let capture = || {
            crate::template::auto_capture(
                &ctx.paths,
                ctx.engine,
                dev,
                Some(rt),
                &ctx.env_vars,
                Some(&record),
            )
        };
        crate::store::save_session_record(&ctx.paths, &record).unwrap();
        let events = root.join("cgroup.events");
        fs::write(&events, "frozen 0").unwrap();
        assert_eq!(capture(), Ok(None));
        fs::write(&events, "frozen 1").unwrap();
        let thaw = fs::File::open(&record.session_dir).unwrap();
        thaw.lock_shared().unwrap();
        assert_eq!(capture(), Ok(None));
        drop(thaw);
        let replacement = SessionRecord {
            standby: false,
            ..record.clone()
        };
        crate::store::save_session_record(&ctx.paths, &replacement).unwrap();
        assert_eq!(capture(), Ok(None));
        assert_eq!(
            crate::template::list_templates(&ctx.paths).unwrap().len(),
            0
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prewarm_captures_only_a_settled_frozen_first_boot() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-prewarm-capture-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let ctx = setup_template_exec_ctx(&root);
        let mut record = migrated_session(&ctx, &root);
        record.engine = ctx.engine.as_str().to_owned();
        let freeze = root.join("cgroup.freeze");
        fs::write(&freeze, "0").unwrap();
        fs::write(root.join("cgroup.events"), "frozen 1").unwrap();
        record.cgroup_freeze_path = Some(freeze);
        let (runtimes, set) = load_inventory(&ctx.paths).unwrap();
        let dev = set.devices.first().unwrap();
        let rt = find_device_runtime(&runtimes, dev).unwrap();
        let (stop, server) = spawn_mock_serve_health(&record.socket_dir.join("serve.sock"));
        let templates = || crate::template::list_templates(&ctx.paths).unwrap();
        for fresh in [false, true, true] {
            let out = finish_prewarm(&ctx, &record, 1, fresh.then_some((dev, rt)));
            assert_eq!(out.exit_code, EXIT_OK, "{}", out.stderr);
            assert_eq!(out.stderr, "");
            assert_eq!(templates().len(), usize::from(fresh));
            assert!(
                load_session_record(&ctx.paths, &dev.udid)
                    .unwrap()
                    .unwrap()
                    .standby
            );
        }
        let entry = templates().pop().unwrap();
        assert_eq!(entry.engine.as_deref(), Some("docker"));
        assert_eq!(entry.source_udid, dev.udid);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prewarm_standby_failure_removes_the_new_session() {
        let (root, ctx, mut rec) = selector_fixture();
        rec.cgroup_freeze_path = Some(root.join("missing/cgroup.freeze"));
        rec.socket_dir = root.join("sock");
        fs::create_dir_all(&rec.socket_dir).unwrap();
        fs::create_dir_all(&rec.session_dir).unwrap();
        fs::write(rec.session_dir.join("home-ready"), "1").unwrap();
        fs::write(
            rec.session_dir.join("boot-phases.json"),
            r#"{"deferred_jobs":[]}"#,
        )
        .unwrap();
        crate::store::save_session_record(&ctx.paths, &rec).unwrap();
        let (stop, server) = spawn_mock_serve_health(&rec.socket_dir.join("serve.sock"));
        let result = finish_prewarm(&ctx, &rec, 1, None);
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        server.join().unwrap();
        assert_eq!(result.exit_code, 1);
        assert!(result.stderr.contains("pause"), "{}", result.stderr);
        assert!(
            load_session_record(&ctx.paths, &rec.udid)
                .unwrap()
                .is_none()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prewarm_accepts_standby_and_rejects_booted() {
        let nanos = crate::session::read_proc_starttime(std::process::id()).unwrap_or(1);
        let root = PathBuf::from(format!(
            "/tmp/xsim-exec-prewarm-{nanos}-{}",
            std::process::id()
        ));
        let sock_dir = root.join("sock");
        assert!(fs::create_dir_all(&sock_dir).is_ok());
        let udid = generate_uuid_v4_upper().unwrap();
        let ctx = setup_mock_standby_ctx(&root, &udid);
        let freeze_file = root.join("cgroup.freeze");
        assert!(fs::write(&freeze_file, "1\n").is_ok());
        let (srv_stop, srv_thread) = spawn_mock_serve_health(&sock_dir.join("serve.sock"));
        let rec = SessionRecord {
            udid: udid.clone(),
            engine: "podman".to_owned(),
            container_name: "xsim-mock-prewarm".to_owned(),
            gpud_pid: None,
            serve_pid: None,
            serve_starttime: None,
            power_pid: None,
            container_pid: Some(std::process::id()),
            container_starttime: Some(nanos),
            cgroup_freeze_path: Some(freeze_file.clone()),
            standby: true,
            socket_dir: sock_dir,
            session_dir: device_layout(&ctx.paths, &udid).session_dir,
        };
        assert!(crate::store::save_session_record(&ctx.paths, &rec).is_ok());

        let sb = execute_simctl(
            &SimctlCommand::Prewarm {
                device: udid.clone(),
            },
            &ctx,
        );
        assert_eq!(sb.exit_code, EXIT_OK, "{}", sb.stderr);

        assert!(fs::write(&freeze_file, "0\n").is_ok());
        let booted = execute_simctl(&SimctlCommand::Prewarm { device: udid }, &ctx);
        assert_eq!(booted.exit_code, EXIT_INVALID_STATE);

        srv_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(srv_thread.join());
        assert!(fs::remove_dir_all(&root).is_ok());
    }
}

#[cfg(test)]
mod prewarm_settle_tests {
    use super::*;

    #[test]
    fn prewarm_timeout_tracks_migration_and_positive_overrides() {
        let data = PathBuf::from(format!(
            "/tmp/xsim-settle-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let plist = data.join("Library/Preferences/com.apple.migration.plist");
        let timeout = |value: &str| {
            let env = BTreeMap::from([("XSIM_PREWARM_SETTLE_SECS".to_owned(), value.to_owned())]);
            prewarm_settle_secs(&data, &env)
        };
        assert_eq!(default_prewarm_settle_secs(&data), 180);
        assert_eq!(timeout(" 150 "), 150);
        assert_eq!(timeout("0"), 180);
        fs::create_dir_all(&plist).unwrap();
        assert_eq!(default_prewarm_settle_secs(&data), 180);
        fs::remove_dir(&plist).unwrap();
        fs::write(&plist, b"migrated").unwrap();
        assert_eq!(default_prewarm_settle_secs(&data), 60);
        assert_eq!(timeout("5"), 5);
        assert_eq!(timeout("-1"), 60);
        assert_eq!(timeout("invalid"), 60);
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn wait_for_prewarm_settle_honors_pre_boot_budget_when_migration_plist_appears() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-prewarm-budget-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let paths = XsimPaths {
            state_dir: root.join("state"),
            runtimes_dir: root.join("runtimes"),
            apple_store: root.join("store"),
        };
        let udid = "PREWARM-BUDGET-1";
        let layout = device_layout(&paths, udid);
        let pre_boot_secs = prewarm_settle_secs(&layout.data_dir, &BTreeMap::new());
        assert_eq!(pre_boot_secs, PREWARM_FRESH_SECS);

        fs::create_dir_all(layout.data_dir.join("Library/Preferences")).unwrap();
        fs::write(
            layout.data_dir.join(crate::template::MIGRATION_PLIST),
            b"early",
        )
        .unwrap();
        fs::create_dir_all(&layout.session_dir).unwrap();
        assert_eq!(
            prewarm_settle_secs(&layout.data_dir, &BTreeMap::new()),
            PREWARM_MIGRATED_SECS
        );

        let record: SessionRecord = serde_json::from_value(serde_json::json!({
            "udid": udid,
            "engine": "mock",
            "container_name": "xsim-mock-budget",
            "session_dir": layout.session_dir,
            "socket_dir": root.join("sock")
        }))
        .unwrap();
        let err = wait_for_prewarm_settle(&paths, &record, 0).unwrap_err();
        assert!(err.contains("timed out after 0s"), "{err}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn deferred_status_requires_a_result_or_an_empty_job_list() {
        use DeferredJobsStatus::{Failed, Pending, Settled};
        for (json, expected) in [
            (r#"{"phases_ms":{"deferred_rc":0}}"#, Settled),
            (r#"{"deferred_jobs":[]}"#, Settled),
            (
                r#"{"phases_ms":{"chronod_rc":9,"deferred_rc":0}}"#,
                Failed(9),
            ),
            (r#"{"phases_ms":{"deferred_rc":1}}"#, Failed(1)),
            (
                r#"{"phases_ms":{"deferred_rc":-9},"deferred_jobs":[]}"#,
                Failed(-9),
            ),
            (r#"{"deferred_jobs":["a"]}"#, Pending),
            (r#"{"phases_ms":{"deferred_jobs_ms":50}}"#, Pending),
            (r#"{"phases_ms":{"deferred_rc":"0"}}"#, Pending),
            (r#"{"message":"deferred_rc"}"#, Pending),
            (r#"{"deferred_rc":0}"#, Pending),
            (r#"{"deferred_jobs":"[]"}"#, Pending),
            (r#"{"phases_ms":{"deferred_rc":0}"#, Pending),
            ("{}", Pending),
        ] {
            assert_eq!(deferred_jobs_status(json), expected, "{json}");
        }
    }

    #[test]
    fn deferred_wait_reports_failure_timeout_and_dead_session() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-deferred-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        fs::create_dir(&root).unwrap();
        let phases = root.join("boot-phases.json");
        let record: SessionRecord = serde_json::from_value(serde_json::json!({
            "udid": "test", "engine": "mock", "container_name": "test",
            "session_dir": root, "socket_dir": root
        }))
        .unwrap();
        let wait = |timeout| wait_for_deferred_jobs(&phases, &record, timeout).unwrap_err();
        fs::write(&phases, r#"{"phases_ms":{"deferred_rc":7}}"#).unwrap();
        assert!(wait(Duration::from_secs(1)).contains("rc=7"));
        fs::write(&phases, r#"{"deferred_jobs":["pending"]}"#).unwrap();
        assert!(wait(Duration::ZERO).contains("timed out"));
        assert!(wait(Duration::from_secs(2)).contains("exited"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn collect_simctl_child_env_preserves_prefixed_keys_only() {
        let env = BTreeMap::from([
            ("HOME".to_owned(), "/tmp/home".to_owned()),
            (
                "SIMCTL_CHILD_XCTestSessionIdentifier".to_owned(),
                "UUID-1".to_owned(),
            ),
            (
                "SIMCTL_CHILD_DYLD_INSERT_LIBRARIES".to_owned(),
                "/tmp/lib.dylib".to_owned(),
            ),
        ]);
        let collected = collect_simctl_child_env(&env);
        assert_eq!(collected.len(), 2);
        assert_eq!(
            collected.get("SIMCTL_CHILD_XCTestSessionIdentifier"),
            Some(&"UUID-1".to_owned())
        );
        assert_eq!(
            collected.get("SIMCTL_CHILD_DYLD_INSERT_LIBRARIES"),
            Some(&"/tmp/lib.dylib".to_owned())
        );
    }

    #[test]
    fn final_check_is_bounded_when_nothing_is_ready() {
        let sock = PathBuf::from(format!(
            "/tmp/xsim-stalled-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let start = Instant::now();
        bounded_prewarm_final_check(&sock);
        let elapsed = start.elapsed();
        drop(listener);
        fs::remove_file(sock).unwrap();
        assert!(elapsed >= PREWARM_FINAL_CHECK_MAX);
        assert!(elapsed < Duration::from_millis(900));
    }

    #[test]
    fn concurrent_delete_serializes_device_set_without_stale_records() {
        let root = PathBuf::from(format!(
            "/tmp/xsim-concurrent-delete-{}",
            generate_uuid_v4_upper().unwrap()
        ));
        let paths = XsimPaths {
            state_dir: root.join("state"),
            runtimes_dir: root.join("runtimes"),
            apple_store: root.join("store"),
        };
        let mut udids = Vec::with_capacity(8);
        let mut initial = DeviceSet::default();
        for idx in 0..8 {
            let udid = generate_uuid_v4_upper().unwrap();
            let dev_dir = device_layout(&paths, &udid).device_dir;
            assert!(fs::create_dir_all(&dev_dir).is_ok());
            initial.devices.push(StoredDevice {
                udid: udid.clone(),
                name: format!("Concurrent-{idx}"),
                device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e"
                    .to_owned(),
                runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
                created_at_epoch_s: 1,
                last_booted_at: None,
            });
            udids.push(udid);
        }
        assert!(crate::store::save_device_set(&paths, &initial).is_ok());
        let ctx = SimctlContext {
            paths: paths.clone(),
            engine: ContainerEngine::Podman,
            env_vars: BTreeMap::new(),
            stdin_bytes: None,
        };
        thread::scope(|scope| {
            let handles: Vec<_> = udids
                .iter()
                .map(|udid| {
                    let ctx_ref = &ctx;
                    let selector = udid.clone();
                    scope.spawn(move || {
                        execute_simctl(
                            &SimctlCommand::Delete {
                                target: DeleteTarget::Devices(vec![selector]),
                            },
                            ctx_ref,
                        )
                    })
                })
                .collect();
            for handle in handles {
                let out = handle.join().unwrap();
                assert_eq!(out.exit_code, EXIT_OK, "{}", out.stderr);
            }
        });
        let remaining = load_device_set(&paths).unwrap();
        assert!(remaining.devices.is_empty(), "{remaining:?}");
        drop(fs::remove_dir_all(&root));
    }

    #[test]
    fn parse_loopback_http_port_accepts_loopback_and_rejects_non_loopback() {
        assert_eq!(
            parse_loopback_http_port("http://127.0.0.1:8080/path"),
            Some(8080)
        );
        assert_eq!(
            parse_loopback_http_port("https://localhost:8443?q=1"),
            Some(8443)
        );
        assert_eq!(
            parse_loopback_http_port("http://[::1]:9000/test"),
            Some(9000)
        );
        assert_eq!(parse_loopback_http_port("http://127.0.0.1/a"), Some(80));
        assert_eq!(parse_loopback_http_port("https://LOCALHOST"), Some(443));
        assert_eq!(
            parse_loopback_http_port("http://user@127.0.0.1:4321/"),
            Some(4321)
        );
        assert_eq!(parse_loopback_http_port("http://example.com:8080"), None);
        assert_eq!(parse_loopback_http_port("App-prefs:root=General"), None);
        assert_eq!(parse_loopback_http_port("http://127.0.0.1:0"), None);
        assert_eq!(parse_loopback_http_port("http://127.0.0.1:abc"), None);
    }

    #[test]
    fn transient_openurl_failure_matches_cold_fbs_and_timeouts() {
        assert!(transient_openurl_failure(
            "Error Domain=FBSOpenApplicationServiceErrorDomain Code=3 \"busy\""
        ));
        assert!(!transient_openurl_failure(
            "Error Domain=FBSOpenApplicationServiceErrorDomain Code=30 \"other\""
        ));
        assert!(transient_openurl_failure("Operation timed out"));
        assert!(transient_openurl_failure(
            "FBS openURL com.apple.mobilesafari timed out"
        ));
        assert!(!transient_openurl_failure("invalid URL scheme"));
    }

    #[test]
    fn reconcile_session_stops_and_removes_orphan_container_before_deleting_session_json() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = PathBuf::from(format!(
            "/tmp/xsim-reconcile-orphan-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let paths = XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: root.join("runtimes"),
            state_dir: root.join("state"),
        };
        let udid = "DEADDEAD-DEAD-4DEAD-8DEAD-DEADDEADDEAD";
        let layout = device_layout(&paths, udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        let sock_dir = layout.session_dir.join("sockets");
        fs::create_dir_all(&sock_dir).unwrap();
        let engine_log = root.join("engine.calls");
        let mock_engine = root.join("mock-podman");
        fs::write(
            &mock_engine,
            format!(
                "#!/bin/sh\necho \"$@\" >> \"{}\"\nexit 0\n",
                engine_log.display()
            ),
        )
        .unwrap();
        crate::test_support::make_executable(&mock_engine).unwrap();

        let rec = SessionRecord {
            udid: udid.to_owned(),
            engine: mock_engine.display().to_string(),
            container_name: "xsim-orphan-ct".to_owned(),
            gpud_pid: None,
            serve_pid: None,
            serve_starttime: None,
            power_pid: None,
            container_pid: None,
            container_starttime: None,
            cgroup_freeze_path: None,
            standby: false,
            socket_dir: sock_dir,
            session_dir: layout.session_dir.clone(),
        };
        crate::store::save_session_record(&paths, &rec).unwrap();
        assert!(layout.session_json.is_file());

        let mut watched = rec.clone();
        watched.serve_pid = Some(std::process::id());
        watched.serve_starttime = Some(5678);
        crate::store::save_session_record(&paths, &watched).unwrap();
        crate::session::watch_boot(&paths, udid, std::process::id(), 5678, &b"1"[..]).unwrap();
        crate::session::watch_boot(&paths, udid, std::process::id(), 5679, std::io::empty())
            .unwrap();
        assert!(layout.session_json.is_file());
        assert!(!engine_log.exists());
        crate::session::watch_boot(&paths, udid, std::process::id(), 5678, std::io::empty())
            .unwrap();
        assert!(!layout.session_json.exists());
        assert!(engine_log.is_file());
        fs::remove_file(&engine_log).unwrap();
        crate::store::save_session_record(&paths, &rec).unwrap();
        let (live, sess_state) = reconcile_session(&paths, udid).unwrap();
        assert!(live.is_none());
        assert_eq!(sess_state, SessionState::Dead);
        assert!(!layout.session_json.exists());
        let calls = fs::read_to_string(&engine_log).unwrap();
        assert!(calls.contains("stop -t 3 xsim-orphan-ct"), "{calls}");
        assert!(calls.contains("rm -f xsim-orphan-ct"), "{calls}");
        drop(fs::remove_dir_all(&root));
    }
}
