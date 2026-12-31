//! Persistent `simctl` device registry (`device_set.json`), runtime resolution, and app bundle lookup.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use xsim_core::env::XsimPaths;
use xsim_runtime::DiscoveredRuntime;

const DEVICE_SET_SCHEMA: &str = "xsim-device-set-v1";
static DEVICE_SET_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static SESSION_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Persistent record for one created simulator device under `<state_dir>/devices/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredDevice {
    pub udid: String,
    pub name: String,
    pub device_type_identifier: String,
    pub runtime_identifier: String,
    pub created_at_epoch_s: u64,
    #[serde(default)]
    pub last_booted_at: Option<String>,
}

/// Persistent Watch-Phone device pair stored in [`DeviceSet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredPair {
    pub pair_udid: String,
    pub watch_udid: String,
    pub phone_udid: String,
    #[serde(default)]
    pub active: bool,
}

/// On-disk registry stored atomically at `<state_dir>/devices/device_set.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSet {
    pub schema: String,
    pub devices: Vec<StoredDevice>,
    #[serde(default)]
    pub pairs: Vec<StoredPair>,
}

impl Default for DeviceSet {
    fn default() -> Self {
        Self {
            schema: DEVICE_SET_SCHEMA.to_owned(),
            devices: Vec::new(),
            pairs: Vec::new(),
        }
    }
}

/// Resolve a device pair by case-insensitive pair UDID.
///
/// # Errors
/// Returns an error string when no pair matches `selector`.
pub fn resolve_pair<'a>(pairs: &'a [StoredPair], selector: &str) -> Result<&'a StoredPair, String> {
    pairs
        .iter()
        .find(|p| p.pair_udid.eq_ignore_ascii_case(selector))
        .ok_or_else(|| format!("Invalid device pair: {selector}"))
}

/// Active container/daemon session metadata persisted at `<device_dir>/session.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub udid: String,
    pub engine: String,
    pub container_name: String,
    #[serde(default)]
    pub gpud_pid: Option<u32>,
    #[serde(default)]
    pub serve_pid: Option<u32>,
    #[serde(default)]
    pub serve_starttime: Option<u64>,
    #[serde(default)]
    pub power_pid: Option<u32>,
    #[serde(default)]
    pub container_pid: Option<u32>,
    #[serde(default)]
    pub container_starttime: Option<u64>,
    #[serde(default)]
    pub cgroup_freeze_path: Option<PathBuf>,
    #[serde(default)]
    pub standby: bool,
    pub socket_dir: PathBuf,
    pub session_dir: PathBuf,
}

/// Resolved installed or system `.app` bundle metadata parsed from `Info.plist`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppBundleInfo {
    pub bundle_id: String,
    pub executable_name: String,
    pub app_dir: PathBuf,
    pub executable_path: PathBuf,
    pub data_dir: PathBuf,
    pub is_system: bool,
}

/// Canonical host directories for one simulator UDID (`devices/<udid>/...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceLayout {
    pub device_dir: PathBuf,
    pub session_dir: PathBuf,
    pub data_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub host_logs_dir: PathBuf,
    pub gpud_cache_dir: PathBuf,
    pub session_json: PathBuf,
}

/// Build standard per-device host layout inside `XSIM_STATE_DIR`.
#[must_use]
pub fn device_layout(paths: &XsimPaths, udid: &str) -> DeviceLayout {
    let device_dir = paths.state_dir.join("devices").join(udid);
    let session_dir = device_dir.join("session");
    let data_dir = session_dir.join("device").join("data");
    let logs_dir = session_dir.join("logs");
    let host_logs_dir = device_dir.join("host-logs");
    let gpud_cache_dir = device_dir.join("gpud-cache");
    let session_json = device_dir.join("session.json");
    DeviceLayout {
        device_dir,
        session_dir,
        data_dir,
        logs_dir,
        host_logs_dir,
        gpud_cache_dir,
        session_json,
    }
}

/// Path to `device_set.json` inside `XSIM_STATE_DIR`.
#[must_use]
pub fn device_set_path(paths: &XsimPaths) -> PathBuf {
    paths.state_dir.join("devices").join("device_set.json")
}

