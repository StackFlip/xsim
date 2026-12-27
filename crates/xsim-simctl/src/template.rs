//! Golden pre-migrated device data template capture, cloning, listing, and cleanup (`COLD-2`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::{self, Command};

use serde::{Deserialize, Serialize};
use xsim_core::env::XsimPaths;
use xsim_runtime::{ContainerEngine, DiscoveredRuntime};

use crate::execute::DeferredJobsStatus;
use crate::session::{SessionState, inspect_session_state};
use crate::store::{
    DeviceLayout, FileLock, SessionRecord, StoredDevice, device_layout, load_session_record,
    now_epoch_secs,
};

const TEMPLATE_SCHEMA_VERSION: u32 = 1;
pub(crate) const MIGRATION_PLIST: &str = "Library/Preferences/com.apple.migration.plist";

/// On-disk metadata recorded in `<state_dir>/templates/<key>/template.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoldenTemplateMeta {
    pub schema_version: u32,
    pub runtime_identifier: String,
    pub device_type_identifier: String,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub launchd_sim_sha256: Option<String>,
    pub source_udid: String,
    pub created_at_epoch_s: u64,
}

/// Summary of one captured golden template returned by [`list_templates`] and [`capture_template`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TemplateListEntry {
    pub key: String,
    pub runtime_identifier: String,
    pub device_type_identifier: String,
    pub engine: Option<String>,
    pub launchd_sim_sha256: Option<String>,
    pub source_udid: String,
    pub created_at_epoch_s: u64,
    pub data_dir: PathBuf,
}

impl GoldenTemplateMeta {
    fn into_entry(self, key: String, data_dir: PathBuf) -> TemplateListEntry {
        TemplateListEntry {
            key,
            runtime_identifier: self.runtime_identifier,
            device_type_identifier: self.device_type_identifier,
            engine: self.engine,
            launchd_sim_sha256: self.launchd_sim_sha256,
            source_udid: self.source_udid,
            created_at_epoch_s: self.created_at_epoch_s,
            data_dir,
        }
    }
}

fn sanitize_component(raw: &str) -> String {
    let sanitized: String = raw
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "unnamed".to_owned()
    } else {
        sanitized
    }
}

/// Compute canonical template directory key `<sanitized-rt>__<sanitized-devtype>`.
#[must_use]
pub fn template_key(runtime_identifier: &str, device_type_identifier: &str) -> String {
    format!(
        "{}__{}",
        sanitize_component(runtime_identifier),
        sanitize_component(device_type_identifier)
    )
}

/// Separate trees with different rootless UID mappings.
#[must_use]
pub fn template_key_for_engine(
    runtime_identifier: &str,
    device_type_identifier: &str,
    engine: ContainerEngine,
) -> String {
    format!(
        "{}__{}",
        template_key(runtime_identifier, device_type_identifier),
        engine.as_str()
    )
}

/// Root directory storing golden pre-migrated device templates under `XSIM_STATE_DIR`.
#[must_use]
pub fn templates_root(paths: &XsimPaths) -> PathBuf {
    paths.state_dir.join("templates")
}

/// Concrete directory path for one runtime + device-type golden template.
#[must_use]
pub fn template_dir(
    paths: &XsimPaths,
    runtime_identifier: &str,
    device_type_identifier: &str,
) -> PathBuf {
    templates_root(paths).join(template_key(runtime_identifier, device_type_identifier))
}

/// Directory for a golden template captured with this container engine.
#[must_use]
pub fn template_dir_for_engine(
    paths: &XsimPaths,
    runtime_identifier: &str,
    device_type_identifier: &str,
    engine: ContainerEngine,
) -> PathBuf {
    templates_root(paths).join(template_key_for_engine(
        runtime_identifier,
        device_type_identifier,
        engine,
    ))
}

fn load_template_meta(dir: &Path) -> Option<GoldenTemplateMeta> {
    let text = fs::read_to_string(dir.join("template.json")).ok()?;
    let meta: GoldenTemplateMeta = serde_json::from_str(&text).ok()?;
    if meta.schema_version != TEMPLATE_SCHEMA_VERSION {
        return None;
    }
    Some(meta)
}

fn dir_is_nonempty(dir: &Path) -> Result<bool, String> {
    let mut entries =
        fs::read_dir(dir).map_err(|e| format!("read_dir `{}` failed: {e}", dir.display()))?;
    Ok(entries.next().is_some())
}

pub(crate) fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", dst.display()))?;
    let entries =
        fs::read_dir(src).map_err(|e| format!("read_dir `{}` failed: {e}", src.display()))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("read_dir entry failed: {e}"))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|e| format!("lstat `{}` failed: {e}", src_path.display()))?;
        let ftype = meta.file_type();
        if ftype.is_symlink() {
            let target = fs::read_link(&src_path)
                .map_err(|e| format!("read_link `{}` failed: {e}", src_path.display()))?;
            symlink(&target, &dst_path)
                .map_err(|e| format!("symlink `{}` failed: {e}", dst_path.display()))?;
        } else if ftype.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
            drop(fs::set_permissions(&dst_path, meta.permissions()));
        } else if ftype.is_file() {
            fs::copy(&src_path, &dst_path)
                .map_err(|e| format!("copy `{}` failed: {e}", src_path.display()))?;
            drop(fs::set_permissions(&dst_path, meta.permissions()));
        }
    }
    Ok(())
}

/// Clone a device `data/` tree, preserving rootless Podman subuid ownership when available.
///
/// # Errors
/// Returns an error for a symlinked or populated destination, or when copying fails.
pub fn clone_data_tree(src: &Path, dst: &Path, engine: ContainerEngine) -> Result<(), String> {
    fs::create_dir_all(dst)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", dst.display()))?;
    if dst.is_symlink() || dir_is_nonempty(dst)? {
        return Err("clone destination must be an empty directory".to_owned());
    }
    if !dir_is_nonempty(src)? {
        return Ok(());
    }
    let src_dot = format!("{}/.", src.display());
    let dst_arg = dst.display().to_string();
    let args = ["-a", "--reflink=auto", &src_dot, &dst_arg];
    if engine == ContainerEngine::Podman
        && try_clone(
            Command::new("podman").args(["unshare", "cp"]).args(args),
            dst,
            engine,
        )?
    {
        return Ok(());
    }
    if try_clone(Command::new("cp").args(args), dst, engine)? {
        return Ok(());
    }
    copy_dir_recursive(src, dst)
}

// Never merge a partial copy (possibly owned by mapped UIDs) with its fallback.
fn try_clone(command: &mut Command, dst: &Path, engine: ContainerEngine) -> Result<bool, String> {
    if command.output().is_ok_and(|out| out.status.success()) {
        return Ok(true);
    }
    crate::session::remove_dir_tree(dst, engine)?;
    fs::create_dir(dst).map_err(|e| format!("recreate clone destination: {e}"))?;
    Ok(false)
}

fn clean_tmp_dir(tmp_dir: &Path, engine: ContainerEngine) -> Result<(), String> {
    if tmp_dir.is_symlink() {
        return Err("refusing to clean symlinked tmp".to_owned());
    }
    if !tmp_dir
        .try_exists()
        .map_err(|e| format!("check tmp failed: {e}"))?
    {
        return Ok(());
    }
    if engine == ContainerEngine::Podman
        && Command::new("podman")
            .args([
                "unshare",
                "sh",
                "-c",
                "chmod -R u+rwx -- \"$1\" 2>/dev/null; rm -rf -- \"$1\" && mkdir -m 1777 -- \"$1\"",
                "_",
            ])
            .arg(tmp_dir)
            .output()
            .is_ok_and(|out| out.status.success())
    {
        return Ok(());
    }
    crate::session::make_dirs_writable_recursive(tmp_dir);
    fs::remove_dir_all(tmp_dir)
        .and_then(|()| fs::create_dir(tmp_dir))
        .and_then(|()| fs::set_permissions(tmp_dir, fs::Permissions::from_mode(0o1777)))
        .map_err(|e| format!("clean `{}` failed: {e}", tmp_dir.display()))
}

