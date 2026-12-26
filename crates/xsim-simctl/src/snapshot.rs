//! Named offline snapshots. Unlike golden templates these retain every user app.

use std::fs::{self, File};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};
use xsim_runtime::ContainerEngine;

use crate::dev_ops::nonce_tag;
use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, resolve_device_and_session};
use crate::session::{SessionState, ensure_device_dir, remove_dir_tree};
use crate::store::{FileLock, StoredDevice, device_layout, now_epoch_secs, read_bundle_plist};
use crate::template::{clean_logs, clone_data_tree};
use crate::{EXIT_INVALID_STATE, SimctlCommand, SimctlParseError};

const SCHEMA: u32 = 1;
const MAX_NAME: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotAction {
    Save {
        device: String,
        name: String,
        force: bool,
    },
    Restore {
        device: String,
        name: String,
    },
    List,
    Delete {
        name: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct Metadata {
    schema_version: u32,
    name: String,
    source_udid: String,
    engine: ContainerEngine,
    runtime_identifier: String,
    device_type_identifier: String,
    installed_apps: Vec<String>,
    created_at_epoch_s: u64,
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(crate) fn parse(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut iter = args.iter();
    let missing = |arg| SimctlParseError::MissingArg {
        subcommand: "snapshot",
        arg,
    };
    let invalid = |flag: &str| SimctlParseError::UnknownFlag {
        subcommand: "snapshot",
        flag: flag.to_owned(),
    };
    let verb = iter.next().ok_or_else(|| missing("action"))?;
    let (mut force, mut json) = (false, false);
    let device = if matches!(verb.as_str(), "save" | "restore") {
        let value = iter.next().ok_or_else(|| missing("device"))?;
        if value.is_empty() || value.starts_with('-') {
            return Err(invalid(value));
        }
        value.clone()
    } else {
        String::new()
    };
    let name = if verb == "list" {
        String::new()
    } else {
        let name = iter.next().ok_or_else(|| missing("name"))?;
        if !valid_name(name) {
            return Err(invalid(name));
        }
        name.clone()
    };
    for flag in iter {
        match flag.as_str() {
            "--json" | "-j" => json = true,
            "--force" if verb == "save" => force = true,
            _ => return Err(invalid(flag)),
        }
    }
    let action = match verb.as_str() {
        "save" => SnapshotAction::Save {
            device,
            name,
            force,
        },
        "restore" => SnapshotAction::Restore { device, name },
        "list" => SnapshotAction::List,
        "delete" => SnapshotAction::Delete { name },
        _ => return Err(invalid(verb)),
    };
    Ok(SimctlCommand::Snapshot { action, json })
}

// Restore replaces the data inode. Always lock the stable device directory first.
// Boot readers may coexist, but an offline write must exclude even an in-flight boot.
#[derive(Clone, Copy)]
pub(crate) enum DeviceAccess {
    Shared,
    Offline,
}

pub(crate) fn device_guard(
    ctx: &SimctlContext,
    dev: &StoredDevice,
    access: DeviceAccess,
) -> Result<FileLock, String> {
    let path = device_layout(&ctx.paths, &dev.udid).device_dir;
    ensure_device_directory(ctx, dev, &path)?;
    let lock = File::open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
    match access {
        DeviceAccess::Shared => lock.lock_shared(),
        DeviceAccess::Offline => lock.lock(),
    }
    .map_err(|e| format!("device lock: {e}"))?;
    let lock = FileLock::from_locked(lock);
    // A concurrent delete can unlink the directory while we wait for its lock.
    if lock.metadata().map_err(|e| e.to_string())?.nlink() == 0 {
        return Err(format!("device {} was deleted", dev.udid));
    }
    Ok(lock)
}

// Creating an uninitialized device must not recreate a directory just removed by delete.
// Release the registry lock before taking the device lock.
pub(crate) fn ensure_device_directory(
    ctx: &SimctlContext,
    dev: &StoredDevice,
    path: &Path,
) -> Result<(), String> {
    if !path.try_exists().map_err(|e| e.to_string())? {
        let _registry = crate::store::lock_device_set(&ctx.paths)?;
        let set = crate::store::load_device_set(&ctx.paths)?;
        if !set.devices.iter().any(|d| d.udid == dev.udid) {
            return Err(format!("device {} was deleted", dev.udid));
        }
        fs::create_dir_all(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    }
    require_dir(path)
}

fn failure(e: impl std::fmt::Display) -> SimctlOutcome {
    SimctlOutcome::err(1, format!("simctl snapshot: {e}"))
}

pub(crate) fn execute(ctx: &SimctlContext, action: &SnapshotAction, json: bool) -> SimctlOutcome {
    run(ctx, action, json).unwrap_or_else(|out| out)
}

fn run(
    ctx: &SimctlContext,
    action: &SnapshotAction,
    json: bool,
) -> Result<SimctlOutcome, SimctlOutcome> {
    let root = ctx.paths.state_dir.join("snapshots");
    fs::create_dir_all(&root).map_err(failure)?;
    require_dir(&root).map_err(failure)?;
    let lock = File::open(&root).map_err(failure)?;
    let (name, selector) = match action {
        SnapshotAction::List => {
            lock.lock_shared().map_err(failure)?;
            return list(&root, json).map_err(failure);
        }
        SnapshotAction::Delete { name } => (name, None),
        SnapshotAction::Save { device, name, .. } | SnapshotAction::Restore { device, name } => {
            (name, Some(device))
        }
    };
    if !valid_name(name) {
        return Err(failure("invalid name"));
    }
    let path = root.join(name);
    let Some(selector) = selector else {
        lock.lock().map_err(failure)?;
        let meta = read_metadata(&path, name).map_err(failure)?;
        let tomb = root.join(format!(".delete:{}", nonce_tag()));
        fs::rename(&path, &tomb).map_err(failure)?;
        remove_dir_tree(&tomb, meta.engine).map_err(failure)?;
        return Ok(summary(&meta, "Deleted", json));
    };
    let (selected, _, _, _) =
        resolve_device_and_session(ctx, selector).map_err(|(c, m)| SimctlOutcome::err(c, m))?;
    let layout = device_layout(&ctx.paths, &selected.udid);
    let _device_lock = device_guard(ctx, &selected, DeviceAccess::Offline).map_err(failure)?;
    // A boot may have finished while we waited for the device lock.
    let (dev, _, state, _) = resolve_device_and_session(ctx, &selected.udid)
        .map_err(|(c, m)| SimctlOutcome::err(c, m))?;
    if state != SessionState::Dead {
        return Err(SimctlOutcome::err(
            EXIT_INVALID_STATE,
            format!(
                "simctl snapshot requires Shutdown, found {state:?} ({})",
                dev.udid
            ),
        ));
    }
    // List and delete never take a device lock. Only save/restore nest these locks.
    lock.lock().map_err(failure)?;
    let data = layout.data_dir;
    if let SnapshotAction::Save { force, .. } = action {
        let meta = save(ctx.engine, &dev, &data, &path, name, *force).map_err(failure)?;
        Ok(summary(&meta, "Saved", json))
    } else {
        let meta = read_metadata(&path, name).map_err(failure)?;
        if meta.engine != ctx.engine
            || meta.runtime_identifier != dev.runtime_identifier
            || meta.device_type_identifier != dev.device_type_identifier
        {
            return Err(failure("snapshot engine, runtime or device type mismatch"));
        }
        let src = path.join("data");
        staged(&data, ctx.engine, |stage| {
            clone_data_tree(&src, stage, ctx.engine)
        })
        .map_err(failure)?;
        Ok(summary(&meta, "Restored", json))
    }
}

fn summary(meta: &Metadata, verb: &str, json: bool) -> SimctlOutcome {
    if json {
        json_outcome(meta)
    } else {
        SimctlOutcome::ok_text(format!(
            "{verb} snapshot {} ({} apps)\n",
            meta.name,
            meta.installed_apps.len()
        ))
    }
}

fn require_dir(path: &Path) -> Result<(), String> {
    if path.is_symlink() || !path.is_dir() {
        return Err(format!("expected directory at {}", path.display()));
    }
    Ok(())
}

fn read_metadata(path: &Path, name: &str) -> Result<Metadata, String> {
    require_dir(path)?;
    require_dir(&path.join("data"))?;
    let file = path.join("snapshot.json");
    if file.is_symlink() || !file.is_file() {
        return Err(format!("invalid metadata for {name}"));
    }
    let bytes = fs::read(file).map_err(|e| e.to_string())?;
    let meta: Metadata = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if meta.schema_version != SCHEMA || meta.name != name {
        return Err(format!("invalid metadata for {name}"));
    }
    Ok(meta)
}

fn list(root: &Path, json: bool) -> Result<SimctlOutcome, String> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| valid_name(s))
        {
            entries.push(read_metadata(&path, name)?);
        }
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    if json {
        return Ok(json_outcome(&entries));
    }
    let mut text = String::new();
    for entry in entries {
        text.push_str(&entry.name);
        text.push('\n');
    }
    Ok(SimctlOutcome::ok_text(text))
}

fn save(
    engine: ContainerEngine,
    dev: &StoredDevice,
    data: &Path,
    path: &Path,
    name: &str,
    force: bool,
) -> Result<Metadata, String> {
    require_dir(data)?;
    if path.try_exists().map_err(|e| e.to_string())? {
        if !force {
            return Err(format!("snapshot {name} exists (use --force)"));
        }
        require_dir(path)?;
    }
    staged(path, engine, |stage| {
        let copy = stage.join("data");
        clone_data_tree(data, &copy, engine)?;
        scrub(&copy, engine)?;
        let meta = Metadata {
            schema_version: SCHEMA,
            name: name.to_owned(),
            source_udid: dev.udid.clone(),
            engine,
            runtime_identifier: dev.runtime_identifier.clone(),
            device_type_identifier: dev.device_type_identifier.clone(),
            installed_apps: installed_apps(&copy)
                .map_err(|e| format!("read installed apps: {e}"))?,
            created_at_epoch_s: now_epoch_secs(),
        };
        let bytes = serde_json::to_vec_pretty(&meta).map_err(|e| e.to_string())?;
        fs::write(stage.join("snapshot.json"), bytes).map_err(|e| e.to_string())?;
        Ok(meta)
    })
}

fn installed_apps(data: &Path) -> std::io::Result<Vec<String>> {
    let mut root = data.to_path_buf();
    for component in ["Containers", "Bundle", "Application"] {
        root.push(component);
        if root.is_symlink() {
            return Err(std::io::Error::other("symlinked bundle root"));
        }
        if !root.try_exists()? {
            return Ok(Vec::new());
        }
    }
    let mut ids = Vec::new();
    for container in fs::read_dir(root)? {
        let container = container?;
        if !container.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(container.path())? {
            let app = entry?;
            let path = app.path();
            if app.file_type()?.is_dir() && path.extension().is_some_and(|ext| ext == "app") {
                let (id, _) = read_bundle_plist(&path).map_err(std::io::Error::other)?;
                ids.push(id);
            }
        }
    }
    ids.sort();
    ids.dedup();
    Ok(ids)
}

fn scrub(data: &Path, engine: ContainerEngine) -> Result<(), String> {
    if data.join("Library").is_symlink() {
        return Err("refusing to scrub symlinked Library".to_owned());
    }
    clean_logs(data, engine)?;
    let path = data.join("tmp");
    if path.is_symlink() {
        return Err("refusing to scrub symlinked tmp".to_owned());
    }
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    // Keep namespace-owned parent directories and their original permissions.
    if engine == ContainerEngine::Podman
        && Command::new("podman")
            .args(["unshare", "find"])
            .arg(&path)
            .args(["-mindepth", "1", "-delete"])
            .output()
            .is_ok_and(|out| out.status.success())
    {
        return Ok(());
    }
    let mode = fs::metadata(&path)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode();
    remove_dir_tree(&path, engine)?;
    ensure_device_dir(&path, engine)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())?;
    Ok(())
}

// Stage on the destination filesystem. Keep the previous tree intact until the
// final rename succeeds, with all readers and writers under the same flock.
fn staged<T>(
    dest: &Path,
    engine: ContainerEngine,
    build: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    let parent = dest.parent().ok_or("missing snapshot parent")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let stage = parent.join(format!(".staging:{}", nonce_tag()));
    let old = parent.join(format!(".previous:{}", nonce_tag()));
    if dest.is_symlink() {
        return Err("refusing symlinked destination".to_owned());
    }
    let replace = dest.try_exists().map_err(|e| e.to_string())?;
    if replace {
        require_dir(dest)?;
    }
    fs::create_dir(&stage).map_err(|e| e.to_string())?;
    let result = (|| {
        let value = build(&stage)?;
        // Newer coreutils can exchange two populated directories in one syscall.
        // Older installations use locked renames with rollback below.
        if replace
            && Command::new("mv")
                .args(["--exchange", "--no-copy", "-T", "--"])
                .arg(&stage)
                .arg(dest)
                .output()
                .is_ok_and(|out| out.status.success())
        {
            remove_dir_tree(&stage, engine)?;
            return Ok(value);
        }
        if replace {
            fs::rename(dest, &old).map_err(|e| format!("stage previous tree: {e}"))?;
        }
        if let Err(err) = fs::rename(&stage, dest) {
            if replace {
                fs::rename(&old, dest).map_err(|e| {
                    format!("publish failed: {err}, recover {}: {e}", old.display())
                })?;
            }
            return Err(format!("publish failed: {err}"));
        }
        if replace {
            remove_dir_tree(&old, engine)?;
        }
        Ok(value)
    })();
    if result.is_err() {
        remove_dir_tree(&stage, engine)?;
    }
    result
}