/// Load `device_set.json`, returning an empty registry if none has been created yet.
///
/// # Errors
/// Returns an error string when an existing `device_set.json` is unreadable or corrupt.
pub fn load_device_set(paths: &XsimPaths) -> Result<DeviceSet, String> {
    let path = device_set_path(paths);
    if !path.is_file() {
        return Ok(DeviceSet::default());
    }
    let text =
        fs::read_to_string(&path).map_err(|e| format!("read `{}` failed: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse `{}` failed: {e}", path.display()))
}

/// Holds an advisory `flock` and releases it on drop.
///
/// Closing the file is not enough. A child forked by another thread shares the open file until it
/// executes its program, and the kernel keeps the lock while any copy is open. An explicit unlock
/// releases it for every copy, so the next holder never sees a lock that nobody owns.
#[derive(Debug)]
pub struct FileLock(File);

impl FileLock {
    /// Take ownership of a file whose lock the caller has just acquired.
    pub(crate) fn from_locked(file: File) -> Self {
        Self(file)
    }
}

impl std::ops::Deref for FileLock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Closing the descriptor still releases the lock if this fails.
        drop(self.0.unlock());
    }
}

/// Acquire an exclusive advisory lock guarding `device_set.json` mutations.
///
/// # Errors
/// Returns an error string when directory creation, lock file open, or `flock` fails.
pub fn lock_device_set(paths: &XsimPaths) -> Result<FileLock, String> {
    let dir = paths.state_dir.join("devices");
    fs::create_dir_all(&dir)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", dir.display()))?;
    lock_file(&dir.join(".device_set.lock"))
}

/// Hold an exclusive advisory lock on a stable file across data file replacements,
/// emitting a waiting diagnostic with owning PID on contention and recording our PID.
pub(crate) fn lock_file(lock_path: &Path) -> Result<FileLock, String> {
    lock_file_with_notice(lock_path, |msg| {
        use std::io::Write as _;
        let mut err = std::io::stderr().lock();
        drop(err.write_all(msg.as_bytes()));
        drop(err.write_all(b"\n"));
        drop(err.flush());
    })
}

pub(crate) fn lock_file_with_notice(
    lock_path: &Path,
    mut on_wait: impl FnMut(&str),
) -> Result<FileLock, String> {
    use std::io::{Seek as _, SeekFrom, Write as _};

    let mut file = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .map_err(|e| format!("open `{}` failed: {e}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            let holder = fs::read_to_string(lock_path)
                .ok()
                .map(|raw| raw.trim().to_owned())
                .filter(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
                .unwrap_or_else(|| "unknown".to_owned());
            on_wait(&format!(
                "waiting for lock {} (held by PID {holder})...",
                lock_path.display()
            ));
            file.lock()
                .map_err(|e| format!("lock `{}` failed: {e}", lock_path.display()))?;
        }
        Err(fs::TryLockError::Error(e)) => {
            return Err(format!("lock `{}` failed: {e}", lock_path.display()));
        }
    }
    drop(file.seek(SeekFrom::Start(0)));
    drop(file.set_len(0));
    drop(writeln!(file, "{}", process::id()));
    drop(file.flush());
    Ok(FileLock::from_locked(file))
}

/// Atomically reload, mutate, and persist `device_set.json` under [`lock_device_set`].
///
/// # Errors
/// Returns an error string when locking, loading, mutating, or saving fails.
pub fn update_device_set<T>(
    paths: &XsimPaths,
    mutate: impl FnOnce(&mut DeviceSet) -> Result<T, String>,
) -> Result<T, String> {
    let _guard = lock_device_set(paths)?;
    let mut set = load_device_set(paths)?;
    let out = mutate(&mut set)?;
    save_device_set(paths, &set)?;
    Ok(out)
}

/// When a simulator last started with each runtime, in seconds since 1970, by the identifier of the runtime. It
/// outlives the simulators, so a runtime that is used with temporary ones doesn't look unused. A missing or damaged
/// file means that nothing is known.
pub(crate) fn runtimes_used(paths: &XsimPaths) -> BTreeMap<String, u64> {
    fs::read(runtimes_used_path(paths))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Remember that a simulator starts now with this runtime. The caller holds the lock of the device set.
pub(crate) fn note_runtime_used(
    paths: &XsimPaths,
    runtime_identifier: &str,
    now: u64,
) -> Result<(), String> {
    let mut used = runtimes_used(paths);
    used.insert(runtime_identifier.to_owned(), now);
    let json = serde_json::to_vec(&used).map_err(|e| format!("serialize runtime use: {e}"))?;
    write_atomic(&runtimes_used_path(paths), &json)
}

fn runtimes_used_path(paths: &XsimPaths) -> PathBuf {
    paths.state_dir.join("runtimes-used.json")
}

/// Persist `device_set.json` atomically via temp file + rename.
///
/// # Errors
/// Returns an error string when directory creation, temp write, or rename fails.
pub fn save_device_set(paths: &XsimPaths, set: &DeviceSet) -> Result<(), String> {
    let path = device_set_path(paths);
    let Some(parent) = path.parent() else {
        return Err("device_set_path missing parent".to_owned());
    };
    fs::create_dir_all(parent)
        .map_err(|e| format!("create_dir_all `{}` failed: {e}", parent.display()))?;
    let json = serde_json::to_string_pretty(set)
        .map_err(|e| format!("serialize device set failed: {e}"))?;
    let seq = DEVICE_SET_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".device_set.json.tmp.{}.{seq}", process::id()));
    fs::write(&tmp, format!("{json}\n"))
        .map_err(|e| format!("write `{}` failed: {e}", tmp.display()))?;
    fs::rename(&tmp, &path).map_err(|e| format!("rename `{}` failed: {e}", path.display()))
}