pub(crate) fn clean_logs(data: &Path, engine: ContainerEngine) -> Result<(), String> {
    // Never follow a copied Library symlink out of staging. find also leaves directory
    // ownership and modes (including DiagnosticReports) intact.
    let library = data.join("Library");
    if library.is_symlink() {
        return Err("refusing to clean symlinked Library".to_owned());
    }
    let logs = library.join("Logs");
    if logs.is_symlink() {
        return Err("refusing to clean symlinked Library/Logs".to_owned());
    }
    if !logs
        .try_exists()
        .map_err(|e| format!("check logs failed: {e}"))?
    {
        return Ok(());
    }
    let args = ["-mindepth", "1", "!", "-type", "d", "-delete"];
    if engine == ContainerEngine::Podman
        && Command::new("podman")
            .args(["unshare", "find"])
            .arg(&logs)
            .args(args)
            .output()
            .is_ok_and(|out| out.status.success())
    {
        return Ok(());
    }
    let mut out = Command::new("find")
        .arg(&logs)
        .args(args)
        .output()
        .map_err(|e| format!("clean logs failed: {e}"))?;
    if !out.status.success() {
        crate::session::make_dirs_writable_recursive(&logs);
        out = Command::new("find")
            .arg(&logs)
            .args(args)
            .output()
            .map_err(|e| format!("clean logs failed: {e}"))?;
    }
    if !out.status.success() {
        return Err(format!(
            "clean logs failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn matching_meta(dir: &Path, runtime: &DiscoveredRuntime) -> Option<GoldenTemplateMeta> {
    let meta = load_template_meta(dir)?;
    if meta.runtime_identifier != runtime.runtime_identifier
        || meta.device_type_identifier != runtime.device_type_identifier
    {
        return None;
    }
    if let (Some(tpl_sha), Some(rt_sha)) = (
        meta.launchd_sim_sha256.as_deref(),
        runtime.manifest.launchd_sim_sha256.as_deref(),
    ) && !tpl_sha.is_empty()
        && !rt_sha.is_empty()
        && tpl_sha != rt_sha
    {
        return None;
    }
    dir.join("data").is_dir().then_some(meta)
}

fn scoped_data(
    paths: &XsimPaths,
    runtime: &DiscoveredRuntime,
    engine: ContainerEngine,
) -> Option<PathBuf> {
    let dir = template_dir_for_engine(
        paths,
        &runtime.runtime_identifier,
        &runtime.device_type_identifier,
        engine,
    );
    let meta = matching_meta(&dir, runtime)?;
    (meta.engine.as_deref() == Some(engine.as_str())).then(|| dir.join("data"))
}

/// The runtime with another iPhone model that has a template for this engine.
///
/// iOS adapts the data at the next start: an iPhone 17 Pro and an iPhone SE started from the data of an iPhone 17e
/// had their own layout and settings.
fn other_iphone(
    paths: &XsimPaths,
    runtime: &DiscoveredRuntime,
    engine: ContainerEngine,
) -> Option<DiscoveredRuntime> {
    const IPHONE: &str = "com.apple.CoreSimulator.SimDeviceType.iPhone-";
    if !runtime.device_type_identifier.starts_with(IPHONE) {
        return None;
    }
    let mut models: Vec<String> = fs::read_dir(templates_root(paths))
        .ok()?
        .flatten()
        .filter_map(|entry| load_template_meta(&entry.path()))
        .map(|meta| meta.device_type_identifier)
        .filter(|model| model.starts_with(IPHONE))
        .collect();
    models.sort();
    models.into_iter().find_map(|model| {
        let mut other = runtime.clone();
        other.device_type_identifier = model;
        scoped_data(paths, &other, engine).map(|_| other)
    })
}

/// Whether a new device starts from a template, its own model's or another iPhone's.
pub(crate) fn has_template_for_new_device(
    paths: &XsimPaths,
    runtime: &DiscoveredRuntime,
    engine: ContainerEngine,
) -> bool {
    find_matching_template_for_engine(paths, runtime, engine).is_some()
        || other_iphone(paths, runtime, engine).is_some()
}

/// Prefer the engine's tree. A legacy tree must also be readable by the caller.
#[must_use]
pub fn find_matching_template_for_engine(
    paths: &XsimPaths,
    runtime: &DiscoveredRuntime,
    engine: ContainerEngine,
) -> Option<PathBuf> {
    scoped_data(paths, runtime, engine).or_else(|| legacy_data(paths, runtime, engine))
}

fn legacy_data(
    paths: &XsimPaths,
    runtime: &DiscoveredRuntime,
    engine: ContainerEngine,
) -> Option<PathBuf> {
    let dir = template_dir(
        paths,
        &runtime.runtime_identifier,
        &runtime.device_type_identifier,
    );
    let meta = matching_meta(&dir, runtime)?;
    if meta
        .engine
        .as_deref()
        .is_some_and(|name| name != engine.as_str())
    {
        return None;
    }
    let data = dir.join("data");
    let plist = data.join(MIGRATION_PLIST);
    (plist.is_file() && File::open(plist).is_ok()).then_some(data)
}

#[derive(Clone, Copy)]
enum LockMode {
    Shared,
    Exclusive,
}

fn open_template_lock(root: &Path, key: &str) -> Result<File, String> {
    fs::create_dir_all(root)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", root.display()))?;
    File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(root.join(format!(".{key}.lock")))
        .map_err(|e| format!("open template lock failed: {e}"))
}

fn lock_template(root: &Path, key: &str, mode: LockMode) -> Result<FileLock, String> {
    let lock = open_template_lock(root, key)?;
    match mode {
        LockMode::Shared => lock.lock_shared(),
        LockMode::Exclusive => lock.lock(),
    }
    .map_err(|e| format!("flock template `{key}` failed: {e}"))?;
    Ok(FileLock::from_locked(lock))
}

/// Lock before validating metadata so a publisher cannot replace the selected tree.
pub(crate) fn lock_matching_template(
    paths: &XsimPaths,
    runtime: &DiscoveredRuntime,
    engine: ContainerEngine,
) -> Result<Option<(PathBuf, FileLock)>, String> {
    let root = templates_root(paths);
    if !root.is_dir() {
        return Ok(None);
    }
    let rt = &runtime.runtime_identifier;
    let device = &runtime.device_type_identifier;
    let key = template_key_for_engine(rt, device, engine);
    let guard = lock_template(&root, &key, LockMode::Shared)?;
    if let Some(data) = scoped_data(paths, runtime, engine) {
        return Ok(Some((data, guard)));
    }
    drop(guard);
    let legacy = template_key(rt, device);
    if root.join(&legacy).is_dir() {
        let guard = lock_template(&root, &legacy, LockMode::Shared)?;
        if let Some(data) = legacy_data(paths, runtime, engine) {
            return Ok(Some((data, guard)));
        }
    }
    let Some(other) = other_iphone(paths, runtime, engine) else {
        return Ok(None);
    };
    let key = template_key_for_engine(rt, &other.device_type_identifier, engine);
    let guard = lock_template(&root, &key, LockMode::Shared)?;
    Ok(scoped_data(paths, &other, engine).map(|data| (data, guard)))
}

/// Retry a create-time miss once under the boot lease. Never merge a clone
/// into a device that received locale preferences, apps or any other data.
pub(crate) fn seed_first_boot(
    paths: &XsimPaths,
    runtime: &DiscoveredRuntime,
    engine: ContainerEngine,
    layout: &DeviceLayout,
    env: &BTreeMap<String, String>,
) -> Result<(), String> {
    let data = &layout.data_dir;
    let pending = data.with_file_name("seed-pending");
    if !pending.is_file() {
        return Ok(());
    }
    if !flag_enabled(env, "XSIM_DISABLE_GOLDEN_TEMPLATE")
        && !data.is_symlink()
        && data.is_dir()
        && !dir_is_nonempty(data)?
        && let Some((src, _guard)) = lock_matching_template(paths, runtime, engine)?
    {
        // Atomic replacement of an empty directory fails if another writer populated it.
        let staging = data.with_file_name("seed-staging");
        if staging.exists() {
            crate::session::remove_dir_tree(&staging, engine)?;
        }
        let result = clone_data_tree(&src, &staging, engine).and_then(|()| {
            fs::rename(&staging, data).map_err(|e| format!("publish first boot data: {e}"))
        });
        if result.is_err() {
            drop(crate::session::remove_dir_tree(&staging, engine));
        }
        result?;
    }
    fs::remove_file(pending).map_err(|e| format!("clear first boot marker: {e}"))
}

/// Locate a compatible golden template `data/` directory for `runtime`, if captured.
#[must_use]
pub fn find_matching_template(paths: &XsimPaths, runtime: &DiscoveredRuntime) -> Option<PathBuf> {
    let dir = template_dir(
        paths,
        &runtime.runtime_identifier,
        &runtime.device_type_identifier,
    );
    matching_meta(&dir, runtime)
        .map(|_| dir.join("data"))
        .or_else(|| {
            [ContainerEngine::Podman, ContainerEngine::Docker]
                .into_iter()
                .find_map(|engine| scoped_data(paths, runtime, engine))
        })
}

pub(crate) fn flag_enabled(env_vars: &BTreeMap<String, String>, key: &str) -> bool {
    env_vars.get(key).is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn wallpaper_settled_for_template(phases: &serde_json::Value) -> bool {
    if phases
        .get("boot_profile")
        .is_some_and(|profile| profile.as_str() != Some("full"))
    {
        return false;
    }
    phases.pointer("/phases_ms/home_ui_seen_ms").is_none()
        || phases
            .pointer("/phases_ms/wallpaper_seen_ms")
            .is_some_and(serde_json::Value::is_number)
}

/// Evaluate both capture gates against the same boot report.
fn boot_settled_for_template(session_dir: &Path) -> bool {
    let Ok(bytes) = fs::read(session_dir.join("boot-phases.json")) else {
        return false;
    };
    let Ok(phases) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    DeferredJobsStatus::from_phases(&phases) == DeferredJobsStatus::Settled
        && wallpaper_settled_for_template(&phases)
}

fn no_user_apps(data: &Path) -> bool {
    let apps = data.join("Containers/Bundle/Application");
    match fs::symlink_metadata(&apps) {
        Ok(meta) => {
            meta.is_dir() && fs::read_dir(apps).is_ok_and(|mut entries| entries.next().is_none())
        }
        Err(err) => err.kind() == ErrorKind::NotFound,
    }
}

fn ready_for_auto_capture(layout: &DeviceLayout) -> bool {
    layout.data_dir.join(MIGRATION_PLIST).is_file()
        && layout.session_dir.join("home-ready").is_file()
        && boot_settled_for_template(&layout.session_dir)
        && no_user_apps(&layout.data_dir)
}

// Pair with preset::boot so a boot cannot start between inspection and publication.
fn lock_idle_device(
    paths: &XsimPaths,
    dev: &StoredDevice,
    layout: &DeviceLayout,
) -> Result<Option<FileLock>, String> {
    let Some(guard) = try_device_lock(layout)? else {
        return Ok(None);
    };
    if let Some(record) = load_session_record(paths, &dev.udid)?
        && inspect_session_state(&record) != SessionState::Dead
    {
        return Ok(None);
    }
    Ok(Some(guard))
}

pub(crate) fn try_device_lock(layout: &DeviceLayout) -> Result<Option<FileLock>, String> {
    let guard = match File::open(&layout.device_dir) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open device dir: {e}")),
    };
    match guard.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(e) => return Err(format!("lock device dir: {e}")),
    }
    Ok(Some(FileLock::from_locked(guard)))
}

// Only the exclusive holder of this engine's key may reap its abandoned staging trees.
fn reap_staging_dirs(root: &Path, key: &str, engine: ContainerEngine) -> Result<(), String> {
    if !Path::new("/proc/self").is_dir() {
        return Ok(());
    }
    let prefix = format!(".staging-{key}-");
    let entries = fs::read_dir(root).map_err(|e| format!("read templates: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read template entry: {e}"))?;
        let name = entry.file_name();
        let Some(raw) = name.to_str().and_then(|s| s.strip_prefix(&prefix)) else {
            continue;
        };
        let Ok(pid) = raw.parse::<u32>() else {
            continue;
        };
        if pid == 0 || raw != pid.to_string() || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        // An inaccessible process is not evidence of a dead one.
        if matches!(Path::new("/proc").join(raw).try_exists(), Ok(false)) {
            crate::session::remove_dir_tree(&entry.path(), engine)?;
        }
    }
    Ok(())
}

/// Capture once per engine and runtime hash after a clean, settled boot.
///
/// # Errors
/// Returns a staging or publication error for an eligible device.
pub fn maybe_auto_capture_template(
    paths: &XsimPaths,
    engine: ContainerEngine,
    dev: &StoredDevice,
    runtime: Option<&DiscoveredRuntime>,
    env_vars: &BTreeMap<String, String>,
) -> Result<Option<TemplateListEntry>, String> {
    auto_capture(paths, engine, dev, runtime, env_vars, None)
}

/// The prewarm caller supplies its exact frozen record. Ordinary shutdown
/// still requires an idle device and never accepts an arbitrary standby.
pub(crate) fn auto_capture(
    paths: &XsimPaths,
    engine: ContainerEngine,
    dev: &StoredDevice,
    runtime: Option<&DiscoveredRuntime>,
    env_vars: &BTreeMap<String, String>,
    frozen: Option<&SessionRecord>,
) -> Result<Option<TemplateListEntry>, String> {
    if flag_enabled(env_vars, "XSIM_DISABLE_GOLDEN_TEMPLATE")
        || flag_enabled(env_vars, "XSIM_DISABLE_AUTO_TEMPLATE")
    {
        return Ok(None);
    }
    let launchd_sha = runtime.and_then(|rt| rt.manifest.launchd_sim_sha256.clone());
    let root = templates_root(paths);
    let key = template_key_for_engine(&dev.runtime_identifier, &dev.device_type_identifier, engine);
    let layout = device_layout(paths, &dev.udid);
    if !ready_for_auto_capture(&layout) {
        return Ok(None);
    }
    // One clean tree serves every iPhone. A later device may carry changed settings.
    if runtime.is_some_and(|rt| other_iphone(paths, rt, engine).is_some()) {
        return Ok(None);
    }
    // Auto-capture is opportunistic. Never queue behind another publisher or clone.
    let guard = open_template_lock(&root, &key)?;
    match guard.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(None),
        Err(e) => return Err(format!("lock template {key}: {e}")),
    }
    let _guard = FileLock::from_locked(guard);
    let dir = root.join(&key);
    if load_template_meta(&dir).is_some_and(|meta| {
        meta.runtime_identifier == dev.runtime_identifier
            && meta.device_type_identifier == dev.device_type_identifier
            && meta.engine.as_deref() == Some(engine.as_str())
            && meta.launchd_sim_sha256 == launchd_sha
            && dir.join("data").is_dir()
    }) {
        return Ok(None);
    }
    reap_staging_dirs(&root, &key, engine)?;
    let device_guard = if frozen.is_some() {
        try_device_lock(&layout)?
    } else {
        lock_idle_device(paths, dev, &layout)?
    };
    if device_guard.is_none() {
        return Ok(None);
    }
    let _frozen_guard = if let Some(record) = frozen {
        let lock = File::open(&layout.session_dir).map_err(|e| format!("open session dir: {e}"))?;
        if lock.try_lock().is_err() {
            return Ok(None);
        }
        let lock = FileLock::from_locked(lock);
        if record.engine != engine.as_str()
            || load_session_record(paths, &dev.udid)?.as_ref() != Some(record)
            || !crate::session::confirmed_standby(record)
        {
            return Ok(None);
        }
        Some(lock)
    } else {
        None
    };
    if !ready_for_auto_capture(&layout) {
        return Ok(None);
    }
    capture_locked(&root, key, &layout.data_dir, engine, dev, launchd_sha).map(Some)
}