/// Read persisted `session.json` for `udid`, if present.
///
/// # Errors
/// Returns an error string when an existing `session.json` is invalid.
pub fn load_session_record(paths: &XsimPaths, udid: &str) -> Result<Option<SessionRecord>, String> {
    let path = device_layout(paths, udid).session_json;
    if !path.is_file() {
        return Ok(None);
    }
    let text =
        fs::read_to_string(&path).map_err(|e| format!("read `{}` failed: {e}", path.display()))?;
    let parsed: SessionRecord = serde_json::from_str(&text)
        .map_err(|e| format!("parse `{}` failed: {e}", path.display()))?;
    Ok(Some(parsed))
}

/// Persist `session.json` atomically via temp file + rename.
///
/// # Errors
/// Returns an error string when writing or renaming fails.
pub fn save_session_record(paths: &XsimPaths, record: &SessionRecord) -> Result<(), String> {
    let layout = device_layout(paths, &record.udid);
    fs::create_dir_all(&layout.device_dir).map_err(|e| {
        format!(
            "create_dir_all `{}` failed: {e}",
            layout.device_dir.display()
        )
    })?;
    let json = serde_json::to_string_pretty(record)
        .map_err(|e| format!("serialize session record failed: {e}"))?;
    let seq = SESSION_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = layout
        .device_dir
        .join(format!(".session.json.tmp.{}.{seq}", process::id()));
    write_via_temp(&layout.session_json, &tmp, format!("{json}\n").as_bytes())
}

/// Publish a complete file in an existing directory without truncating the previous version.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_file_name(format!(".xsim-{}.tmp", generate_uuid_v4_upper()?));
    write_via_temp(path, &tmp, bytes)
}

fn write_via_temp(path: &Path, tmp: &Path, bytes: &[u8]) -> Result<(), String> {
    // Respect the umask and do not widen permissions on an existing private export.
    let mode = match fs::metadata(path) {
        Ok(meta) => meta.permissions().mode() & 0o666,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0o666,
        Err(err) => return Err(format!("stat `{}` failed: {err}", path.display())),
    };
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(tmp)
        .map_err(|e| format!("create `{}` failed: {e}", tmp.display()))?;
    if let Err(err) = file.write_all(bytes).and_then(|()| fs::rename(tmp, path)) {
        drop(fs::remove_file(tmp));
        return Err(format!("publish `{}` failed: {err}", path.display()));
    }
    Ok(())
}

/// Generate an uppercase RFC 4122 `UUIDv4` from `/dev/urandom`.
///
/// # Errors
/// Returns an error string when `/dev/urandom` cannot supply 16 bytes.
pub fn generate_uuid_v4_upper() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    let mut f = File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom failed: {e}"))?;
    f.read_exact(&mut bytes)
        .map_err(|e| format!("read /dev/urandom failed: {e}"))?;
    Ok(format_uuid(bytes, 4))
}

/// A UUID that is always the same for the same parts, for things that have a UUID on a Mac but none here.
pub(crate) fn named_uuid(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    let digest: [u8; 32] = hash.finalize().into();
    let bytes = digest.first_chunk::<16>().copied().unwrap_or_default();
    // Version 8 is for UUIDs with a meaning of their own.
    format_uuid(bytes, 8)
}

fn format_uuid(bytes: [u8; 16], version: u8) -> String {
    let [
        b0,
        b1,
        b2,
        b3,
        b4,
        b5,
        b6,
        b7,
        b8,
        b9,
        b10,
        b11,
        b12,
        b13,
        b14,
        b15,
    ] = bytes;
    let ver_octet = (b6 & 0x0F) | (version << 4);
    let clock_seq_hi = (b8 & 0x3F) | 0x80;
    format!(
        "{b0:02X}{b1:02X}{b2:02X}{b3:02X}-{b4:02X}{b5:02X}-{ver_octet:02X}{b7:02X}-{clock_seq_hi:02X}{b9:02X}-{b10:02X}{b11:02X}{b12:02X}{b13:02X}{b14:02X}{b15:02X}",
    )
}

/// Current UNIX epoch timestamp in seconds.
#[must_use]
pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Find the runtime backing a selector (`None` picks newest available, else matches identifier, name, or version).
///
/// # Errors
/// Returns an error string when no compatible prepared runtime is found.
pub fn resolve_runtime<'a>(
    runtimes: &'a [DiscoveredRuntime],
    selector: Option<&str>,
) -> Result<&'a DiscoveredRuntime, String> {
    resolve_runtime_in_dir(runtimes, selector, Path::new("XSIM_RUNTIMES_DIR"))
}

/// Find the runtime backing a selector, including `runtimes_dir` and remediation commands when missing.
///
/// # Errors
/// Returns an error string when no compatible prepared runtime is found.
pub fn resolve_runtime_in_dir<'a>(
    runtimes: &'a [DiscoveredRuntime],
    selector: Option<&str>,
    runtimes_dir: &Path,
) -> Result<&'a DiscoveredRuntime, String> {
    let dir_display = runtimes_dir.display();
    let remediation = "Run `xtoolbox apple download <ver> --kind simulator` and `xtoolbox simctl runtime add <dmg>` (or `xsim simctl runtime add <dmg>`).";
    let Some(raw) = selector else {
        return runtimes.last().ok_or_else(|| {
            format!(
                "no prepared iOS runtimes found under XSIM_RUNTIMES_DIR ({dir_display}). {remediation}"
            )
        });
    };
    let needle = raw.trim();
    runtimes
        .iter()
        .find(|rt| {
            rt.runtime_identifier.eq_ignore_ascii_case(needle)
                || rt.runtime_name.eq_ignore_ascii_case(needle)
                || rt.version.eq_ignore_ascii_case(needle)
                || format!("iOS{}", rt.version).eq_ignore_ascii_case(needle)
        })
        .ok_or_else(|| {
            if runtimes.is_empty() {
                format!(
                    "invalid runtime `{needle}`: no prepared iOS runtimes found under XSIM_RUNTIMES_DIR ({dir_display}). {remediation}"
                )
            } else {
                format!(
                    "invalid runtime `{needle}`: not found under XSIM_RUNTIMES_DIR ({dir_display})"
                )
            }
        })
}

fn format_runtime_label(runtime_identifier: &str) -> String {
    if let Some(rest) = runtime_identifier.strip_prefix("com.apple.CoreSimulator.SimRuntime.")
        && let Some((platform, ver)) = rest.split_once('-')
    {
        return format!("{platform} {}", ver.replace('-', "."));
    }
    runtime_identifier.to_owned()
}