pub(crate) const ICON_CACHES: &str =
    "Containers/Shared/SystemGroup/systemgroup.com.apple.lsd.iconscache/Library/Caches";

/// Prepare the copied tree only. The guest verifies its mapped owner and mode
/// before trusting the marker and repairs ownership if the clone lost it.
fn prepare_icon_cache(data: &Path, engine: ContainerEngine) {
    use std::io::Write as _;

    let mut cache = data.to_owned();
    for part in &Path::new(ICON_CACHES).join("com.apple.IconsCache") {
        cache.push(part);
        if !cache.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return;
        }
    }
    let stamp = cache.with_file_name(".xsim-icons-owned");
    if stamp.symlink_metadata().is_ok() {
        return;
    }
    // Legacy templates may lack a stamp. Normalize modes once at capture,
    // preserving the mapped owner from cp -a and never traversing symlinks.
    let mut find = match engine {
        ContainerEngine::Podman => {
            let mut cmd = Command::new("podman");
            cmd.args(["unshare", "find"]);
            cmd
        }
        ContainerEngine::Docker => Command::new("find"),
    };
    let prepared = find
        .arg(&cache)
        .args([
            "-type", "d", "-exec", "chmod", "0775", "--", "{}", "+", "-o", "-type", "f", "-exec",
            "chmod", "0664", "--", "{}", "+",
        ])
        .output();
    if !prepared.is_ok_and(|out| out.status.success()) {
        // Leave unmappable trees unstamped for guest-side repair.
        return;
    }
    let stamp_ok = match engine {
        ContainerEngine::Podman => Command::new("podman")
            .args([
                "unshare",
                "sh",
                "-c",
                "umask 002 && printf '1\\n' > \"$1\"",
                "_",
                &stamp.display().to_string(),
            ])
            .output()
            .is_ok_and(|out| out.status.success()),
        ContainerEngine::Docker => File::create_new(&stamp)
            .and_then(|mut file| {
                file.write_all(b"1\n")?;
                file.set_permissions(fs::Permissions::from_mode(0o664))
            })
            .is_ok(),
    };
    let _ = stamp_ok;
}

fn stage_template(
    staging: &Path,
    src: &Path,
    engine: ContainerEngine,
    meta: &GoldenTemplateMeta,
) -> Result<(), String> {
    let data = staging.join("data");
    clone_data_tree(src, &data, engine)?;
    clean_tmp_dir(&data.join("tmp"), engine)?;
    clean_logs(&data, engine)?;
    prepare_icon_cache(&data, engine);
    let meta_json = serde_json::to_string_pretty(meta)
        .map_err(|e| format!("serialize template metadata failed: {e}"))?;
    fs::write(staging.join("template.json"), format!("{meta_json}\n"))
        .map_err(|e| format!("write template.json failed: {e}"))
}

/// Capture an atomically versioned golden template from a shut-down migrated device.
///
/// # Errors
/// Returns an error string when the device has not completed migration or template staging fails.
pub fn capture_template(
    paths: &XsimPaths,
    engine: ContainerEngine,
    dev: &StoredDevice,
    launchd_sim_sha256: Option<String>,
) -> Result<TemplateListEntry, String> {
    let layout = device_layout(paths, &dev.udid);
    let root = templates_root(paths);
    let key = template_key_for_engine(&dev.runtime_identifier, &dev.device_type_identifier, engine);
    let _guard = lock_template(&root, &key, LockMode::Exclusive)?;
    reap_staging_dirs(&root, &key, engine)?;
    let _device_guard = lock_idle_device(paths, dev, &layout)?
        .ok_or_else(|| format!("device `{}` is unavailable for capture", dev.udid))?;
    let migration_plist = layout.data_dir.join(MIGRATION_PLIST);
    if !migration_plist.is_file() {
        return Err(format!(
            "device `{}` has not completed migration (`{}` missing)",
            dev.udid,
            migration_plist.display()
        ));
    }
    capture_locked(
        &root,
        key,
        &layout.data_dir,
        engine,
        dev,
        launchd_sim_sha256,
    )
}

fn capture_locked(
    root: &Path,
    key: String,
    src: &Path,
    engine: ContainerEngine,
    dev: &StoredDevice,
    launchd_sim_sha256: Option<String>,
) -> Result<TemplateListEntry, String> {
    let staging = root.join(format!(".staging-{key}-{}", process::id()));
    if staging.is_symlink() {
        return Err("refusing to stage through a symlink".to_owned());
    }
    if staging.exists() {
        crate::session::remove_dir_tree(&staging, engine)?;
    }
    fs::create_dir(&staging).map_err(|e| format!("create staging dir: {e}"))?;
    let meta = GoldenTemplateMeta {
        schema_version: TEMPLATE_SCHEMA_VERSION,
        runtime_identifier: dev.runtime_identifier.clone(),
        device_type_identifier: dev.device_type_identifier.clone(),
        engine: Some(engine.as_str().to_owned()),
        launchd_sim_sha256,
        source_udid: dev.udid.clone(),
        created_at_epoch_s: now_epoch_secs(),
    };
    let final_dir = root.join(&key);
    let backup = root.join(format!(".previous-{key}-{}", process::id()));
    let result = stage_template(&staging, src, engine, &meta)
        .and_then(|()| publish_template(&staging, &final_dir, &backup, engine));
    if let Err(err) = result {
        crate::session::remove_dir_tree(&staging, engine)
            .map_err(|cleanup| format!("{err}, clean staging: {cleanup}"))?;
        return Err(err);
    }
    Ok(meta.into_entry(key, final_dir.join("data")))
}

fn publish_template(
    staging: &Path,
    final_dir: &Path,
    backup: &Path,
    engine: ContainerEngine,
) -> Result<(), String> {
    if final_dir.is_symlink() {
        return Err("refusing to replace a symlinked template".to_owned());
    }
    let replace = final_dir.try_exists().map_err(|e| e.to_string())?;
    if replace {
        if !final_dir.is_dir()
            || backup.is_symlink()
            || backup.try_exists().map_err(|e| e.to_string())?
        {
            return Err("cannot safely back up previous template".to_owned());
        }
        fs::rename(final_dir, backup).map_err(|e| format!("stage previous template: {e}"))?;
    }
    if let Err(err) = fs::rename(staging, final_dir) {
        if replace {
            fs::rename(backup, final_dir).map_err(|e| {
                format!(
                    "publish template failed: {err}, recover {}: {e}",
                    backup.display()
                )
            })?;
        }
        return Err(format!("publish template failed: {err}"));
    }
    if replace {
        crate::session::remove_dir_tree(backup, engine)?;
    }
    Ok(())
}