fn writeln_dev(out: &mut String, dev: &StoredDevice) -> std::fmt::Result {
    write!(
        out,
        "\n  {} ({})",
        dev.udid,
        format_runtime_label(&dev.runtime_identifier)
    )
}

/// Resolve a device selector (`"booted"`, case-insensitive UDID, or unique device name).
///
/// # Errors
/// Returns `(exit_code, diagnostic)` matching Apple `simctl` (`148` for missing/non-booted device).
pub fn resolve_device<'a>(
    devices: &'a [StoredDevice],
    booted_flags: &[bool],
    selector: &str,
) -> Result<&'a StoredDevice, (i32, String)> {
    if selector == "booted" {
        return devices
            .iter()
            .zip(booted_flags.iter().copied())
            .find_map(|(dev, is_booted)| is_booted.then_some(dev))
            .ok_or_else(|| {
                (
                    crate::EXIT_INVALID_DEVICE,
                    "No devices are booted.".to_owned(),
                )
            });
    }
    if let Some(dev) = devices
        .iter()
        .find(|d| d.udid.eq_ignore_ascii_case(selector))
    {
        return Ok(dev);
    }
    // A device can have an empty name. A script with an empty variable must not reach it.
    let named = |dev: &&StoredDevice| !selector.is_empty() && dev.name == selector;
    let matches: Vec<&StoredDevice> = devices.iter().filter(named).collect();
    match matches.as_slice() {
        [only] => Ok(only),
        [] => Err((
            crate::EXIT_INVALID_DEVICE,
            format!("Invalid device: {selector}"),
        )),
        _ => {
            let mut details = String::new();
            for dev in &matches {
                if writeln_dev(&mut details, dev).is_err() {
                    break;
                }
            }
            Err((
                crate::EXIT_INVALID_DEVICE,
                format!("Multiple devices matched `{selector}`; specify UDID instead:{details}"),
            ))
        }
    }
}

/// Inspect `<runtime_root>/Applications` and user bundle containers for `<bundle_id>`.
///
/// # Errors
/// Returns an error string when the bundle cannot be found or its `Info.plist` is invalid.
pub fn find_app_bundle(
    runtime: Option<&DiscoveredRuntime>,
    device_data_dir: &Path,
    bundle_id: &str,
) -> Result<AppBundleInfo, String> {
    let bundle_root = device_data_dir
        .join("Containers")
        .join("Bundle")
        .join("Application");
    if bundle_root.is_dir()
        && let Ok(containers) = fs::read_dir(&bundle_root)
    {
        for entry in containers.flatten() {
            let container_dir = entry.path();
            if let Some(found) = scan_app_dir(&container_dir, bundle_id, device_data_dir, false)? {
                return Ok(found);
            }
        }
    }
    if let Some(rt) = runtime {
        let sys_apps = rt.manifest.runtime_root.join("Applications");
        if let Some(found) = scan_app_dir(&sys_apps, bundle_id, device_data_dir, true)? {
            return Ok(found);
        }
    }
    Err(format!(
        "application `{bundle_id}` is not installed on simulator"
    ))
}

fn scan_app_dir(
    dir: &Path,
    target_bundle_id: &str,
    device_data_dir: &Path,
    is_system: bool,
) -> Result<Option<AppBundleInfo>, String> {
    if !dir.is_dir() {
        return Ok(None);
    }
    let entries =
        fs::read_dir(dir).map_err(|e| format!("read_dir `{}` failed: {e}", dir.display()))?;
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("app") && p.is_dir())
        .collect();
    dirs.sort();
    for app_dir in dirs {
        if let Ok((bid, exec_name)) = read_bundle_plist(&app_dir)
            && bid == target_bundle_id
        {
            let executable_path = app_dir.join(&exec_name);
            let data_dir = find_data_container_dir(device_data_dir, &bid);
            return Ok(Some(AppBundleInfo {
                bundle_id: bid,
                executable_name: exec_name,
                app_dir,
                executable_path,
                data_dir,
                is_system,
            }));
        }
    }
    Ok(None)
}