/// List all valid captured golden templates under `<state_dir>/templates/`.
///
/// # Errors
/// Returns an error string when the templates directory cannot be read.
pub fn list_templates(paths: &XsimPaths) -> Result<Vec<TemplateListEntry>, String> {
    let root = templates_root(paths);
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    // The persistent key lock remains visible between the two publication renames.
    // Include legacy directories that have never had a lock file, too.
    let mut keys = BTreeSet::new();
    for entry in fs::read_dir(&root).map_err(|e| format!("read templates: {e}"))? {
        let entry = entry.map_err(|e| format!("read template entry: {e}"))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(key) = name.strip_prefix('.').and_then(|n| n.strip_suffix(".lock")) {
            if !key.is_empty()
                && !key.starts_with('.')
                && entry.file_type().is_ok_and(|t| t.is_file())
            {
                keys.insert(key.to_owned());
            }
        } else if !name.starts_with('.') && entry.file_type().is_ok_and(|t| t.is_dir()) {
            keys.insert(name.to_owned());
        }
    }
    let mut entries_out = Vec::new();
    for key in keys {
        let _guard = lock_template(&root, &key, LockMode::Shared)?;
        let path = root.join(&key);
        if !path.is_symlink()
            && let Some(meta) = load_template_meta(&path)
        {
            entries_out.push(meta.into_entry(key, path.join("data")));
        }
    }
    Ok(entries_out)
}