/// Resolve the real `containermanagerd` UUID data container when present, else `<bundle_id>`.
#[must_use]
pub fn find_data_container_dir(device_data_dir: &Path, target_bundle_id: &str) -> PathBuf {
    DataContainers::new(device_data_dir).resolve(target_bundle_id)
}

/// One listing's sorted scan. Stop at the first match and retain earlier entries for later apps.
pub(crate) struct DataContainers<'a> {
    pub(crate) device_data_dir: &'a Path,
    root: PathBuf,
    modified: Option<SystemTime>,
    remaining: std::vec::IntoIter<PathBuf>,
    by_id: HashMap<String, PathBuf>,
}

impl<'a> DataContainers<'a> {
    pub(crate) fn new(device_data_dir: &'a Path) -> Self {
        Self {
            device_data_dir,
            root: device_data_dir.join("Containers/Data/Application"),
            modified: None,
            remaining: Vec::new().into_iter(),
            by_id: HashMap::new(),
        }
    }

    pub(crate) fn resolve(&mut self, bundle_id: &str) -> PathBuf {
        // An install or uninstall can change the sorted candidates between apps.
        let modified = fs::metadata(&self.root).and_then(|m| m.modified()).ok();
        if self.modified.is_none() || self.modified != modified {
            let Ok(entries) = fs::read_dir(&self.root) else {
                return self.root.join(bundle_id);
            };
            let mut dirs: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
            dirs.sort();
            self.remaining = dirs.into_iter();
            self.by_id.clear();
            self.modified = modified;
        }
        if let Some(dir) = self.by_id.get(bundle_id) {
            return dir.clone();
        }
        for dir in self.remaining.by_ref() {
            if let Some(id) = data_container_id(&dir) {
                let matched = id == bundle_id;
                let first = self.by_id.entry(id).or_insert(dir);
                if matched {
                    return first.clone();
                }
            }
        }
        self.root.join(bundle_id)
    }
}

fn data_container_id(container_dir: &Path) -> Option<String> {
    let meta = container_dir.join(".com.apple.mobile_container_manager.metadata.plist");
    if !meta.is_file() {
        return None;
    }
    let plist::Value::Dictionary(mut dict) = read_app_plist(&meta).ok()? else {
        return None;
    };
    dict.remove("MCMMetadataIdentifier")?.into_string()
}

/// Binary plists seek between objects. Keep those seeks in memory for small app metadata.
pub(crate) fn read_app_plist(path: &Path) -> Result<plist::Value, plist::Error> {
    const MAX_BUFFER_BYTES: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    if fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_BUFFER_BYTES)
        && let Ok(file) = File::open(path)
        && file
            .take(MAX_BUFFER_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_ok()
        && bytes.len() as u64 <= MAX_BUFFER_BYTES
    {
        return plist::Value::from_reader(std::io::Cursor::new(bytes));
    }
    plist::Value::from_file(path)
}

/// Read `CFBundleIdentifier` and `CFBundleExecutable` from `<app_dir>/Info.plist` (binary or XML).
///
/// # Errors
/// Returns an error string when `Info.plist` is missing or lacks required bundle keys.
pub fn read_bundle_plist(app_dir: &Path) -> Result<(String, String), String> {
    let info_path = app_dir.join("Info.plist");
    let val = read_app_plist(&info_path)
        .map_err(|e| format!("read plist `{}` failed: {e}", info_path.display()))?;
    let dict = val
        .as_dictionary()
        .ok_or_else(|| format!("`{}` top-level is not a dictionary", info_path.display()))?;
    let bid = dict
        .get("CFBundleIdentifier")
        .and_then(plist::Value::as_string)
        .ok_or_else(|| format!("`{}` missing CFBundleIdentifier", info_path.display()))?
        .to_owned();
    let exec_name = dict
        .get("CFBundleExecutable")
        .and_then(plist::Value::as_string)
        .map(str::to_owned)
        .or_else(|| {
            app_dir
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
        })
        .ok_or_else(|| format!("`{}` missing CFBundleExecutable", info_path.display()))?;
    Ok((bid, exec_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_uppercase_rfc4122_uuid_and_recursively_resolves_devices() {
        let Ok(u1) = generate_uuid_v4_upper() else {
            panic!("uuid generation failed");
        };
        assert_eq!(u1.len(), 36);
        assert_eq!(u1.as_bytes().get(14), Some(&b'4'));
        let devices = vec![StoredDevice {
            udid: u1.clone(),
            name: "Test Phone".to_owned(),
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-17e".to_owned(),
            runtime_identifier: "com.apple.CoreSimulator.SimRuntime.iOS-26-5".to_owned(),
            created_at_epoch_s: 1,
            last_booted_at: None,
        }];
        assert!(resolve_device(&devices, &[false], "booted").is_err());
        assert_eq!(
            resolve_device(&devices, &[true], "booted").map(|d| d.udid.as_str()),
            Ok(u1.as_str())
        );
        assert_eq!(
            resolve_device(&devices, &[false], "Test Phone").map(|d| d.udid.as_str()),
            Ok(u1.as_str())
        );
        let empty_err =
            resolve_runtime_in_dir(&[], None, Path::new("/tmp/xsim-rt-missing")).unwrap_err();
        assert!(empty_err.contains("/tmp/xsim-rt-missing"), "{empty_err}");
        assert!(
            empty_err.contains("xtoolbox apple download <ver> --kind simulator"),
            "{empty_err}"
        );
        assert!(
            empty_err.contains("xsim simctl runtime add <dmg>"),
            "{empty_err}"
        );
        assert!(
            empty_err.contains("xtoolbox simctl runtime add <dmg>"),
            "{empty_err}"
        );
    }

    #[test]
    fn parses_xml_and_binary_app_info_plist() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let app_dir = PathBuf::from(format!("/tmp/xsim-simctl-plist-{nanos}.app"));
        assert!(fs::create_dir_all(&app_dir).is_ok());

        let mut dict = plist::Dictionary::new();
        dict.insert(
            "CFBundleIdentifier".to_owned(),
            plist::Value::String("com.apple.Preferences".to_owned()),
        );
        dict.insert(
            "CFBundleExecutable".to_owned(),
            plist::Value::String("Preferences".to_owned()),
        );
        assert!(
            plist::Value::Dictionary(dict)
                .to_file_binary(app_dir.join("Info.plist"))
                .is_ok()
        );
        let parsed = read_bundle_plist(&app_dir);
        assert_eq!(
            parsed,
            Ok(("com.apple.Preferences".to_owned(), "Preferences".to_owned()))
        );
        assert!(fs::remove_dir_all(&app_dir).is_ok());
    }

    #[test]
    fn resolves_mcm_metadata_data_container_uuid_before_fallback() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let data_dir = PathBuf::from(format!("/tmp/xsim-simctl-mcm-{nanos}"));
        let uuid_dir =
            data_dir.join("Containers/Data/Application/11111111-2222-4333-8444-555555555555");
        assert!(fs::create_dir_all(&uuid_dir).is_ok());

        let mut meta = plist::Dictionary::new();
        meta.insert(
            "MCMMetadataIdentifier".to_owned(),
            plist::Value::String("dev.stackflip.HelloSwiftUI".to_owned()),
        );
        assert!(
            plist::Value::Dictionary(meta)
                .to_file_binary(uuid_dir.join(".com.apple.mobile_container_manager.metadata.plist"))
                .is_ok()
        );

        assert_eq!(
            find_data_container_dir(&data_dir, "dev.stackflip.HelloSwiftUI"),
            uuid_dir
        );
        assert_eq!(
            find_data_container_dir(&data_dir, "dev.stackflip.Missing"),
            data_dir.join("Containers/Data/Application/dev.stackflip.Missing")
        );
        assert!(fs::remove_dir_all(&data_dir).is_ok());
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "isolated temporary test fixture")]
    fn listing_reuses_sorted_matches_and_refreshes_after_container_changes() {
        let data = std::env::temp_dir().join(generate_uuid_v4_upper().unwrap());
        let root = data.join("Containers/Data/Application");
        let metadata = ".com.apple.mobile_container_manager.metadata.plist";
        for name in ["b", "c", "d", "e", "f"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        fs::write(root.join("b").join(metadata), b"broken").unwrap();
        for (name, id) in [("d", "one"), ("e", "one"), ("f", "two")] {
            let mut dict = plist::Dictionary::new();
            dict.insert("MCMMetadataIdentifier".into(), id.into());
            plist::Value::Dictionary(dict)
                .to_file_xml(root.join(name).join(metadata))
                .unwrap();
        }
        std::os::unix::fs::symlink(root.join("e"), root.join("a")).unwrap();
        let mut index = DataContainers::new(&data);
        assert_eq!(index.resolve("one"), root.join("a"));
        assert_eq!(index.remaining.len(), 5);
        assert_eq!(index.resolve("two"), root.join("f"));
        assert_eq!(index.resolve("one"), root.join("a"));
        assert_eq!(index.resolve("absent"), root.join("absent"));
        assert_eq!(index.remaining.len(), 0);

        // Force distinct timestamps even on filesystems with coarse clocks.
        fs::remove_file(root.join("a")).unwrap();
        File::open(&root).unwrap().set_modified(UNIX_EPOCH).unwrap();
        assert_eq!(index.resolve("one"), root.join("d"));
        fs::rename(root.join("e"), root.join("a")).unwrap();
        assert_eq!(index.resolve("one"), root.join("a"));
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn keeps_host_logs_and_gpud_cache_outside_container_session_dir() {
        let paths = XsimPaths {
            apple_store: PathBuf::from("/tmp/apple"),
            runtimes_dir: PathBuf::from("/tmp/runtimes"),
            state_dir: PathBuf::from("/tmp/state"),
        };
        let layout = device_layout(&paths, "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE");
        assert!(layout.host_logs_dir.starts_with(&layout.device_dir));
        assert!(layout.gpud_cache_dir.starts_with(&layout.device_dir));
        assert!(!layout.host_logs_dir.starts_with(&layout.session_dir));
        assert!(!layout.gpud_cache_dir.starts_with(&layout.session_dir));
    }

    #[test]
    fn session_record_deserializes_legacy_json_without_standby_fields() {
        let legacy = r#"{
            "udid": "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE",
            "engine": "podman",
            "container_name": "xsim-simctl-sim-aaaaaaaa",
            "gpud_pid": 11,
            "serve_pid": 22,
            "power_pid": 33,
            "socket_dir": "/tmp/s",
            "session_dir": "/tmp/sess"
        }"#;
        let rec: SessionRecord = serde_json::from_str(legacy).unwrap();
        assert_eq!(rec.container_pid, None);
        assert_eq!(rec.container_starttime, None);
        assert_eq!(rec.cgroup_freeze_path, None);
        assert!(!rec.standby);
    }

    #[test]
    fn device_set_deserializes_legacy_json_without_pairs_field() {
        let legacy = r#"{"schema":"xsim.deviceset.v1","devices":[]}"#;
        let set: DeviceSet = serde_json::from_str(legacy).unwrap();
        assert_eq!(set.devices.len(), 0);
        assert_eq!(set.pairs.len(), 0);
    }

    #[test]
    fn lock_file_writes_pid_and_reports_contention_with_holder_pid() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = PathBuf::from(format!("/tmp/xsim-lock-{}-{nanos}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join(".device_set.lock");
        let guard = lock_file(&lock_path).unwrap();
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap().trim(),
            process::id().to_string()
        );

        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let mut notices = Vec::new();
            let g2 = lock_file_with_notice(&lock_path, |msg| {
                notices.push(msg.to_owned());
                if tx.send(()).is_err() {}
            })
            .unwrap();
            drop(g2);
            notices
        });
        assert!(rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok());
        drop(guard);
        let notices = waiter.join().unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("waiting for lock "), "{notices:?}");
        assert!(
            notices[0].contains(&format!("(held by PID {})...", process::id())),
            "{notices:?}"
        );
        assert!(fs::remove_dir_all(&dir).is_ok());
    }
}