/// Delete one template by key (or `"all"`) under `<state_dir>/templates/`.
///
/// # Errors
/// Returns an error string when the target does not match any template or removal fails.
pub fn delete_template(
    paths: &XsimPaths,
    engine: ContainerEngine,
    target: &str,
) -> Result<usize, String> {
    let needle = target.trim();
    if needle.is_empty() {
        return Err("template target cannot be empty".to_owned());
    }
    let existing = list_templates(paths)?;
    let root = templates_root(paths);
    let mut removed = 0_usize;
    for tpl in existing {
        if needle.eq_ignore_ascii_case("all") || tpl.key == needle {
            let _guard = lock_template(&root, &tpl.key, LockMode::Exclusive)?;
            let owner = tpl
                .engine
                .as_deref()
                .and_then(|e| ContainerEngine::parse_name(e).ok())
                .unwrap_or(engine);
            crate::session::remove_dir_tree(&root.join(&tpl.key), owner)?;
            removed += 1;
        }
    }
    if removed == 0 && !needle.eq_ignore_ascii_case("all") {
        return Err(format!("template `{needle}` not found"));
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_stamps_only_real_icon_caches_and_preserves_existing_stamps()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, paths, dev) = migrated_device();
        let caches = device_layout(&paths, &dev.udid).data_dir.join(ICON_CACHES);
        fs::create_dir_all(caches.join("com.apple.IconsCache"))?;
        let marker = ".xsim-icons-owned";
        let capture = || {
            capture_template(&paths, ContainerEngine::Docker, &dev, None)
                .map(|entry| entry.data_dir.join(ICON_CACHES).join(marker))
        };
        let saved = capture()?;
        assert_eq!(fs::read_to_string(&saved)?, "1\n");
        let icons = saved.with_file_name("com.apple.IconsCache");
        assert_eq!(fs::metadata(icons)?.permissions().mode() & 0o777, 0o775);
        assert!(!caches.join(marker).exists());
        fs::write(caches.join(marker), "ready")?;
        assert_eq!(fs::read_to_string(capture()?)?, "ready");
        fs::remove_file(caches.join(marker))?;
        fs::remove_dir(caches.join("com.apple.IconsCache"))?;
        symlink(&root, caches.join("com.apple.IconsCache"))?;
        assert!(!capture()?.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn failed_publication_restores_previous_template() {
        let (root, paths, dev) = migrated_device();
        let engine = ContainerEngine::Docker;
        let entry = capture_template(&paths, engine, &dev, None).unwrap();
        let final_dir = templates_root(&paths).join(&entry.key);
        let backup = root.join("previous");
        let err = publish_template(&root.join("missing"), &final_dir, &backup, engine).unwrap_err();
        assert!(err.contains("publish template failed"), "{err}");
        assert!(!backup.exists());
        assert!(entry.data_dir.join(MIGRATION_PLIST).is_file());
        assert_eq!(list_templates(&paths).unwrap(), [entry]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_copy_leaves_an_empty_destination_for_fallback() {
        let (root, _, _) = migrated_device();
        let dst = root.join("copy");
        fs::create_dir(&dst).unwrap();
        let mut copy = Command::new("sh");
        copy.args(["-c", r#"mkdir "$1/partial"; exit 1"#, "_"])
            .arg(&dst);
        assert!(!try_clone(&mut copy, &dst, ContainerEngine::Podman).unwrap());
        assert!(!dir_is_nonempty(&dst).unwrap());
        fs::write(dst.join("keep"), "original").unwrap();
        assert!(clone_data_tree(&root, &dst, ContainerEngine::Docker).is_err());
        assert_eq!(fs::read(dst.join("keep")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    fn test_runtime(root: &Path, launchd_sha: Option<&str>) -> DiscoveredRuntime {
        DiscoveredRuntime {
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            runtime_name: "iOS 26.5".to_owned(),
            version: "26.5".to_owned(),
            build_version: "23F77".to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
            device_type_name: "iPhone 17e".to_owned(),
            product_family: "iPhone".to_owned(),
            prepared_dir: root.join("prepared"),
            manifest: xsim_runtime::manifest::PreparedRuntimeManifest {
                schema: "xsim-prepared-runtime-v1".to_owned(),
                engine: "podman".to_owned(),
                image: "localhost/xsim-runtime:v1-dev".to_owned(),
                runtime_root: root.join("RuntimeRoot"),
                runtime_version: "26.5".to_owned(),
                runtime_build: "23F77".to_owned(),
                simulator_arch: xsim_runtime::guest_abi::AbiGuestArch::X86_64,
                launchd_sim_sha256: launchd_sha.map(ToOwned::to_owned),
                coresim: xsim_runtime::manifest::CoreSimMeta {
                    coresim_root: root.join("coresim"),
                    coresimulator_version: None,
                    device_type_name: "iPhone 17e".to_owned(),
                    model_identifier: None,
                },
                dyld_cache: None,
                catalog: xsim_runtime::manifest::CatalogMeta {
                    catalog_sha256: "a".repeat(64),
                    entitlements_sha256: "b".repeat(64),
                },
                ro_hash_index_sha256: None,
                overlay: xsim_runtime::manifest::OverlayMeta {
                    overlay_dir: root.join("overlay"),
                },
                bridges: None,
            },
        }
    }

    fn migrated_device() -> (PathBuf, XsimPaths, StoredDevice) {
        let uuid = crate::store::generate_uuid_v4_upper().unwrap();
        let root = PathBuf::from(format!("/tmp/xsim-tpl-{uuid}"));
        let paths = XsimPaths {
            apple_store: root.join("apple"),
            runtimes_dir: root.join("runtimes"),
            state_dir: root.join("state"),
        };
        let dev = StoredDevice {
            udid: "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE".to_owned(),
            name: "Golden".to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            created_at_epoch_s: 1,
            last_booted_at: None,
        };
        let layout = device_layout(&paths, &dev.udid);
        fs::create_dir_all(layout.data_dir.join("Library/Preferences")).unwrap();
        fs::create_dir_all(layout.data_dir.join("tmp/stale")).unwrap();
        fs::write(layout.data_dir.join("tmp/stale/junk"), b"tmp").unwrap();
        fs::write(layout.data_dir.join(MIGRATION_PLIST), b"migrated").unwrap();
        (root, paths, dev)
    }

    #[test]
    fn captures_matches_lists_clones_and_deletes_golden_template() {
        let (root, paths, dev) = migrated_device();
        let entry = capture_template(
            &paths,
            ContainerEngine::Docker,
            &dev,
            Some("sha-one".to_owned()),
        )
        .unwrap();
        assert!(!entry.data_dir.join("tmp/stale").exists());
        assert!(entry.data_dir.join("tmp").is_dir());
        assert!(entry.key.ends_with("__docker"));
        assert_eq!(entry.engine.as_deref(), Some("docker"));
        assert_eq!(
            list_templates(&paths).unwrap(),
            std::slice::from_ref(&entry)
        );

        let rt_match = test_runtime(&root, Some("sha-one"));
        assert_eq!(
            find_matching_template(&paths, &rt_match),
            Some(entry.data_dir.clone())
        );
        let rt_mismatch = test_runtime(&root, Some("sha-two"));
        assert_eq!(find_matching_template(&paths, &rt_mismatch), None);

        let dst_data = root.join("cloned-data");
        clone_data_tree(&entry.data_dir, &dst_data, ContainerEngine::Docker).unwrap();
        assert!(
            dst_data
                .join("Library/Preferences/com.apple.migration.plist")
                .is_file()
        );

        assert_eq!(
            delete_template(&paths, ContainerEngine::Docker, &entry.key).unwrap(),
            1
        );
        assert_eq!(list_templates(&paths).unwrap(), []);
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn concurrent_captures_share_one_lock_and_publish_a_complete_template() {
        let (root, paths, dev) = migrated_device();
        let start = std::sync::Barrier::new(2);
        let capture = |sha: &str| {
            start.wait();
            capture_template(&paths, ContainerEngine::Docker, &dev, Some(sha.to_owned())).unwrap()
        };
        let (one, two) = std::thread::scope(|scope| {
            let worker = scope.spawn(|| capture("one"));
            let two = capture("two");
            (worker.join().unwrap(), two)
        });
        assert_eq!(one.key, two.key);
        assert!(
            templates_root(&paths)
                .join(format!(".{}.lock", one.key))
                .is_file()
        );
        assert!(one.data_dir.join(MIGRATION_PLIST).is_file());
        let entries = list_templates(&paths).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries.contains(&one) || entries.contains(&two));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn matched_template_readers_exclude_writers_until_both_clones_finish() {
        use std::fs::TryLockError;
        let (root, paths, dev) = migrated_device();
        let rt = test_runtime(&root, None);
        let engine = ContainerEngine::Docker;
        let entry = capture_template(&paths, engine, &dev, None).unwrap();
        let templates = templates_root(&paths);
        let legacy = template_key(&rt.runtime_identifier, &rt.device_type_identifier);
        let read = || {
            lock_matching_template(&paths, &rt, engine)
                .unwrap()
                .unwrap()
        };
        for key in [&entry.key, &legacy] {
            if key == &legacy {
                fs::rename(templates.join(&entry.key), templates.join(key)).unwrap();
            }
            let (data, first) = read();
            assert_eq!(data, templates.join(key).join("data"));
            let writer = File::open(templates.join(format!(".{key}.lock"))).unwrap();
            writer.try_lock_shared().unwrap();
            writer.unlock().unwrap();
            let (_, second) = read();
            assert!(matches!(writer.try_lock(), Err(TryLockError::WouldBlock)));
            drop(first);
            assert!(matches!(writer.try_lock(), Err(TryLockError::WouldBlock)));
            drop(second);
            writer.lock().unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_auto_captures_publish_once() {
        let (root, paths, dev) = migrated_device();
        let layout = device_layout(&paths, &dev.udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::write(layout.session_dir.join("home-ready"), b"").unwrap();
        fs::write(
            layout.session_dir.join("boot-phases.json"),
            r#"{"deferred_jobs":[]}"#,
        )
        .unwrap();

        let start = std::sync::Barrier::new(2);
        let capture = || {
            start.wait();
            maybe_auto_capture_template(
                &paths,
                ContainerEngine::Docker,
                &dev,
                None,
                &BTreeMap::new(),
            )
            .unwrap()
        };
        let results = std::thread::scope(|scope| {
            let worker = scope.spawn(capture);
            [capture(), worker.join().unwrap()]
        });
        let published: Vec<_> = results.into_iter().flatten().collect();
        assert_eq!(published.len(), 1);
        assert_eq!(list_templates(&paths).unwrap(), published);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn released_locks_are_free_while_a_forked_child_still_holds_a_copy() {
        let (root, paths, dev) = migrated_device();
        let layout = device_layout(&paths, &dev.udid);
        let templates = templates_root(&paths);
        // A child of another thread shares every open descriptor until it executes its program.
        let guard = try_device_lock(&layout).unwrap().unwrap();
        let inherited = guard.try_clone().unwrap();
        assert!(try_device_lock(&layout).unwrap().is_none());
        drop(guard);
        assert!(try_device_lock(&layout).unwrap().is_some());
        drop(inherited);

        for mode in [LockMode::Shared, LockMode::Exclusive] {
            let guard = lock_template(&templates, "key", mode).unwrap();
            let inherited = guard.try_clone().unwrap();
            let other = open_template_lock(&templates, "key").unwrap();
            assert!(other.try_lock().is_err());
            drop(guard);
            assert!(other.try_lock().is_ok());
            drop(inherited);
        }

        let registry = crate::store::lock_device_set(&paths).unwrap();
        let inherited = registry.try_clone().unwrap();
        drop(registry);
        let mut waits = 0;
        let path = paths.state_dir.join("devices/.device_set.lock");
        drop(crate::store::lock_file_with_notice(&path, |_| {
            waits += 1;
            inherited.unlock().unwrap();
        }));
        assert_eq!(waits, 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_capture_reaps_only_dead_staging_directories_for_the_locked_key() {
        let (root, paths, dev) = migrated_device();
        let layout = device_layout(&paths, &dev.udid);
        fs::write(layout.session_dir.join("home-ready"), b"").unwrap();
        fs::write(
            layout.session_dir.join("boot-phases.json"),
            r#"{"deferred_jobs":[]}"#,
        )
        .unwrap();
        let engine = ContainerEngine::Docker;
        let key =
            template_key_for_engine(&dev.runtime_identifier, &dev.device_type_identifier, engine);
        let templates = templates_root(&paths);
        let staging = |suffix: &str| templates.join(format!(".staging-{key}-{suffix}"));
        let dead = staging("4294967295");
        let live = staging("1");
        let other = templates.join(".staging-other-4294967295");
        let invalid = staging("1-junk");
        for dir in [&dead, &live, &other, &invalid] {
            fs::create_dir_all(dir.join("data")).unwrap();
        }
        let link = staging("4294967294");
        symlink(&other, &link).unwrap();
        let file = staging("4294967293");
        fs::write(&file, b"keep").unwrap();

        // A concurrent boot holds a shared directory lock until session.json is published.
        let boot = File::open(&layout.device_dir).unwrap();
        boot.lock_shared().unwrap();
        let capture = || maybe_auto_capture_template(&paths, engine, &dev, None, &BTreeMap::new());
        assert_eq!(capture(), Ok(None));
        assert!(!dead.exists());
        for dir in [&live, &other, &invalid] {
            assert!(dir.join("data").is_dir());
        }
        assert!(link.is_symlink());
        assert!(file.is_file());
        boot.unlock().unwrap();
        fs::write(&layout.session_json, "{").unwrap();
        assert!(capture().is_err());
        fs::remove_file(&layout.session_json).unwrap();
        assert!(capture().unwrap().is_some());
        assert!(live.join("data").is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn another_iphone_starts_from_the_same_template() {
        use ContainerEngine::{Docker, Podman};
        let (root, paths, dev) = migrated_device();
        let model = |name: &str, sha: &str| {
            let mut rt = test_runtime(&root, Some(sha));
            rt.device_type_identifier = format!("com.apple.CoreSimulator.SimDeviceType.{name}");
            rt
        };
        let lookup = |rt: &DiscoveredRuntime, engine| {
            let locked = lock_matching_template(&paths, rt, engine).unwrap();
            let data = locked.map(|(data, _guard)| data);
            assert_eq!(
                data.is_some(),
                has_template_for_new_device(&paths, rt, engine)
            );
            data
        };
        let pro = model("iPhone-17-Pro", "sha-one");
        assert_eq!(lookup(&pro, Docker), None);
        let shared = capture_template(&paths, Docker, &dev, Some("sha-one".to_owned())).unwrap();
        assert_eq!(lookup(&pro, Docker), Some(shared.data_dir));
        assert_eq!(lookup(&pro, Podman), None);
        assert_eq!(lookup(&model("iPhone-17-Pro", "sha-two"), Docker), None);
        assert_eq!(
            lookup(&model("iPad-Air-11-inch-M3", "sha-one"), Docker),
            None
        );

        // A started device of another model leaves the shared copy alone, but its owner can still make one.
        let layout = device_layout(&paths, &dev.udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::write(layout.session_dir.join("home-ready"), b"").unwrap();
        fs::write(
            layout.session_dir.join("boot-phases.json"),
            r#"{"boot_profile":"full","phases_ms":{"deferred_rc":0},"deferred_jobs":[]}"#,
        )
        .unwrap();
        let mut other = dev;
        other
            .device_type_identifier
            .clone_from(&pro.device_type_identifier);
        let auto = |rt| {
            maybe_auto_capture_template(&paths, Docker, &other, Some(rt), &BTreeMap::new()).unwrap()
        };
        assert_eq!(auto(&pro), None);
        assert!(auto(&model("iPhone-17-Pro", "sha-two")).is_some());
        let own = capture_template(&paths, Docker, &other, Some("sha-one".to_owned())).unwrap();
        assert_eq!(lookup(&pro, Docker), Some(own.data_dir));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scoped_lookup_requires_matching_engine_in_key_and_metadata() {
        use ContainerEngine::{Docker, Podman};
        let (root, paths, dev) = migrated_device();
        let rt = test_runtime(&root, None);
        let lookup = |engine| find_matching_template_for_engine(&paths, &rt, engine);
        let entry = capture_template(&paths, Docker, &dev, None).unwrap();
        assert_eq!(lookup(Docker), Some(entry.data_dir.clone()));
        assert_eq!(lookup(Podman), None);

        // Build a Podman fixture without invoking the engine or requiring subuid mappings.
        let podman_dir = template_dir_for_engine(
            &paths,
            &rt.runtime_identifier,
            &rt.device_type_identifier,
            Podman,
        );
        fs::rename(templates_root(&paths).join(entry.key), &podman_dir).unwrap();
        assert_eq!(lookup(Podman), None);
        let mut meta = load_template_meta(&podman_dir).unwrap();
        meta.engine = Some("podman".to_owned());
        fs::write(
            podman_dir.join("template.json"),
            serde_json::to_vec(&meta).unwrap(),
        )
        .unwrap();
        assert_eq!(lookup(Podman), Some(podman_dir.join("data")));
        assert_eq!(lookup(Docker), None);
        assert_eq!(find_matching_template(&paths, &rt), lookup(Podman));
        capture_template(&paths, Docker, &dev, None).unwrap();
        assert_ne!(lookup(Docker), lookup(Podman));
        assert_eq!(delete_template(&paths, Docker, "all").unwrap(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_fallback_requires_readable_plist_and_compatible_metadata() {
        use ContainerEngine::{Docker, Podman};
        let (root, paths, dev) = migrated_device();
        let rt = test_runtime(&root, Some("sha-one"));
        let entry = capture_template(&paths, Docker, &dev, Some("sha-one".to_owned())).unwrap();
        let dir = template_dir(&paths, &rt.runtime_identifier, &rt.device_type_identifier);
        fs::rename(templates_root(&paths).join(entry.key), &dir).unwrap();
        let data = dir.join("data");
        let lookup = |engine| find_matching_template_for_engine(&paths, &rt, engine);
        assert_eq!(lookup(Podman), None);
        assert_eq!(lookup(Docker), Some(data.clone()));
        let json = dir.join("template.json");
        let mut meta = serde_json::to_value(load_template_meta(&dir).unwrap()).unwrap();
        meta.as_object_mut().unwrap().remove("engine");
        fs::write(json, serde_json::to_vec(&meta).unwrap()).unwrap();
        assert_eq!(lookup(Podman), Some(data.clone()));
        assert_eq!(lookup(Docker), Some(data.clone()));
        assert_eq!(find_matching_template(&paths, &rt), Some(data.clone()));
        let changed = test_runtime(&root, Some("sha-two"));
        assert_eq!(
            find_matching_template_for_engine(&paths, &changed, Docker),
            None
        );

        let plist = data.join(MIGRATION_PLIST);
        fs::set_permissions(&plist, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(plist.is_file());
        // A privileged test runner may still be able to read a mode-000 file.
        if File::open(&plist).is_err() {
            assert_eq!(lookup(Docker), None);
        }
        fs::remove_file(&plist).unwrap();
        assert_eq!(lookup(Docker), None);
        fs::write(plist, b"legacy").unwrap();
        let scoped = capture_template(&paths, Docker, &dev, None).unwrap();
        assert_eq!(lookup(Docker), Some(scoped.data_dir));
        assert_eq!(lookup(Podman), Some(data));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_capture_requires_readiness_clean_apps_and_enabled_flags() {
        let (root, paths, dev) = migrated_device();
        let layout = device_layout(&paths, &dev.udid);
        let capture = |env: &BTreeMap<String, String>| {
            maybe_auto_capture_template(&paths, ContainerEngine::Docker, &dev, None, env).unwrap()
        };
        let env = BTreeMap::new();
        fs::create_dir_all(&layout.session_dir).unwrap();
        let phases = layout.session_dir.join("boot-phases.json");
        fs::write(&phases, r#"{"deferred_jobs":[]}"#).unwrap();
        assert_eq!(capture(&env), None);
        fs::write(layout.session_dir.join("home-ready"), b"").unwrap();
        for invalid in [
            "{",
            r#"{"phases_ms":{"deferred_rc":1},"deferred_jobs":["pending"]}"#,
            r#"{"deferred_rc":0}"#,
            r#"{"deferred_jobs":null}"#,
        ] {
            fs::write(&phases, invalid).unwrap();
            assert_eq!(capture(&env), None, "{invalid}");
        }
        fs::write(&phases, r#"{"deferred_jobs":[]}"#).unwrap();
        let migration = layout.data_dir.join(MIGRATION_PLIST);
        fs::remove_file(&migration).unwrap();
        assert_eq!(capture(&env), None);
        fs::write(migration, b"migrated").unwrap();
        let apps = layout.data_dir.join("Containers/Bundle/Application");
        fs::create_dir_all(apps.join("installed")).unwrap();
        assert_eq!(capture(&env), None);
        fs::remove_dir_all(&apps).unwrap();
        fs::write(&apps, b"not a directory").unwrap();
        assert_eq!(capture(&env), None);
        fs::remove_file(&apps).unwrap();
        fs::create_dir(&apps).unwrap();
        fs::set_permissions(&apps, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&apps).is_err() {
            assert_eq!(capture(&env), None);
        }
        fs::set_permissions(&apps, fs::Permissions::from_mode(0o700)).unwrap();
        for key in ["XSIM_DISABLE_AUTO_TEMPLATE", "XSIM_DISABLE_GOLDEN_TEMPLATE"] {
            for value in ["1", "true", " YES ", "On"] {
                let disabled = BTreeMap::from([(key.to_owned(), value.to_owned())]);
                assert_eq!(capture(&disabled), None);
            }
        }
        assert_eq!(list_templates(&paths).unwrap(), []);
        assert!(capture(&env).is_some());
        assert_eq!(capture(&env), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_capture_scrubs_staging_and_refreshes_when_launchd_changes() {
        let (root, paths, dev) = migrated_device();
        let layout = device_layout(&paths, &dev.udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::write(layout.session_dir.join("home-ready"), b"").unwrap();
        fs::write(
            layout.session_dir.join("boot-phases.json"),
            r#"{"phases_ms":{"deferred_rc":0}}"#,
        )
        .unwrap();
        let logs = layout.data_dir.join("Library/Logs");
        fs::create_dir_all(logs.join("DiagnosticReports")).unwrap();
        fs::write(logs.join("DiagnosticReports/crash.ips"), b"crash").unwrap();
        fs::write(logs.join("boot.log"), b"log").unwrap();
        let capture = |sha| {
            let rt = test_runtime(&root, Some(sha));
            maybe_auto_capture_template(
                &paths,
                ContainerEngine::Docker,
                &dev,
                Some(&rt),
                &BTreeMap::new(),
            )
            .unwrap()
        };
        let first = capture("one").unwrap();
        let data = &first.data_dir;
        assert!(data.join("tmp").is_dir());
        assert!(data.join("Library/Logs/DiagnosticReports").is_dir());
        for path in [
            "tmp/stale/junk",
            "Library/Logs/boot.log",
            "Library/Logs/DiagnosticReports/crash.ips",
        ] {
            assert!(!data.join(path).exists());
            assert!(layout.data_dir.join(path).is_file());
        }
        fs::write(layout.data_dir.join("updated"), b"new").unwrap();
        assert_eq!(capture("one"), None);
        assert!(!data.join("updated").exists());
        let second = capture("two").unwrap();
        assert_eq!(second.key, first.key);
        assert_eq!(second.launchd_sim_sha256.as_deref(), Some("two"));
        assert!(data.join("updated").is_file());
        assert_eq!(list_templates(&paths).unwrap(), [second]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn capture_clone_and_delete_handle_readonly_posterkit_dirs_under_docker() {
        let (root, paths, dev) = migrated_device();
        let layout = device_layout(&paths, &dev.udid);
        let poster_tmp = layout.data_dir.join("tmp/PosterKit/nested/item");
        let poster_lib = layout.data_dir.join("Library/PosterBoard/ro/snapshot");
        let external_ro = root.join("external_ro");
        fs::create_dir_all(&poster_tmp).unwrap();
        fs::create_dir_all(&poster_lib).unwrap();
        fs::create_dir_all(&external_ro).unwrap();
        let tmp_file = poster_tmp.join("stage.plist");
        let lib_file = poster_lib.join("data.bin");
        let ext_file = external_ro.join("keep");
        fs::write(&tmp_file, b"tmp").unwrap();
        fs::write(&lib_file, b"poster").unwrap();
        fs::write(&ext_file, b"untouched").unwrap();
        symlink(&external_ro, layout.data_dir.join("tmp/link_out")).unwrap();
        for f in [&tmp_file, &lib_file, &ext_file] {
            fs::set_permissions(f, fs::Permissions::from_mode(0o444)).unwrap();
        }
        for d in [
            poster_tmp.as_path(),
            poster_tmp.parent().unwrap(),
            layout.data_dir.join("tmp/PosterKit").as_path(),
            poster_lib.as_path(),
            poster_lib.parent().unwrap(),
            external_ro.as_path(),
        ] {
            fs::set_permissions(d, fs::Permissions::from_mode(0o555)).unwrap();
        }

        let tpl = capture_template(&paths, ContainerEngine::Docker, &dev, None).unwrap();
        let staged_tmp = tpl.data_dir.join("tmp");
        assert!(staged_tmp.is_dir());
        assert_eq!(fs::read_dir(&staged_tmp).unwrap().count(), 0);
        assert_eq!(
            fs::metadata(&staged_tmp).unwrap().permissions().mode() & 0o777,
            0o777
        );
        assert!(ext_file.is_file());
        assert_eq!(
            fs::metadata(&external_ro).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert!(
            tpl.data_dir
                .join("Library/PosterBoard/ro/snapshot/data.bin")
                .is_file()
        );

        let dev2_data = root.join("dev2_data");
        clone_data_tree(&tpl.data_dir, &dev2_data, ContainerEngine::Docker).unwrap();
        assert!(
            dev2_data
                .join("Library/PosterBoard/ro/snapshot/data.bin")
                .is_file()
        );

        assert_eq!(
            delete_template(&paths, ContainerEngine::Docker, &tpl.key).unwrap(),
            1
        );
        assert!(!tpl.data_dir.parent().unwrap().exists());
        crate::session::remove_dir_tree(&dev2_data, ContainerEngine::Docker).unwrap();
        assert!(!dev2_data.exists());
        crate::session::remove_dir_tree(&layout.data_dir, ContainerEngine::Docker).unwrap();
        assert!(!layout.data_dir.exists());

        crate::session::make_dirs_writable_recursive(&root);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_capture_rejects_non_full_profiles_even_with_wallpaper() {
        let (root, paths, dev) = migrated_device();
        let layout = device_layout(&paths, &dev.udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::write(layout.session_dir.join("home-ready"), b"").unwrap();
        let capture = |json: &str| {
            fs::write(layout.session_dir.join("boot-phases.json"), json).unwrap();
            maybe_auto_capture_template(
                &paths,
                ContainerEngine::Docker,
                &dev,
                None,
                &BTreeMap::new(),
            )
        };
        for rejected in [
            r#"{"boot_profile":"fast","phases_ms":{"deferred_rc":0}}"#,
            r#"{"boot_profile":"fast","phases_ms":{"deferred_rc":0,"home_ui_seen_ms":1,"wallpaper_seen_ms":2}}"#,
            r#"{"boot_profile":"other","deferred_jobs":[]}"#,
            r#"{"boot_profile":null,"deferred_jobs":[]}"#,
            r#"{"phases_ms":{"deferred_rc":0,"home_ui_seen_ms":1}}"#,
            r#"{"phases_ms":{"deferred_rc":0,"home_ui_seen_ms":1,"wallpaper_seen_ms":"2"}}"#,
            r#"{"phases_ms":{"deferred_rc":1},"deferred_jobs":[]}"#,
        ] {
            assert_eq!(capture(rejected), Ok(None), "{rejected}");
        }
        let full = r#"{"boot_profile":"full","phases_ms":{"deferred_rc":0,"home_ui_seen_ms":1,"wallpaper_seen_ms":2}}"#;
        assert!(capture(full).unwrap().is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_capture_skips_full_profile_without_wallpaper_and_captures_when_settled() {
        let (root, paths, dev) = migrated_device();
        let layout = device_layout(&paths, &dev.udid);
        fs::create_dir_all(&layout.session_dir).unwrap();
        fs::write(layout.session_dir.join("home-ready"), b"").unwrap();
        let phases = layout.session_dir.join("boot-phases.json");
        fs::write(
            &phases,
            r#"{"boot_profile":"full","phases_ms":{"home_ui_seen_ms":16000,"home_ready_ms":41000,"deferred_rc":0}}"#,
        )
        .unwrap();
        assert_eq!(
            maybe_auto_capture_template(
                &paths,
                ContainerEngine::Docker,
                &dev,
                None,
                &BTreeMap::new(),
            )
            .unwrap(),
            None
        );
        fs::write(
            &phases,
            r#"{"boot_profile":"full","phases_ms":{"home_ui_seen_ms":16000,"wallpaper_seen_ms":17000,"home_ready_ms":17250,"deferred_rc":0}}"#,
        )
        .unwrap();
        assert!(
            maybe_auto_capture_template(
                &paths,
                ContainerEngine::Docker,
                &dev,
                None,
                &BTreeMap::new(),
            )
            .unwrap()
            .is_some()
        );
        fs::remove_dir_all(root).unwrap();
    }
}
