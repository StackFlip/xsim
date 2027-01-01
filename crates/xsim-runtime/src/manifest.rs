//! Prepared iOS runtime manifest discovery, detached OCI launch specs, and `spawn` argv builders.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::guest_abi::{AbiGuestArch, AbiHostArch};
use crate::translations::RECORDED;
use crate::{
    CONTAINER_CORESIM_MOUNT, CONTAINER_OVERLAY_MOUNT, CONTAINER_PREFIX_MOUNT,
    CONTAINER_PREPARED_MOUNT, CONTAINER_RUNTIME_MOUNT, CONTAINER_SESSION_MOUNT,
    CONTAINER_SOCKET_MOUNT, ContainerEngine, RuntimeSpecError,
};

/// Default container UID matching `oci/Runtime.Containerfile` (`xsim`).
pub const DEFAULT_CONTAINER_UID: u32 = 1000;
/// Default container GID matching `oci/Runtime.Containerfile` (`xsim`).
pub const DEFAULT_CONTAINER_GID: u32 = 1000;
/// Default per-device container memory ceiling (`4 GiB`).
pub const DEFAULT_CONTAINER_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Default per-device soft memory reservation (`3 GiB`).
pub const DEFAULT_CONTAINER_MEMORY_RESERVATION_BYTES: u64 = 3 * 1024 * 1024 * 1024;
/// Default per-device CPU quota in millicores (`4.000` vCPUs).
pub const DEFAULT_CONTAINER_CPU_MILLICORES: u32 = 4_000;
/// Default per-device `/dev/shm` size (`2 GiB`).
pub const DEFAULT_CONTAINER_SHM_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Default per-device PID ceiling.
pub const DEFAULT_CONTAINER_PIDS_LIMIT: u32 = 8_192;
/// Default cgroup block-I/O relative weight (`10..=1000`).
pub const DEFAULT_CONTAINER_BLKIO_WEIGHT: u16 = 500;
/// Default soft/hard `RLIMIT_NOFILE` passed to Docker (`Darling` `mldr` scales sockets up to `16384`).
pub const DEFAULT_CONTAINER_NOFILE_LIMIT: u64 = 65_536;
/// Minimum valid `RLIMIT_NOFILE` override (`Darling` `socket_bitmap` cap).
pub const MIN_CONTAINER_NOFILE_LIMIT: u64 = 16_384;
/// Minimum valid memory ceiling (`256 MiB`).
const MIN_CONTAINER_MEMORY_BYTES: u64 = 256 * 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;

/// Parse `MemTotal:` from `/proc/meminfo` contents into bytes.
#[must_use]
pub fn parse_proc_meminfo_total_bytes(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let mut parts = line.split_whitespace();
    let value: u64 = parts.next()?.parse().ok()?;
    let multiplier = match parts.next() {
        Some(unit) if unit.eq_ignore_ascii_case("kb") => 1024,
        None => 1,
        Some(_) => return None,
    };
    value.checked_mul(multiplier)
}

/// Read the host's total physical RAM from `/proc/meminfo`, when available.
#[must_use]
pub fn detect_host_total_memory_bytes() -> Option<u64> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    parse_proc_meminfo_total_bytes(&text)
}

/// Query the logical CPUs available to this process.
#[must_use]
pub fn detect_host_cpu_count() -> Option<u32> {
    std::thread::available_parallelism()
        .ok()
        .and_then(|n| u32::try_from(n.get()).ok())
}

/// Leave one or two CPUs for host services and cap each device at 12 CPUs.
#[must_use]
pub fn adaptive_container_cpu_millicores(host_cpus: Option<u32>) -> u32 {
    match host_cpus {
        None | Some(0..=4) => DEFAULT_CONTAINER_CPU_MILLICORES,
        Some(c @ 5..=7) => (c - 1) * 1_000,
        Some(c) => (c - 2).clamp(6, 12) * 1_000,
    }
}

/// Pick `(memory_limit, memory_reservation)` bytes for one device container from host RAM.
///
/// Allow 1 GiB for reserved memory missing from Linux `MemTotal` on nominal 16/12/8 GiB hosts.
/// `>= 15 GiB` gets `(8, 6)` GiB, `11..15 GiB` gets `(6, 4)`, `7..11 GiB` gets `(4, 3)`, and
/// smaller hosts get half of RAM (at least `2 GiB`). Unknown RAM keeps the `4/3 GiB` defaults.
#[must_use]
pub fn adaptive_container_memory_caps(host_total_ram: Option<u64>) -> (u64, u64) {
    let Some(host) = host_total_ram else {
        return (
            DEFAULT_CONTAINER_MEMORY_BYTES,
            DEFAULT_CONTAINER_MEMORY_RESERVATION_BYTES,
        );
    };
    match host {
        h if h >= 15 * GIB => (8 * GIB, 6 * GIB),
        h if h >= 11 * GIB => (6 * GIB, 4 * GIB),
        h if h >= 7 * GIB => (4 * GIB, 3 * GIB),
        h => {
            let mem = (2 * GIB).max(h / 2).max(MIN_CONTAINER_MEMORY_BYTES);
            let reservation = (1536 * MIB).max(mem / 4 * 3).min(mem);
            (mem, reservation)
        }
    }
}
/// Minimum valid `/dev/shm` size (`64 MiB`).
const MIN_CONTAINER_SHM_BYTES: u64 = 64 * 1024 * 1024;

/// Embedded `in_container_boot.py` entrypoint staged cleanly alongside device sessions.
pub const EMBEDDED_IN_CONTAINER_BOOT_PY: &str =
    include_str!("../../../runtime/in_container_boot.py");
// Keep the inline OCI boot script within its 64 KiB budget.
const _: () = assert!(EMBEDDED_IN_CONTAINER_BOOT_PY.len() <= 65_536);

/// Embedded readiness and SHM sampling companion imported by `in_container_boot.py`.
pub const EMBEDDED_IN_CONTAINER_BOOT_READINESS_PY: &str =
    include_str!("../../../runtime/in_container_boot_readiness.py");

const _: () = assert!(
    EMBEDDED_IN_CONTAINER_BOOT_READINESS_PY.len() <= 65_536,
    "in_container_boot_readiness.py exceeds clippy::large_include_file threshold"
);

/// In-container path where `in_container_boot_readiness.py` is bind-mounted read-only when external.
pub const CONTAINER_BOOT_READINESS_MOUNT: &str =
    "/usr/local/libexec/xsim/in_container_boot_readiness.py";

/// Reports whether `SELinux` enforces its policy.
pub(crate) const SELINUX_ENFORCE: &str = "/sys/fs/selinux/enforce";

/// In-container read-only mount point for staged `dyld_sim_shared_cache` files.
pub const CONTAINER_DYLD_CACHE_MOUNT: &str = "/var/lib/xsim/dyld-cache";
/// In-container mount point of the recording in the dyld cache, see [`crate::CacheTranslations`].
const CONTAINER_RECORDED_MOUNT: &str = "/var/lib/xsim/dyld-cache/recorded";
/// In-container path where `in_container_boot.py` is bind-mounted read-only.
pub const CONTAINER_BOOT_SCRIPT_MOUNT: &str = "/usr/local/libexec/xsim/in_container_boot.py";

/// CoreSimulator host directory & device profile metadata recorded in `prepared-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreSimMeta {
    pub coresim_root: PathBuf,
    #[serde(default)]
    pub coresimulator_version: Option<String>,
    pub device_type_name: String,
    #[serde(default)]
    pub model_identifier: Option<String>,
}

/// Optional extracted `dyld_sim_shared_cache` directory recorded in `prepared-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DyldCacheMeta {
    pub path: PathBuf,
    #[serde(default)]
    pub verified_against_runtime: Option<CacheMatch>,
    /// The libraries in the cache that come from the runtime image. Empty when it holds stand-ins.
    #[serde(default)]
    pub host_libraries: BTreeMap<String, HostLibrary>,
}

/// How the cache names a library of the image, and the UUID that tells whether an image has the same one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLibrary {
    #[serde(flatten)]
    pub file: LibraryIdentity,
    pub uuid: String,
}

/// Libraries of the runtime that the shared cache was compared with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMatch {
    #[serde(default)]
    pub checked: BTreeMap<String, LibraryIdentity>,
}

/// How `dyld` recognizes the file that a cached library was made from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryIdentity {
    pub inode: u64,
    pub mtime: i64,
}

/// Launchd catalog + entitlements hashes recorded in `prepared-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogMeta {
    pub catalog_sha256: String,
    pub entitlements_sha256: String,
}

/// Overlay directory location recorded in `prepared-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlayMeta {
    pub overlay_dir: PathBuf,
}

/// Bridge binary metadata recorded under `bridges` in `prepared-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgePathMeta {
    pub path: PathBuf,
}

/// Prepared host/guest bridge binaries recorded in `prepared-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgesMeta {
    #[serde(default)]
    pub iokit_power_bridge: Option<BridgePathMeta>,
    #[serde(default)]
    pub appctl: Option<BridgePathMeta>,
    #[serde(default)]
    pub audio_host_sim: Option<BridgePathMeta>,
}

/// Subset of `prepared-manifest.json` required for OCI runtime discovery and session boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedRuntimeManifest {
    pub schema: String,
    pub engine: String,
    pub image: String,
    pub runtime_root: PathBuf,
    pub runtime_version: String,
    pub runtime_build: String,
    /// Architecture of the simulator's programs. Manifests written before ARM64 support do not name it.
    #[serde(default = "default_simulator_arch")]
    pub simulator_arch: AbiGuestArch,
    #[serde(default)]
    pub launchd_sim_sha256: Option<String>,
    #[serde(default)]
    pub ro_hash_index_sha256: Option<String>,
    pub coresim: CoreSimMeta,
    #[serde(default)]
    pub dyld_cache: Option<DyldCacheMeta>,
    pub catalog: CatalogMeta,
    pub overlay: OverlayMeta,
    #[serde(default)]
    pub bridges: Option<BridgesMeta>,
}

const fn default_simulator_arch() -> AbiGuestArch {
    AbiGuestArch::X86_64
}

/// Shown for a runtime with [`PreparedRuntimeManifest::has_stale_dyld_cache`].
pub const STALE_CACHE_HINT: &str = "The files of a runtime were moved or copied, so its shared library cache no longer matches them. Its simulators start slower and need more memory. Build the cache again with `xsim setup --refresh-runtimes`. This does not need the DMG.";

impl PreparedRuntimeManifest {
    /// Whether `dyld` refuses the shared cache because the runtime's files are not the ones it was made from.
    ///
    /// `dyld` compares the inode number and modification time of every library. A copy, or a move to another
    /// disk, changes the numbers. Then each program loads and keeps its own copy of the system libraries.
    #[must_use]
    pub fn has_stale_dyld_cache(&self) -> bool {
        let checked = self
            .dyld_cache
            .as_ref()
            .and_then(|cache| cache.verified_against_runtime.as_ref());
        checked.is_some_and(|matched| {
            matched.checked.iter().any(|(library, expected)| {
                // A missing library is a damaged runtime, which a new cache does not repair.
                fs::metadata(self.runtime_root.join(library.trim_start_matches('/'))).is_ok_and(
                    |file| (file.ino(), file.mtime()) != (expected.inode, expected.mtime),
                )
            })
        })
    }

    /// Read and validate `prepared-manifest.json`.
    ///
    /// # Errors
    /// Returns a diagnostic message on I/O, JSON, or schema validation errors.
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("read `{}` failed: {e}", path.display()))?;
        let parsed: Self = serde_json::from_str(&text)
            .map_err(|e| format!("parse `{}` failed: {e}", path.display()))?;
        if parsed.runtime_version.trim().is_empty() || parsed.runtime_build.trim().is_empty() {
            return Err(format!(
                "manifest `{}` has empty runtime_version/runtime_build",
                path.display()
            ));
        }
        Ok(parsed)
    }
}

/// Discovered prepared iOS simulator runtime under `XSIM_RUNTIMES_DIR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredRuntime {
    pub runtime_identifier: String,
    pub runtime_name: String,
    pub version: String,
    pub build_version: String,
    pub device_type_identifier: String,
    pub device_type_name: String,
    pub product_family: String,
    pub prepared_dir: PathBuf,
    pub manifest: PreparedRuntimeManifest,
}

/// Canonical Apple runtime identifier string (`com.apple.CoreSimulator.SimRuntime.iOS-26-5`).
#[must_use]
pub fn runtime_identifier_for_version(version: &str) -> String {
    let dashed = version.trim().replace('.', "-");
    format!("com.apple.CoreSimulator.SimRuntime.iOS-{dashed}")
}

/// Canonical Apple device-type identifier (`com.apple.CoreSimulator.SimDeviceType.iPhone-17e`).
#[must_use]
pub fn device_type_identifier_for_name(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    format!("com.apple.CoreSimulator.SimDeviceType.{slug}")
}

fn infer_product_family(device_type_name: &str) -> &'static str {
    let lower = device_type_name.to_ascii_lowercase();
    if lower.contains("ipad") {
        "iPad"
    } else if lower.contains("watch") {
        "Apple Watch"
    } else if lower.contains("apple tv") {
        "Apple TV"
    } else {
        "iPhone"
    }
}

/// Scan `runtimes_dir` directly, 1 level deep (`<dir>`), and 2 levels deep (`<platform>/<ver>`)
/// for `prepared-manifest.json`.
///
/// # Errors
/// Returns an error string when directory enumeration, symlink resolution, or manifest parsing fails.
pub fn discover_prepared_runtimes(runtimes_dir: &Path) -> Result<Vec<DiscoveredRuntime>, String> {
    match fs::symlink_metadata(runtimes_dir) {
        Ok(meta) if meta.file_type().is_symlink() && !runtimes_dir.exists() => {
            return Err(format!(
                "broken runtime root symlink `{}`",
                runtimes_dir.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(format!(
                "inspect `{}` failed: {err}",
                runtimes_dir.display()
            ));
        }
    }
    let candidates = collect_prepared_manifest_dirs(runtimes_dir)?;
    let mut runtimes = Vec::with_capacity(candidates.len());
    let mut seen_dirs = std::collections::BTreeSet::new();
    for prepared_dir in candidates {
        let resolved_dir = prepared_dir
            .canonicalize()
            .unwrap_or_else(|_| prepared_dir.clone());
        if !seen_dirs.insert(resolved_dir.clone()) {
            continue;
        }
        let manifest =
            PreparedRuntimeManifest::from_file(&resolved_dir.join("prepared-manifest.json"))?;
        let version = manifest.runtime_version.clone();
        let runtime_id = runtime_identifier_for_version(&version);
        let dt_name = manifest.coresim.device_type_name.clone();
        let dt_id = device_type_identifier_for_name(&dt_name);
        let product_family = infer_product_family(&dt_name).to_owned();
        runtimes.push(DiscoveredRuntime {
            runtime_identifier: runtime_id,
            runtime_name: format!("iOS {version}"),
            version,
            build_version: manifest.runtime_build.clone(),
            device_type_identifier: dt_id,
            device_type_name: dt_name,
            product_family,
            prepared_dir: resolved_dir,
            manifest,
        });
    }
    runtimes.sort_by(|a, b| a.runtime_identifier.cmp(&b.runtime_identifier));
    runtimes.dedup_by(|a, b| a.runtime_identifier == b.runtime_identifier);
    Ok(runtimes)
}

/// Verify `runtimes_dir` exists and contains no incomplete prepared runtime directories
/// lacking `prepared-manifest.json` before destructive cleanup (`simctl delete unavailable`).
///
/// # Errors
/// Returns an error string when `runtimes_dir` is missing, unreadable, or incomplete.
pub fn ensure_runtimes_dir_complete_for_pruning(runtimes_dir: &Path) -> Result<(), String> {
    if !runtimes_dir.is_dir() {
        return Err(format!(
            "refusing `simctl delete unavailable`: XSIM_RUNTIMES_DIR `{}` is unavailable or not a directory",
            runtimes_dir.display()
        ));
    }
    check_no_incomplete_runtime_subdirs(runtimes_dir, 0)
}

fn check_no_incomplete_runtime_subdirs(dir: &Path, depth: u8) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("read_dir `{}` failed: {e}", dir.display()))?;
    for entry_res in entries {
        let entry =
            entry_res.map_err(|e| format!("read_dir `{}` entry failed: {e}", dir.display()))?;
        if depth == 0 && entry.file_name() == "lost+found" {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() || has_manifest_entry(&path) {
            continue;
        }
        if looks_like_incomplete_runtime_dir(&path) {
            return Err(format!(
                "refusing `simctl delete unavailable`: incomplete runtime directory `{}` lacks prepared-manifest.json",
                path.display()
            ));
        }
        if depth == 0 {
            check_no_incomplete_runtime_subdirs(&path, 1)?;
        }
    }
    Ok(())
}

fn looks_like_incomplete_runtime_dir(dir: &Path) -> bool {
    ["RuntimeRoot", "overlay", "bridges", "catalog"]
        .iter()
        .any(|marker| dir.join(marker).exists())
}

fn has_manifest_entry(dir: &Path) -> bool {
    dir.join("prepared-manifest.json")
        .symlink_metadata()
        .is_ok()
}

fn is_broken_symlink(path: &Path) -> Result<bool, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("inspect `{}` failed: {e}", path.display()))?;
    Ok(meta.file_type().is_symlink() && !path.exists())
}

fn collect_prepared_manifest_dirs(runtimes_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut candidates = Vec::new();
    if has_manifest_entry(runtimes_dir) {
        candidates.push(runtimes_dir.to_path_buf());
    }
    let entries = fs::read_dir(runtimes_dir)
        .map_err(|e| format!("read_dir `{}` failed: {e}", runtimes_dir.display()))?;
    for entry_res in entries {
        let entry = entry_res
            .map_err(|e| format!("read_dir `{}` entry failed: {e}", runtimes_dir.display()))?;
        // An ext4 mount root can contain a root-only recovery directory.
        if entry.file_name() == "lost+found" {
            continue;
        }
        // Active or interrupted imports are invisible until the final rename.
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".staging-")
        {
            continue;
        }
        let dir = entry.path();
        if is_broken_symlink(&dir)? {
            return Err(format!("broken runtime symlink `{}`", dir.display()));
        }
        if !dir.is_dir() {
            continue;
        }
        if has_manifest_entry(&dir) {
            candidates.push(dir);
            continue;
        }
        collect_nested_manifest_dirs(&dir, &mut candidates)?;
    }
    candidates.sort();
    Ok(candidates)
}

fn collect_nested_manifest_dirs(
    platform_dir: &Path,
    candidates: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let entries = fs::read_dir(platform_dir)
        .map_err(|e| format!("read_dir `{}` failed: {e}", platform_dir.display()))?;
    for entry_res in entries {
        let entry = entry_res
            .map_err(|e| format!("read_dir `{}` entry failed: {e}", platform_dir.display()))?;
        // Active or interrupted imports are invisible until the final rename.
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".staging-")
        {
            continue;
        }
        let sub = entry.path();
        if is_broken_symlink(&sub)? {
            return Err(format!("broken runtime symlink `{}`", sub.display()));
        }
        if sub.is_dir() && has_manifest_entry(&sub) {
            candidates.push(sub);
        }
    }
    Ok(())
}

/// Container-internal UID/GID identity inside the OCI simulator container.
///
/// Docker (and non-`keep-id` launches) enforce strictly non-root UID/GID (`uid > 0 && gid > 0`).
/// Rootless Podman with `--userns=keep-id` may use container-local `0:0` (mapped to an
/// unprivileged host subuid) so `in_container_boot.py` and `bootstrap-host-rendezvous` can
/// drop privileges to host-mapped `1000:1000` (`--userns=keep-id`) without running as host root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerUidGid {
    pub uid: u32,
    pub gid: u32,
}

impl ContainerUidGid {
    /// Container-local bootstrap identity (`0:0`) permitted strictly inside rootless `--userns=keep-id`.
    #[must_use]
    pub const fn rootless_keep_id_bootstrap() -> Self {
        Self { uid: 0, gid: 0 }
    }

    /// Select a non-root Docker identity from the caller's UID and group memberships.
    #[must_use]
    pub fn from_host_non_root() -> Self {
        let uid = rustix::process::getuid().as_raw();
        let gid = rustix::process::getgid().as_raw();
        let groups = rustix::process::getgroups();
        Self {
            uid: if uid == 0 { DEFAULT_CONTAINER_UID } else { uid },
            gid: if gid == 0 { DEFAULT_CONTAINER_GID } else { gid },
        }
        .docker_identity(groups.iter().flatten().map(|group| group.as_raw()))
    }

    // Images before Preview 4 start only as 1000:1000. Some installers
    // assign that group to autologin. Only select it for an existing member.
    fn docker_identity(self, groups: impl IntoIterator<Item = u32>) -> Self {
        if self.uid == DEFAULT_CONTAINER_UID
            && groups.into_iter().any(|gid| gid == DEFAULT_CONTAINER_GID)
        {
            Self::default()
        } else {
            self
        }
    }

    /// Whether the image's own account files lack this user. Darling refuses to start without a name.
    #[must_use]
    pub const fn needs_account(self) -> bool {
        self.uid != 0 && self.uid != DEFAULT_CONTAINER_UID
    }

    /// Maps the host user to this identity, so that the container sees `1000:1000`, the user the
    /// image is built for, whatever ID the host user has.
    fn keep_id_argument(self) -> String {
        if self.uid == 0 {
            return "--userns=keep-id".to_owned();
        }
        format!("--userns=keep-id:uid={},gid={}", self.uid, self.gid)
    }

    fn validate(self) -> Result<(), String> {
        if self.uid == 0 || self.gid == 0 {
            return Err(format!(
                "refusing root container uid:gid {}:{} (non-root required without --userns=keep-id)",
                self.uid, self.gid
            ));
        }
        Ok(())
    }
}

impl Default for ContainerUidGid {
    fn default() -> Self {
        Self {
            uid: DEFAULT_CONTAINER_UID,
            gid: DEFAULT_CONTAINER_GID,
        }
    }
}

/// Seccomp and MAC confinement posture for OCI simulator containers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ContainerSeccompPosture {
    /// Use the engine's built-in default seccomp filter (never `unconfined`).
    #[default]
    EngineDefault,
    /// Enforce an explicit seccomp profile JSON file on the host (`--security-opt seccomp=<path>`).
    CustomProfile(PathBuf),
    /// Explicit diagnostic escape hatch; emits `seccomp=unconfined` and is disabled by default.
    UnconfinedDebug,
}

/// Podman user namespace mapping mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PodmanUsernsMode {
    /// Emit `--userns=keep-id` so rootless Podman maps the host UID cleanly (ADR-0002).
    KeepId,
    /// Omit `--userns=keep-id` (for Docker or non-keep-id configurations).
    EngineDefault,
}

/// Container MAC (`AppArmor`) posture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MacPosture {
    /// Rely on the OCI engine's default MAC policy.
    #[default]
    EngineDefault,
    /// Explicitly pass `--security-opt apparmor=unconfined`.
    AppArmorUnconfined,
}

/// Container labeling is independent of the engine's `AppArmor` profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelinuxPosture {
    #[default]
    EngineDefault,
    /// Opt the Darling boot container out of `SELinux` labeling on enforcing hosts.
    LabelDisabled,
}

/// Container networking namespace mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ContainerNetworkMode {
    /// Share the host network namespace (`--network=host`) so guest `127.0.0.1` matches host loopback.
    Host,
    /// Use Podman's isolated netns with `pasta` forwarding host TCP loopback ports into `127.0.0.1`
    /// (`--network=pasta:-T,auto,-t,none,-u,none`) without sharing host `/sys` mounts.
    PastaLoopback,
    /// Use Podman's isolated `pasta` netns with host loopback forwarding and gateway mapping disabled
    /// (`--network=pasta:-T,none,-U,none,-t,none,-u,none,--no-map-gw`).
    PastaIsolated,
    /// Use the OCI engine's default isolated network (`slirp4netns` / Docker bridge).
    #[default]
    EngineDefault,
}

/// Container isolation, capability drop/add, and namespace posture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerIsolationProfile {
    pub identity: ContainerUidGid,
    pub userns: PodmanUsernsMode,
    pub drop_all_caps: bool,
    pub added_caps: Vec<String>,
    pub fuse_device: bool,
    pub no_new_privileges: bool,
    pub seccomp: ContainerSeccompPosture,
    pub mac: MacPosture,
    pub selinux: SelinuxPosture,
    pub network: ContainerNetworkMode,
}

impl ContainerIsolationProfile {
    /// Construct ADR-0002-aligned defaults for `Podman` (`1000:1000`, mapped to the host user
    /// so guest apps run unprivileged and files stay owned by that user) or `Docker`
    /// (non-root host UID and an authorized host group), isolated from host loopback by default.
    #[must_use]
    pub fn for_engine(engine: ContainerEngine) -> Self {
        let identity = match engine {
            ContainerEngine::Podman => ContainerUidGid::default(),
            ContainerEngine::Docker => ContainerUidGid::from_host_non_root(),
        };
        Self::for_engine_with_uid(engine, identity)
    }

    /// Construct ADR-0002-aligned defaults for `engine` using explicit `identity`.
    ///
    /// Keeps `no_new_privileges: false` so setuid `/usr/bin/darling` (`chmod 4755`) can establish
    /// Darling namespaces and drop privileges to the non-root user before starting `launchd_sim`,
    /// while `--cap-drop ALL` + minimal Darling startup capabilities (`SYS_ADMIN`, `SYS_CHROOT`,
    /// `SYS_PTRACE`, `CHOWN`, `DAC_OVERRIDE`, `FOWNER`, `SETUID`, `SETGID`) and isolated default
    /// networking keep guest apps unprivileged and cut off from host loopback.
    #[must_use]
    pub fn for_engine_with_uid(engine: ContainerEngine, identity: ContainerUidGid) -> Self {
        match engine {
            ContainerEngine::Podman => Self {
                identity,
                userns: PodmanUsernsMode::KeepId,
                drop_all_caps: true,
                added_caps: vec![
                    "SYS_ADMIN".to_owned(),
                    "SYS_CHROOT".to_owned(),
                    "SYS_PTRACE".to_owned(),
                    "SETUID".to_owned(),
                    "SETGID".to_owned(),
                    "CHOWN".to_owned(),
                    "DAC_OVERRIDE".to_owned(),
                    "FOWNER".to_owned(),
                ],
                fuse_device: true,
                no_new_privileges: false,
                seccomp: ContainerSeccompPosture::EngineDefault,
                mac: MacPosture::EngineDefault,
                selinux: SelinuxPosture::EngineDefault,
                network: ContainerNetworkMode::PastaIsolated,
            },
            ContainerEngine::Docker => Self {
                identity,
                userns: PodmanUsernsMode::EngineDefault,
                drop_all_caps: true,
                added_caps: vec![
                    "SYS_ADMIN".to_owned(),
                    "SYS_CHROOT".to_owned(),
                    "SYS_PTRACE".to_owned(),
                    "SETUID".to_owned(),
                    "SETGID".to_owned(),
                    "CHOWN".to_owned(),
                    "DAC_OVERRIDE".to_owned(),
                    "FOWNER".to_owned(),
                ],
                fuse_device: true,
                no_new_privileges: false,
                seccomp: ContainerSeccompPosture::EngineDefault,
                mac: MacPosture::AppArmorUnconfined,
                selinux: SelinuxPosture::EngineDefault,
                network: ContainerNetworkMode::EngineDefault,
            },
        }
    }

    /// Append the engine options of this profile.
    pub(crate) fn push_flags(&self, engine: ContainerEngine, argv: &mut Vec<String>) {
        match self.network {
            ContainerNetworkMode::Host => argv.push("--network=host".to_owned()),
            ContainerNetworkMode::PastaLoopback if engine == ContainerEngine::Podman => {
                argv.push("--network=pasta:-T,auto,-t,none,-u,none".to_owned());
            }
            ContainerNetworkMode::PastaIsolated if engine == ContainerEngine::Podman => {
                argv.push("--network=pasta:-T,none,-U,none,-t,none,-u,none,--no-map-gw".to_owned());
            }
            ContainerNetworkMode::PastaLoopback
            | ContainerNetworkMode::PastaIsolated
            | ContainerNetworkMode::EngineDefault => {}
        }
        if engine == ContainerEngine::Podman && self.userns == PodmanUsernsMode::KeepId {
            argv.push(self.identity.keep_id_argument());
        }
        argv.push("--user".to_owned());
        argv.push(format!("{}:{}", self.identity.uid, self.identity.gid));
        if self.fuse_device {
            argv.push("--device".to_owned());
            argv.push("/dev/fuse".to_owned());
        }
        if self.drop_all_caps {
            argv.push("--cap-drop".to_owned());
            argv.push("ALL".to_owned());
        }
        for cap in &self.added_caps {
            argv.push("--cap-add".to_owned());
            argv.push(cap.clone());
        }
        if self.no_new_privileges {
            argv.push("--security-opt".to_owned());
            argv.push("no-new-privileges:true".to_owned());
        }
        if self.mac == MacPosture::AppArmorUnconfined {
            argv.push("--security-opt".to_owned());
            argv.push("apparmor=unconfined".to_owned());
        }
        if self.selinux == SelinuxPosture::LabelDisabled {
            argv.push("--security-opt".to_owned());
            argv.push("label=disable".to_owned());
        }
        match &self.seccomp {
            ContainerSeccompPosture::EngineDefault => {}
            ContainerSeccompPosture::CustomProfile(path) => {
                argv.push("--security-opt".to_owned());
                argv.push(format!("seccomp={}", path.display()));
            }
            ContainerSeccompPosture::UnconfinedDebug => {
                argv.push("--security-opt".to_owned());
                argv.push("seccomp=unconfined".to_owned());
            }
        }
    }

    pub(crate) fn configure_selinux(&mut self, enforce: &Path) {
        // The container domain cannot mount Darling's procfs or connect to host mDNS.
        // Keep engine defaults unless selinuxfs explicitly reports enforcing mode.
        self.selinux = if fs::read_to_string(enforce).is_ok_and(|value| value.trim() == "1") {
            SelinuxPosture::LabelDisabled
        } else {
            SelinuxPosture::EngineDefault
        };
    }

    fn validate(&self) -> Result<(), String> {
        if self.userns != PodmanUsernsMode::KeepId {
            self.identity.validate()?;
        } else if (self.identity.uid == 0) != (self.identity.gid == 0) {
            return Err(format!(
                "podman --userns=keep-id identity {}:{} cannot mix 0 and non-zero uid/gid",
                self.identity.uid, self.identity.gid
            ));
        }
        for cap in &self.added_caps {
            if cap.trim().is_empty()
                || !cap
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                return Err(format!("invalid Linux capability token {cap:?}"));
            }
        }
        if let ContainerSeccompPosture::CustomProfile(path) = &self.seccomp
            && !path.is_absolute()
        {
            return Err(format!(
                "seccomp profile path must be absolute, got {}",
                path.display()
            ));
        }
        Ok(())
    }
}

/// Per-device block-I/O throttle limits passed to OCI `--device-*-{bps,iops}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockIoDeviceLimit {
    pub device: PathBuf,
    #[serde(default)]
    pub read_bps: Option<u64>,
    #[serde(default)]
    pub write_bps: Option<u64>,
    #[serde(default)]
    pub read_iops: Option<u32>,
    #[serde(default)]
    pub write_iops: Option<u32>,
}

impl BlockIoDeviceLimit {
    fn validate(&self) -> Result<(), String> {
        if !self.device.is_absolute() {
            return Err(format!(
                "blkio device path must be absolute, got {}",
                self.device.display()
            ));
        }
        for (name, val) in [
            ("read_bps", self.read_bps),
            ("write_bps", self.write_bps),
            ("read_iops", self.read_iops.map(u64::from)),
            ("write_iops", self.write_iops.map(u64::from)),
        ] {
            if val == Some(0) {
                return Err(format!("blkio limit `{name}` must be > 0"));
            }
        }
        Ok(())
    }
}

/// Per-device cgroup CPU, memory, PID, shm, and block-I/O caps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerResourceCaps {
    pub memory_bytes: u64,
    #[serde(default)]
    pub memory_swap_bytes: Option<u64>,
    #[serde(default)]
    pub memory_reservation_bytes: Option<u64>,
    pub cpus_millicores: u32,
    pub pids_limit: u32,
    pub shm_size_bytes: u64,
    #[serde(default)]
    pub blkio_weight: Option<u16>,
    #[serde(default)]
    pub nofile_limit: Option<u64>,
    #[serde(default)]
    pub cgroup_parent: Option<String>,
    #[serde(default)]
    pub io_limits: Vec<BlockIoDeviceLimit>,
}

impl Default for ContainerResourceCaps {
    fn default() -> Self {
        Self {
            memory_bytes: DEFAULT_CONTAINER_MEMORY_BYTES,
            memory_swap_bytes: Some(DEFAULT_CONTAINER_MEMORY_BYTES),
            memory_reservation_bytes: Some(DEFAULT_CONTAINER_MEMORY_RESERVATION_BYTES),
            cpus_millicores: DEFAULT_CONTAINER_CPU_MILLICORES,
            pids_limit: DEFAULT_CONTAINER_PIDS_LIMIT,
            shm_size_bytes: DEFAULT_CONTAINER_SHM_BYTES,
            blkio_weight: Some(DEFAULT_CONTAINER_BLKIO_WEIGHT),
            nofile_limit: None,
            cgroup_parent: None,
            io_limits: Vec::new(),
        }
    }
}

impl ContainerResourceCaps {
    /// Return caps with an explicit CPU quota in millicores.
    #[must_use]
    pub fn with_cpus_millicores(mut self, cpus_millicores: u32) -> Self {
        self.cpus_millicores = cpus_millicores;
        self
    }

    /// Return caps with `memory_bytes`, swap pinned equal (no swap), and `reservation` applied.
    #[must_use]
    pub fn with_memory(mut self, memory_bytes: u64, reservation_bytes: u64) -> Self {
        self.memory_bytes = memory_bytes;
        self.memory_swap_bytes = Some(memory_bytes);
        self.memory_reservation_bytes = Some(reservation_bytes.min(memory_bytes));
        self
    }

    /// Return caps with an explicit memory ceiling and a `3/4` reservation.
    #[must_use]
    pub fn with_memory_limit(self, memory_bytes: u64) -> Self {
        self.with_memory(memory_bytes, memory_bytes / 4 * 3)
    }

    fn validate(&self) -> Result<(), String> {
        if self.memory_bytes < MIN_CONTAINER_MEMORY_BYTES {
            return Err(format!(
                "container memory_bytes {} below minimum {MIN_CONTAINER_MEMORY_BYTES}",
                self.memory_bytes
            ));
        }
        if let Some(swap) = self.memory_swap_bytes
            && swap < self.memory_bytes
        {
            return Err(format!(
                "memory_swap_bytes {swap} cannot be less than memory_bytes {}",
                self.memory_bytes
            ));
        }
        if let Some(res) = self.memory_reservation_bytes
            && res > self.memory_bytes
        {
            return Err(format!(
                "memory_reservation_bytes {res} exceeds memory_bytes {}",
                self.memory_bytes
            ));
        }
        self.validate_cpu_and_io()
    }

    fn validate_cpu_and_io(&self) -> Result<(), String> {
        if self.cpus_millicores < 100 {
            return Err(format!(
                "cpus_millicores {} below minimum 100",
                self.cpus_millicores
            ));
        }
        if self.pids_limit < 64 {
            return Err(format!("pids_limit {} below minimum 64", self.pids_limit));
        }
        if self.shm_size_bytes < MIN_CONTAINER_SHM_BYTES {
            return Err(format!(
                "shm_size_bytes {} below minimum {MIN_CONTAINER_SHM_BYTES}",
                self.shm_size_bytes
            ));
        }
        if let Some(w) = self.blkio_weight
            && !(10..=1000).contains(&w)
        {
            return Err(format!("blkio_weight {w} must be within 10..=1000"));
        }
        if let Some(nofile) = self.nofile_limit
            && nofile < MIN_CONTAINER_NOFILE_LIMIT
        {
            return Err(format!(
                "nofile_limit {nofile} below minimum {MIN_CONTAINER_NOFILE_LIMIT}"
            ));
        }
        if let Some(parent) = &self.cgroup_parent
            && (parent.trim().is_empty() || parent.contains(char::is_whitespace))
        {
            return Err(format!("invalid cgroup_parent {parent:?}"));
        }
        for limit in &self.io_limits {
            limit.validate()?;
        }
        Ok(())
    }
}

/// Maximum CPU quota for either Lavapipe CI density.
const LAVAPIPE_MAX_MILLICORES: u32 = 8_000;

/// Dense CI budgets are tied to the named preset, even with a display scale override.
#[derive(Clone, Copy)]
struct LavapipePreset {
    scale: u8,
    memory: u64,
    reservation: u64,
}

/// Resolved host GPU backend and optional guest display density.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CiProfile<'a> {
    pub gpu_backend: &'a str,
    pub display_scale: Option<u8>,
}

impl<'a> CiProfile<'a> {
    /// Resolve CI presets before allocating any host resources.
    ///
    /// # Errors
    /// Reject unknown profile names and unsupported display scales.
    pub fn from_env(env: &'a BTreeMap<String, String>) -> Result<Self, String> {
        Self::resolve(env).map(|(profile, _)| profile)
    }

    fn resolve(
        env: &'a BTreeMap<String, String>,
    ) -> Result<(Self, Option<LavapipePreset>), String> {
        let backend = env
            .get("XSIM_GPU_BACKEND")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("auto");
        let preset = match env.get("XSIM_CI_PROFILE").map(String::as_str) {
            None | Some("default") => None,
            Some("lavapipe-1x") => Some(LavapipePreset {
                scale: 1,
                memory: 6 * GIB,
                reservation: 2 * GIB,
            }),
            Some("lavapipe-2x") => Some(LavapipePreset {
                scale: 2,
                memory: 6 * GIB,
                reservation: 2560 * MIB,
            }),
            Some(raw) => {
                return Err(format!(
                    "invalid XSIM_CI_PROFILE {raw:?}, expected default, lavapipe-1x or lavapipe-2x"
                ));
            }
        };
        let display_scale = match env.get("XSIM_DISPLAY_SCALE").map(String::as_str) {
            None => preset.map(|p| p.scale),
            Some("1") => Some(1),
            Some("2") => Some(2),
            Some("3") => Some(3),
            Some(raw) => {
                return Err(format!(
                    "invalid XSIM_DISPLAY_SCALE {raw:?}, expected 1, 2 or 3"
                ));
            }
        };
        let profile = Self {
            gpu_backend: if preset.is_some() {
                "lavapipe"
            } else {
                backend
            },
            display_scale,
        };
        Ok((profile, preset))
    }
}

/// Complete hardened launch configuration combining isolation posture and cgroup resource limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerLaunchOptions {
    pub isolation: ContainerIsolationProfile,
    pub resources: ContainerResourceCaps,
    pub display_scale: Option<u8>,
    pub etc_overlay_dir: Option<PathBuf>,
}

impl ContainerLaunchOptions {
    /// Apply CI defaults before explicit CPU and memory overrides. Keep tighter host caps.
    ///
    /// # Errors
    /// Reject invalid CI profile names and display scales.
    pub fn with_ci_profile(mut self, env: &BTreeMap<String, String>) -> Result<Self, String> {
        let (profile, preset) = CiProfile::resolve(env)?;
        self.display_scale = profile.display_scale;
        if let Some(preset) = preset {
            let limit = self.resources.memory_bytes.min(preset.memory);
            let reservation = self
                .resources
                .memory_reservation_bytes
                .map_or(preset.reservation, |bytes| bytes.min(preset.reservation));
            let cpus = self.resources.cpus_millicores.min(LAVAPIPE_MAX_MILLICORES);
            self.resources = self
                .resources
                .with_memory(limit, reservation)
                .with_cpus_millicores(cpus);
        }
        Ok(self)
    }

    /// Build default hardened options for `engine`, gating Podman `--blkio-weight` on
    /// whether the caller's Linux cgroup delegates the `io`/`blkio` controller.
    #[must_use]
    pub fn for_engine(engine: ContainerEngine) -> Self {
        Self::for_runtime(engine, detect_host_total_memory_bytes(), false)
    }

    /// Cache-free boots need more file-backed pages on nominal 12 GiB hosts.
    /// Apply CI presets and explicit limits after these defaults.
    #[must_use]
    pub fn for_runtime(engine: ContainerEngine, host_ram: Option<u64>, cache_free: bool) -> Self {
        let mut options = Self::for_engine_with_host_resources(
            engine,
            current_cgroup_has_io_controller(),
            host_ram,
            detect_host_cpu_count(),
        );
        options
            .isolation
            .configure_selinux(Path::new(SELINUX_ENFORCE));
        if cache_free && host_ram.is_some_and(|bytes| bytes >= 11 * GIB) {
            // Cache-free app launches overlap cold SpringBoard extension startup.
            // Swap-cached pages can count against both the RAM and swap limits.
            const CACHE_FREE_SWAP_BYTES: u64 = 8 * GIB;
            const CACHE_FREE_RAM_BYTES: u64 = 8 * GIB;
            options.resources = options.resources.with_memory(CACHE_FREE_RAM_BYTES, 6 * GIB);
            options.resources.memory_swap_bytes =
                Some(CACHE_FREE_RAM_BYTES + CACHE_FREE_SWAP_BYTES);
        }
        options
    }

    /// Raise the memory ceiling for `arm64` programs that an `x86_64` host translates, and let
    /// them swap.
    ///
    /// Every program keeps its own translated code. The Home Screen has about 110 programs, and
    /// with three apps they used up to 12 GiB. Under 8 GiB the kernel kills `SpringBoard`.
    /// Smaller hosts keep their limit. Apply CI presets and explicit limits after this.
    ///
    /// Most of that code runs once, at boot. Without swap it stays in RAM, and the kernel evicts
    /// the files that running programs need instead: at the limit, Maps only waited for the disk.
    #[must_use]
    pub fn with_guest(
        mut self,
        host: AbiHostArch,
        guest: AbiGuestArch,
        host_ram: Option<u64>,
    ) -> Self {
        const TRANSLATED_RAM_BYTES: u64 = 12 * GIB;
        const TRANSLATED_RESERVATION_BYTES: u64 = 8 * GIB;
        const TRANSLATED_SWAP_BYTES: u64 = 8 * GIB;
        // A nominal 24 GiB host, less the memory that Linux does not count.
        const MIN_HOST_RAM_BYTES: u64 = 23 * GIB;
        if host != AbiHostArch::X86_64 || guest != AbiGuestArch::Arm64 {
            return self;
        }
        if host_ram.is_some_and(|bytes| bytes >= MIN_HOST_RAM_BYTES) {
            self.resources = self
                .resources
                .with_memory(TRANSLATED_RAM_BYTES, TRANSLATED_RESERVATION_BYTES);
        }
        self.resources.memory_swap_bytes = Some(
            self.resources
                .memory_bytes
                .saturating_add(TRANSLATED_SWAP_BYTES),
        );
        self
    }

    /// Construct default options with explicit host `io`/`blkio` delegation knowledge and the
    /// deterministic low-RAM fallback memory caps (`4 GiB` / `3 GiB`).
    #[must_use]
    pub fn for_engine_with_io_controller(engine: ContainerEngine, io_controller: bool) -> Self {
        Self::for_engine_with_host_resources(engine, io_controller, None, None)
    }

    /// Construct default options from explicit host `io` delegation and total RAM knowledge.
    #[must_use]
    pub fn for_engine_with_host_specs(
        engine: ContainerEngine,
        io_controller: bool,
        host_total_ram: Option<u64>,
    ) -> Self {
        Self::for_engine_with_host_resources(engine, io_controller, host_total_ram, None)
    }

    /// Size the container from explicit host I/O delegation, RAM and CPU availability.
    #[must_use]
    pub fn for_engine_with_host_resources(
        engine: ContainerEngine,
        io_controller: bool,
        host_total_ram: Option<u64>,
        host_cpus: Option<u32>,
    ) -> Self {
        let (memory, reservation) = adaptive_container_memory_caps(host_total_ram);
        let mut resources = ContainerResourceCaps::default()
            .with_memory(memory, reservation)
            .with_cpus_millicores(adaptive_container_cpu_millicores(host_cpus));
        if engine == ContainerEngine::Podman && !io_controller {
            resources.blkio_weight = None;
        }
        if engine == ContainerEngine::Docker {
            resources.nofile_limit = Some(DEFAULT_CONTAINER_NOFILE_LIMIT);
        }
        Self {
            isolation: ContainerIsolationProfile::for_engine(engine),
            resources,
            display_scale: None,
            etc_overlay_dir: None,
        }
    }

    fn validate(&self) -> Result<(), String> {
        if self
            .display_scale
            .is_some_and(|scale| !(1..=3).contains(&scale))
        {
            return Err("invalid XSIM_DISPLAY_SCALE, expected 1, 2 or 3".to_owned());
        }
        if let Some(dir) = &self.etc_overlay_dir
            && !dir.is_absolute()
        {
            return Err(format!(
                "etc_overlay_dir must be absolute, got {}",
                dir.display()
            ));
        }
        self.isolation.validate()?;
        self.resources.validate()
    }
}

fn current_cgroup_has_io_controller() -> bool {
    cgroup_supports_io_controller(Path::new("/proc/self/cgroup"), Path::new("/sys/fs/cgroup"))
}

fn cgroup_supports_io_controller(proc_cgroup: &Path, cgroup_mount: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(proc_cgroup) else {
        return false;
    };
    for line in contents.lines() {
        let mut parts = line.splitn(3, ':');
        let Some(hier) = parts.next() else {
            continue;
        };
        let Some(subsystems) = parts.next() else {
            continue;
        };
        let Some(rel_path) = parts.next() else {
            continue;
        };
        if hier == "0" && subsystems.is_empty() {
            if cgroup_v2_has_io_controller(cgroup_mount, rel_path) {
                return true;
            }
            continue;
        }
        if subsystems.split(',').any(|s| s == "blkio")
            && cgroup_v1_has_blkio_weight(cgroup_mount, rel_path)
        {
            return true;
        }
    }
    false
}

fn cgroup_v2_has_io_controller(cgroup_mount: &Path, rel_path: &str) -> bool {
    let trimmed = rel_path.trim().trim_start_matches('/');
    let ctrl_path = if trimmed.is_empty() {
        cgroup_mount.join("cgroup.controllers")
    } else {
        cgroup_mount.join(trimmed).join("cgroup.controllers")
    };
    let Ok(controllers) = fs::read_to_string(ctrl_path) else {
        return false;
    };
    controllers.split_whitespace().any(|c| c == "io")
}

fn cgroup_v1_has_blkio_weight(cgroup_mount: &Path, rel_path: &str) -> bool {
    let trimmed = rel_path.trim().trim_start_matches('/');
    let base = cgroup_mount.join("blkio");
    let weight_path = if trimmed.is_empty() {
        base.join("blkio.weight")
    } else {
        base.join(trimmed).join("blkio.weight")
    };
    weight_path.is_file()
}

const XSIM_SECCOMP_SYSCALLS: &[&str] = &[
    "accept",
    "accept4",
    "access",
    "alarm",
    "arch_prctl",
    "bind",
    "brk",
    "capget",
    "capset",
    "chdir",
    "chmod",
    "chown",
    "chroot",
    "clock_getres",
    "clock_gettime",
    "clock_nanosleep",
    "clone",
    "clone3",
    "close",
    "close_range",
    "connect",
    "copy_file_range",
    "creat",
    "dup",
    "dup2",
    "dup3",
    "epoll_create",
    "epoll_create1",
    "epoll_ctl",
    "epoll_pwait",
    "epoll_pwait2",
    "epoll_wait",
    "eventfd",
    "eventfd2",
    "execve",
    "execveat",
    "exit",
    "exit_group",
    "faccessat",
    "faccessat2",
    "fadvise64",
    "fallocate",
    "fchdir",
    "fchmod",
    "fchmodat",
    "fchmodat2",
    "fchown",
    "fchownat",
    "fcntl",
    "fdatasync",
    "fgetxattr",
    "flistxattr",
    "flock",
    "fork",
    "fremovexattr",
    "fsetxattr",
    "fstat",
    "fstatfs",
    "fsync",
    "ftruncate",
    "futex",
    "get_robust_list",
    "getcpu",
    "getcwd",
    "getdents",
    "getdents64",
    "getegid",
    "geteuid",
    "getgid",
    "getgroups",
    "getitimer",
    "getpeername",
    "getpgid",
    "getpgrp",
    "getpid",
    "getppid",
    "getpriority",
    "getrandom",
    "getresgid",
    "getresuid",
    "getrlimit",
    "getrusage",
    "getsid",
    "getsockname",
    "getsockopt",
    "gettid",
    "gettimeofday",
    "getuid",
    "getxattr",
    "inotify_add_watch",
    "inotify_init",
    "inotify_init1",
    "inotify_rm_watch",
    "ioctl",
    "ioprio_get",
    "ioprio_set",
    "kcmp",
    "keyctl",
    "kill",
    "lchown",
    "lgetxattr",
    "link",
    "linkat",
    "listen",
    "listxattr",
    "lremovexattr",
    "lseek",
    "lsetxattr",
    "llistxattr",
    "lstat",
    "madvise",
    "membarrier",
    "memfd_create",
    "mincore",
    "mkdir",
    "mkdirat",
    "mknod",
    "mknodat",
    "mlock",
    "mlock2",
    "mlockall",
    "mmap",
    "modify_ldt",
    "mount",
    "mprotect",
    "mremap",
    "msync",
    "munlock",
    "munlockall",
    "munmap",
    "nanosleep",
    "newfstatat",
    "nice",
    "open",
    "openat",
    "openat2",
    "pause",
    "personality",
    "pidfd_getfd",
    "pidfd_open",
    "pidfd_send_signal",
    "pipe",
    "pipe2",
    "pivot_root",
    "poll",
    "ppoll",
    "prctl",
    "pread64",
    "preadv",
    "preadv2",
    "prlimit64",
    "process_vm_readv",
    "process_vm_writev",
    "pselect6",
    "ptrace",
    "pwrite64",
    "pwritev",
    "pwritev2",
    "read",
    "readlink",
    "readlinkat",
    "readv",
    "recvfrom",
    "recvmmsg",
    "recvmsg",
    "removexattr",
    "rename",
    "renameat",
    "renameat2",
    "restart_syscall",
    "rmdir",
    "rseq",
    "rt_sigaction",
    "rt_sigpending",
    "rt_sigprocmask",
    "rt_sigqueueinfo",
    "rt_sigreturn",
    "rt_sigsuspend",
    "rt_sigtimedwait",
    "rt_tgsigqueueinfo",
    "sched_get_priority_max",
    "sched_get_priority_min",
    "sched_getaffinity",
    "sched_getattr",
    "sched_getparam",
    "sched_getscheduler",
    "sched_rr_get_interval",
    "sched_setaffinity",
    "sched_setattr",
    "sched_setparam",
    "sched_setscheduler",
    "sched_yield",
    "seccomp",
    "select",
    "sendfile",
    "sendmmsg",
    "sendmsg",
    "sendto",
    "set_robust_list",
    "set_tid_address",
    "setgid",
    "setgroups",
    "setitimer",
    "setns",
    "setpgid",
    "setpriority",
    "setregid",
    "setresgid",
    "setresuid",
    "setreuid",
    "setrlimit",
    "setsid",
    "setsockopt",
    "setuid",
    "setxattr",
    "shmat",
    "shmctl",
    "shmdt",
    "shmget",
    "shutdown",
    "sigaltstack",
    "signalfd",
    "signalfd4",
    "socket",
    "socketpair",
    "splice",
    "stat",
    "statfs",
    "statx",
    "symlink",
    "symlinkat",
    "sync",
    "sync_file_range",
    "syncfs",
    "sysinfo",
    "syslog",
    "tee",
    "tgkill",
    "timer_create",
    "timer_delete",
    "timer_getoverrun",
    "timer_gettime",
    "timer_settime",
    "timerfd_create",
    "timerfd_gettime",
    "timerfd_settime",
    "times",
    "tkill",
    "truncate",
    "umask",
    "umount",
    "umount2",
    "uname",
    "unlink",
    "unlinkat",
    "unshare",
    "userfaultfd",
    "utime",
    "utimensat",
    "utimes",
    "vfork",
    "wait4",
    "waitid",
    "write",
    "writev",
];

/// High-risk / kernel-module / hardware-I/O syscalls denied unconditionally by `xsim-seccomp.json`.
const XSIM_SECCOMP_DENIED_SYSCALLS: &[&str] = &[
    "acct",
    "afs_syscall",
    "bdflush",
    "bpf",
    "create_module",
    "delete_module",
    "finit_module",
    "get_kernel_syms",
    "getpmsg",
    "init_module",
    "iopl",
    "ioperm",
    "kexec_file_load",
    "kexec_load",
    "lookup_dcookie",
    "nfsservctl",
    "putpmsg",
    "query_module",
    "reboot",
    "security",
    "swapon",
    "swapoff",
    "sysfs",
    "tuxcall",
    "uselib",
    "ustat",
    "vm86",
    "vm86old",
    "vserver",
];

/// Generate a hardened OCI seccomp JSON policy blocking dangerous kernel/privileged syscalls
/// (`SCMP_ACT_ERRNO`) while preserving Darling/glibc/iOS Simulator runtime compatibility.
#[must_use]
pub fn default_xsim_seccomp_profile_json() -> String {
    serde_json::json!({
        "defaultAction": "SCMP_ACT_ALLOW",
        "architectures": [
            "SCMP_ARCH_X86_64",
            "SCMP_ARCH_X86",
            "SCMP_ARCH_X32",
            "SCMP_ARCH_AARCH64"
        ],
        "syscalls": [
            {
                "names": XSIM_SECCOMP_DENIED_SYSCALLS,
                "action": "SCMP_ACT_ERRNO",
                "errnoRet": 1
            },
            {
                "names": XSIM_SECCOMP_SYSCALLS,
                "action": "SCMP_ACT_ALLOW"
            }
        ]
    })
    .to_string()
}

/// Persist the hardened `xsim` seccomp JSON profile under `dir` and return its host path.
///
/// # Errors
/// Returns an error string when directory creation or atomic write fails.
pub fn write_seccomp_profile(dir: &Path) -> Result<PathBuf, String> {
    static NEXT_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    if !dir.is_absolute() {
        return Err(format!(
            "seccomp profile directory must be absolute, got {}",
            dir.display()
        ));
    }
    fs::create_dir_all(dir)
        .map_err(|e| format!("create seccomp dir {} failed: {e}", dir.display()))?;
    let path = dir.join("xsim-seccomp.json");
    let profile = default_xsim_seccomp_profile_json();
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() == profile.len() as u64)
        && fs::read(&path).is_ok_and(|bytes| bytes == profile.as_bytes())
    {
        return Ok(path);
    }
    let nonce = NEXT_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".xsim-seccomp.json.tmp.{}.{nonce}",
        std::process::id()
    ));
    fs::write(&tmp, profile)
        .map_err(|e| format!("write seccomp profile {} failed: {e}", tmp.display()))?;
    fs::rename(&tmp, &path)
        .map_err(|e| format!("rename seccomp profile {} failed: {e}", path.display()))?;
    Ok(path)
}

/// Complete launch specification for detached OCI boot of a prepared simulator session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedSessionLaunch {
    pub engine: ContainerEngine,
    pub session_id: String,
    pub udid: String,
    pub prepared_dir: PathBuf,
    pub manifest: PreparedRuntimeManifest,
    pub session_dir: PathBuf,
    pub socket_dir: PathBuf,
    pub boot_script_host_path: PathBuf,
    pub metal_enabled: bool,
    pub debug_logs: bool,
    pub refresh_centihz: u32,
    pub boot_profile: String,
    pub frame_trace: bool,
    /// Validated host IANA timezone forwarded as `XSIM_HOST_TZ`.
    pub host_tz: Option<String>,
    /// Opt-in guest diagnostics forwarded to the in-container boot script.
    pub diagnostics: GuestDiagnostics,
}

/// Opt-in guest diagnostic switches forwarded as environment variables.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GuestDiagnostics {
    /// Forward `XSIM_IOSURFACE_DIAG=1`.
    pub iosurface_diag: bool,
    /// Forward `XSIM_CAPTURE_UI_DAEMON_LOGS=1`.
    pub capture_ui_daemon_logs: bool,
}

impl PreparedSessionLaunch {
    /// Build hardened detached `(program, argv)` matching ADR-0002 defaults for `self.engine`.
    ///
    /// Uses `--userns=keep-id` + non-root UID/GID on `Podman`, non-root UID/GID + dropped
    /// capabilities + engine-confined seccomp on `Docker`, and default per-device OCI cgroup caps.
    ///
    /// # Errors
    /// Returns [`RuntimeSpecError`] for invalid launch fields or a missing boot script companion.
    pub fn to_detached_run_argv(&self) -> Result<(&'static str, Vec<String>), RuntimeSpecError> {
        self.validate()?;
        let opts = ContainerLaunchOptions::for_runtime(
            self.engine,
            detect_host_total_memory_bytes(),
            self.manifest.dyld_cache.is_none(),
        );
        self.build_argv(&opts)
    }

    /// Build hardened detached `(program, argv)` with explicit [`ContainerLaunchOptions`].
    ///
    /// # Errors
    /// Returns an error string when launch fields, isolation posture, or resource caps fail validation.
    pub fn to_detached_run_argv_with_options(
        &self,
        opts: &ContainerLaunchOptions,
    ) -> Result<(&'static str, Vec<String>), String> {
        self.validate().map_err(|e| e.to_string())?;
        opts.validate()?;
        self.build_argv(opts).map_err(|e| e.to_string())
    }

    fn build_argv(
        &self,
        opts: &ContainerLaunchOptions,
    ) -> Result<(&'static str, Vec<String>), RuntimeSpecError> {
        let mut argv = vec![
            "run".to_owned(),
            "-d".to_owned(),
            "--name".to_owned(),
            format!("xsim-{}", self.session_id),
        ];
        opts.isolation.push_flags(self.engine, &mut argv);
        push_resource_cap_flags(&mut argv, &opts.resources);
        self.push_bind_mounts(&mut argv, opts)?;
        self.push_env_vars(&mut argv);
        if let Some(scale) = opts.display_scale {
            argv.extend(["-e".to_owned(), format!("XSIM_DISPLAY_SCALE={scale}")]);
        }
        argv.push(self.manifest.image.clone());
        self.push_container_cmd(&mut argv);
        Ok((self.engine.binary_name(), argv))
    }

    fn validate(&self) -> Result<(), RuntimeSpecError> {
        if self.manifest.image.trim().is_empty() {
            return Err(RuntimeSpecError::EmptyField { field: "image" });
        }
        if !matches!(self.boot_profile.as_str(), "fast" | "full" | "programs") {
            return Err(RuntimeSpecError::EmptyField {
                field: "boot_profile",
            });
        }
        if self.session_id.is_empty()
            || !self
                .session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(RuntimeSpecError::InvalidSessionId(self.session_id.clone()));
        }
        for (field, path) in [
            ("prepared_dir", &self.prepared_dir),
            ("session_dir", &self.session_dir),
            ("socket_dir", &self.socket_dir),
            ("boot_script_host_path", &self.boot_script_host_path),
            ("runtime_root", &self.manifest.runtime_root),
            ("overlay_dir", &self.manifest.overlay.overlay_dir),
            ("coresim_root", &self.manifest.coresim.coresim_root),
        ] {
            if !path.is_absolute() {
                return Err(RuntimeSpecError::RelativePath {
                    field,
                    path: path.clone(),
                });
            }
        }
        Ok(())
    }

    fn in_session_boot_script_rel(&self) -> Option<&Path> {
        self.boot_script_host_path
            .strip_prefix(&self.session_dir)
            .ok()
            .filter(|rel| !rel.as_os_str().is_empty())
    }

    fn container_boot_script_path(&self) -> String {
        if let Some(rel) = self.in_session_boot_script_rel() {
            format!("{CONTAINER_SESSION_MOUNT}/{}", rel.display())
        } else {
            CONTAINER_BOOT_SCRIPT_MOUNT.to_owned()
        }
    }

    fn writable_mount_options(&self) -> (&'static str, &'static str) {
        // Only the managed per-device session can be labeled for this container.
        if self.in_session_boot_script_rel().is_some() {
            return ("rw,Z", "rw,Z");
        }
        match self.engine {
            ContainerEngine::Podman => ("rw,Z", "rw"),
            ContainerEngine::Docker => ("rw", "rw"),
        }
    }

    fn push_bind_mounts(
        &self,
        argv: &mut Vec<String>,
        opts: &ContainerLaunchOptions,
    ) -> Result<(), RuntimeSpecError> {
        push_etc_mounts(argv, opts);
        let (sock_opts, session_opts) = self.writable_mount_options();
        let sys_overlay_host = self.manifest.overlay.overlay_dir.join("usr/lib/system");
        let sys_overlay_target = format!("{CONTAINER_OVERLAY_MOUNT}/usr/lib/system");
        let mut mounts: Vec<(String, &str, &str)> = vec![
            (
                path_str(&self.socket_dir),
                CONTAINER_SOCKET_MOUNT,
                sock_opts,
            ),
            (
                path_str(&self.manifest.runtime_root),
                CONTAINER_RUNTIME_MOUNT,
                "ro",
            ),
            (
                path_str(&self.manifest.runtime_root),
                CONTAINER_OVERLAY_MOUNT,
                "ro",
            ),
            (
                path_str(&sys_overlay_host),
                sys_overlay_target.as_str(),
                "ro",
            ),
            (path_str(&self.prepared_dir), CONTAINER_PREPARED_MOUNT, "ro"),
            (
                path_str(&self.manifest.coresim.coresim_root),
                CONTAINER_CORESIM_MOUNT,
                "ro",
            ),
            (
                path_str(&self.session_dir),
                CONTAINER_SESSION_MOUNT,
                session_opts,
            ),
        ];
        if self.in_session_boot_script_rel().is_none() {
            mounts.push((
                path_str(&self.boot_script_host_path),
                CONTAINER_BOOT_SCRIPT_MOUNT,
                "ro",
            ));
            let readiness = self
                .boot_script_host_path
                .with_file_name("in_container_boot_readiness.py");
            if readiness.is_file() {
                mounts.push((path_str(&readiness), CONTAINER_BOOT_READINESS_MOUNT, "ro"));
            } else if self.boot_script_host_path.file_name()
                == Some(std::ffi::OsStr::new("in_container_boot.py"))
                && self.boot_script_host_path.is_file()
            {
                return Err(RuntimeSpecError::MissingHostFile {
                    field: "boot companion mount",
                    path: readiness,
                });
            }
        }
        if let Some(dyld) = &self.manifest.dyld_cache {
            mounts.push((path_str(&dyld.path), CONTAINER_DYLD_CACHE_MOUNT, "ro"));
            // Programs add to this file while the first device of a runtime runs.
            let recorded = dyld.path.join(RECORDED);
            if recorded.is_file() {
                mounts.push((path_str(&recorded), CONTAINER_RECORDED_MOUNT, "rw"));
            }
        }
        for (host, target, mode) in mounts {
            argv.extend(["-v".to_owned(), format!("{host}:{target}:{mode}")]);
        }
        Ok(())
    }

    fn push_env_vars(&self, argv: &mut Vec<String>) {
        let log_level = if self.debug_logs { "info" } else { "warning" };
        let envs = [
            ("DPREFIX", CONTAINER_PREFIX_MOUNT.to_owned()),
            (
                "XSIM_CATALOG_PATH",
                format!("{CONTAINER_PREPARED_MOUNT}/catalog/server.v2.tsv"),
            ),
            (
                "XSIM_CATALOG_SHA",
                self.manifest.catalog.catalog_sha256.clone(),
            ),
            (
                "XSIM_ENTITLEMENTS_PATH",
                format!("{CONTAINER_PREPARED_MOUNT}/catalog/entitlements.bin"),
            ),
            (
                "XSIM_ENTITLEMENTS_SHA",
                self.manifest.catalog.entitlements_sha256.clone(),
            ),
            (
                "XSIM_IOKIT_POWER_BRIDGE",
                format!("{CONTAINER_SOCKET_MOUNT}/power.sock"),
            ),
            ("DSERVER_LOG_LEVEL", log_level.to_owned()),
        ];
        for (k, v) in envs {
            argv.push("-e".to_owned());
            argv.push(format!("{k}={v}"));
        }
        if self.frame_trace {
            argv.push("-e".to_owned());
            argv.push("XSIM_FRAME_TRACE=1".to_owned());
        }
        self.push_optional_env_vars(argv);
        if let Some(ro_sha) = &self.manifest.ro_hash_index_sha256
            && !ro_sha.is_empty()
            && self
                .prepared_dir
                .join("catalog/ro-hash-index.bin")
                .is_file()
        {
            argv.push("-e".to_owned());
            argv.push(format!(
                "XSIM_RO_HASH_INDEX_PATH={CONTAINER_PREPARED_MOUNT}/catalog/ro-hash-index.bin"
            ));
            argv.push("-e".to_owned());
            argv.push(format!("XSIM_RO_HASH_INDEX_SHA={ro_sha}"));
        }
    }

    fn push_optional_env_vars(&self, argv: &mut Vec<String>) {
        let mut extra: Vec<String> = Vec::new();
        if let Some(zone) = self
            .host_tz
            .as_deref()
            .filter(|z| crate::tz::is_valid_timezone_name(z))
        {
            extra.push(format!("XSIM_HOST_TZ={zone}"));
        }
        if self.diagnostics.iosurface_diag {
            extra.push("XSIM_IOSURFACE_DIAG=1".to_owned());
        }
        if self.diagnostics.capture_ui_daemon_logs {
            extra.push("XSIM_CAPTURE_UI_DAEMON_LOGS=1".to_owned());
        }
        for kv in extra {
            argv.push("-e".to_owned());
            argv.push(kv);
        }
    }

    fn push_container_cmd(&self, argv: &mut Vec<String>) {
        argv.extend([
            "python3".to_owned(),
            self.container_boot_script_path(),
            "--boot-profile".to_owned(),
            self.boot_profile.clone(),
            "--refresh-centihz".to_owned(),
            self.refresh_centihz.to_string(),
            "--udid".to_owned(),
            self.udid.clone(),
        ]);
        if self.debug_logs {
            argv.push("--debug-logs".to_owned());
        }
        if self.metal_enabled {
            argv.push("--metal-socket".to_owned());
            argv.push(format!("{CONTAINER_SOCKET_MOUNT}/gpud.sock"));
        }
    }
}

fn format_shm_size(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes.is_multiple_of(GIB) {
        format!("{}g", bytes / GIB)
    } else {
        format!("{}m", bytes / MIB)
    }
}

/// Mount the staged `/etc` files of a Docker container.
fn push_etc_mounts(argv: &mut Vec<String>, opts: &ContainerLaunchOptions) {
    if let Some(etc_dir) = &opts.etc_overlay_dir {
        let accounts: &[&str] = if opts.isolation.identity.needs_account() {
            &["passwd", "group"]
        } else {
            &[]
        };
        for name in ["hostname", "hosts", "resolv.conf"].iter().chain(accounts) {
            argv.push("-v".to_owned());
            argv.push(format!("{}:/etc/{name}:ro", etc_dir.join(name).display()));
        }
    }
}

fn push_resource_cap_flags(argv: &mut Vec<String>, res: &ContainerResourceCaps) {
    argv.extend([
        "--memory".to_owned(),
        format!("{}b", res.memory_bytes),
        "--cpus".to_owned(),
        format!(
            "{}.{:03}",
            res.cpus_millicores / 1000,
            res.cpus_millicores % 1000
        ),
        "--shm-size".to_owned(),
        format_shm_size(res.shm_size_bytes),
        "--pids-limit".to_owned(),
        res.pids_limit.to_string(),
    ]);
    if let Some(swap) = res.memory_swap_bytes {
        argv.push("--memory-swap".to_owned());
        argv.push(format!("{swap}b"));
    }
    if let Some(reservation) = res.memory_reservation_bytes {
        argv.push("--memory-reservation".to_owned());
        argv.push(format!("{reservation}b"));
    }
    if let Some(weight) = res.blkio_weight {
        argv.push("--blkio-weight".to_owned());
        argv.push(weight.to_string());
    }
    if let Some(nofile) = res.nofile_limit {
        argv.push("--ulimit".to_owned());
        argv.push(format!("nofile={nofile}:{nofile}"));
    }
    if let Some(parent) = &res.cgroup_parent {
        argv.push("--cgroup-parent".to_owned());
        argv.push(parent.clone());
    }
    for io in &res.io_limits {
        let dev = path_str(&io.device);
        for (flag, val) in [
            ("--device-read-bps", io.read_bps),
            ("--device-write-bps", io.write_bps),
            ("--device-read-iops", io.read_iops.map(u64::from)),
            ("--device-write-iops", io.write_iops.map(u64::from)),
        ] {
            if let Some(limit) = val {
                argv.push(flag.to_owned());
                argv.push(format!("{dev}:{limit}"));
            }
        }
    }
}

fn path_str(path: &Path) -> String {
    path.display().to_string()
}

/// Guest spawn environment exported by `in_container_boot.py` into `<session_dir>/spawn-env.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnEnv {
    pub sim_label: String,
    pub overlay_darwin: String,
    pub helpers_darwin: String,
    pub liblaunch_sim: String,
    pub data_darwin: String,
    pub logs_darwin: String,
    pub env: BTreeMap<String, String>,
}

/// Resolve a guest binary path inside Darling's rooted simulator overlay.
#[must_use]
pub fn resolve_guest_binary(overlay_darwin: &str, binary: &str) -> String {
    if binary.starts_with("/Volumes/SystemRoot") || binary.starts_with(overlay_darwin) {
        binary.to_owned()
    } else if binary.starts_with('/') {
        format!("{overlay_darwin}{binary}")
    } else {
        format!("{overlay_darwin}/usr/bin/{binary}")
    }
}

/// Build `(engine, argv)` for spawning a process inside a running simulator container's `launchd_sim`.
#[must_use]
pub fn build_exec_spawn_argv(
    engine: ContainerEngine,
    container_name: &str,
    spawn_env: &SpawnEnv,
    stdout_darwin: &str,
    stderr_darwin: &str,
    guest_binary: &str,
    args: &[String],
) -> (&'static str, Vec<String>) {
    build_exec_spawn_argv_with_env(
        engine,
        container_name,
        spawn_env,
        stdout_darwin,
        stderr_darwin,
        guest_binary,
        args,
        &BTreeMap::new(),
    )
}

/// Build `(engine, argv)` for spawning a process inside `launchd_sim` with extra `SIMCTL_CHILD_*` env vars.
#[expect(
    clippy::too_many_arguments,
    reason = "container exec + spawn environment forwarding requires explicit fields"
)]
#[must_use]
pub fn build_exec_spawn_argv_with_env(
    engine: ContainerEngine,
    container_name: &str,
    spawn_env: &SpawnEnv,
    stdout_darwin: &str,
    stderr_darwin: &str,
    guest_binary: &str,
    args: &[String],
    extra_env: &BTreeMap<String, String>,
) -> (&'static str, Vec<String>) {
    let resolved = resolve_guest_binary(&spawn_env.overlay_darwin, guest_binary);
    let mut cmd_tokens = vec![
        "exec".to_owned(),
        container_name.to_owned(),
        "env".to_owned(),
        format!("DPREFIX={CONTAINER_PREFIX_MOUNT}"),
        "darling".to_owned(),
        "shell".to_owned(),
        "/usr/bin/env".to_owned(),
        "-i".to_owned(),
        "XSIM_BOOTSTRAP_SPAWN_DEFAULT_STDIO=1".to_owned(),
        format!("{}/bootstrap-numeric-exec", spawn_env.helpers_darwin),
        format!("{}/bootstrap-runtime-launch", spawn_env.helpers_darwin),
        spawn_env.liblaunch_sim.clone(),
        spawn_env.sim_label.clone(),
        spawn_env.data_darwin.clone(),
        stdout_darwin.to_owned(),
        stderr_darwin.to_owned(),
        resolved,
    ];
    cmd_tokens.extend(args.iter().cloned());
    cmd_tokens.push("--".to_owned());

    let merged = merge_spawn_env(&spawn_env.env, extra_env);
    for (k, v) in &merged {
        cmd_tokens.push(format!("{k}={v}"));
    }
    if !stdout_darwin.is_empty() {
        cmd_tokens.push(format!("XSIM_SPAWN_STDOUT_PATH={stdout_darwin}"));
    }
    if !stderr_darwin.is_empty() {
        cmd_tokens.push(format!("XSIM_SPAWN_STDERR_PATH={stderr_darwin}"));
    }
    (engine.binary_name(), cmd_tokens)
}

fn merge_spawn_env(
    base: &BTreeMap<String, String>,
    extra: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged = base.clone();
    for (k, v) in extra {
        if k == "DYLD_INSERT_LIBRARIES"
            && let Some(existing) = merged.get(k)
            && !existing.is_empty()
            && !v.is_empty()
        {
            merged.insert(k.clone(), format!("{existing}:{v}"));
        } else {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn sample_manifest() -> PreparedRuntimeManifest {
        PreparedRuntimeManifest {
            schema: "xsim-prepared-runtime-v1".to_owned(),
            engine: "podman".to_owned(),
            image: "localhost/xsim-runtime:v1-dev".to_owned(),
            runtime_root: PathBuf::from("/tmp/rt"),
            runtime_version: "26.5".to_owned(),
            runtime_build: "23F77".to_owned(),
            simulator_arch: AbiGuestArch::X86_64,
            launchd_sim_sha256: None,
            ro_hash_index_sha256: None,
            coresim: CoreSimMeta {
                coresim_root: PathBuf::from("/tmp/cs"),
                coresimulator_version: Some("1051.55".to_owned()),
                device_type_name: "iPhone 17e".to_owned(),
                model_identifier: Some("iPhone18,5".to_owned()),
            },
            dyld_cache: Some(DyldCacheMeta {
                path: PathBuf::from("/tmp/dyld"),
                verified_against_runtime: None,
                host_libraries: BTreeMap::new(),
            }),
            catalog: CatalogMeta {
                catalog_sha256: "catsha".to_owned(),
                entitlements_sha256: "entsha".to_owned(),
            },
            overlay: OverlayMeta {
                overlay_dir: PathBuf::from("/tmp/ovl"),
            },
            bridges: None,
        }
    }

    #[test]
    fn a_copied_runtime_has_a_stale_shared_cache() -> std::io::Result<()> {
        let root = PathBuf::from(format!("/tmp/xsim-stale-cache-{}", std::process::id()));
        let (first, copy) = (root.join("first"), root.join("copy"));
        for dir in [&first, &copy] {
            fs::create_dir_all(dir.join("usr/lib"))?;
            fs::write(dir.join("usr/lib/libobjc.A.dylib"), b"objc")?;
        }
        let file = fs::metadata(first.join("usr/lib/libobjc.A.dylib"))?;
        let mut manifest = sample_manifest();
        manifest.runtime_root.clone_from(&first);
        assert!(!manifest.has_stale_dyld_cache(), "nothing was recorded");
        let json = |inode: u64, mtime: i64| {
            serde_json::from_value::<DyldCacheMeta>(serde_json::json!({
                "path": "/tmp/dyld",
                "files": { "dyld_sim_shared_cache_x86_64": 1 },
                "verified_against_runtime": {
                    "images_count": 1,
                    "checked": { "/usr/lib/libobjc.A.dylib": { "inode": inode, "mtime": mtime } }
                }
            }))
        };
        manifest.dyld_cache = Some(json(file.ino(), file.mtime())?);
        assert!(!manifest.has_stale_dyld_cache());
        manifest.runtime_root.clone_from(&copy);
        assert!(manifest.has_stale_dyld_cache(), "another inode");
        manifest.runtime_root.clone_from(&first);
        manifest.dyld_cache = Some(json(file.ino(), file.mtime() + 1)?);
        assert!(manifest.has_stale_dyld_cache(), "another time");
        manifest.runtime_root = root.join("missing");
        assert!(!manifest.has_stale_dyld_cache(), "damaged, not moved");
        manifest.dyld_cache = None;
        assert!(!manifest.has_stale_dyld_cache());
        fs::remove_dir_all(&root)
    }

    #[test]
    fn ext4_recovery_directory_is_skipped_only_at_mount_root() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let root = PathBuf::from(format!("/tmp/xsim-ext4-{}", std::process::id()));
        let runtime = root.join("ios/26.5");
        fs::create_dir_all(&runtime)?;
        fs::write(
            runtime.join("prepared-manifest.json"),
            serde_json::to_vec(&sample_manifest())?,
        )?;
        let recovery = root.join("lost+found");
        fs::create_dir_all(recovery.join("RuntimeRoot"))?;
        fs::write(recovery.join("prepared-manifest.json"), "invalid")?;
        fs::set_permissions(&recovery, fs::Permissions::from_mode(0o000))?;
        let found = discover_prepared_runtimes(&root);
        let complete = ensure_runtimes_dir_complete_for_pruning(&root);
        fs::set_permissions(&recovery, fs::Permissions::from_mode(0o700))?;
        let readable = discover_prepared_runtimes(&root);
        fs::rename(&recovery, root.join("ios/lost+found"))?;
        let broken = discover_prepared_runtimes(&root);
        fs::remove_file(root.join("ios/lost+found/prepared-manifest.json"))?;
        let incomplete = ensure_runtimes_dir_complete_for_pruning(&root);
        fs::remove_dir_all(root)?;
        assert_eq!(found.map(|items| items.len()), Ok(1));
        assert_eq!(complete, Ok(()));
        assert_eq!(readable.map(|items| items.len()), Ok(1));
        assert!(broken.is_err());
        assert!(incomplete.is_err());
        Ok(())
    }

    #[test]
    fn cache_free_limits_preserve_other_memory_tiers() {
        for (ram, cache_free, limit, reservation, combined) in [
            (Some(11 * GIB - 1), true, 4, 3, 4),
            (Some(11 * GIB), true, 8, 6, 16),
            (Some(11 * GIB), false, 6, 4, 6),
            (Some(16 * GIB), false, 8, 6, 8),
            (None, true, 4, 3, 4),
        ] {
            let caps =
                ContainerLaunchOptions::for_runtime(ContainerEngine::Docker, ram, cache_free)
                    .resources;
            assert_eq!(caps.memory_bytes, limit * GIB);
            assert_eq!(caps.memory_swap_bytes, Some(combined * GIB));
            assert_eq!(caps.memory_reservation_bytes, Some(reservation * GIB));
        }
    }

    #[test]
    fn only_translated_arm64_programs_raise_the_memory_ceiling_and_swap() {
        use AbiGuestArch::{Arm64, X86_64 as X86Guest};
        for (host, guest, ram, cache_free, limit, reservation, combined) in [
            (AbiHostArch::X86_64, Arm64, Some(23 * GIB), false, 12, 8, 20),
            (AbiHostArch::X86_64, Arm64, Some(23 * GIB), true, 12, 8, 20),
            (
                AbiHostArch::X86_64,
                Arm64,
                Some(23 * GIB - 1),
                false,
                8,
                6,
                16,
            ),
            (AbiHostArch::X86_64, Arm64, Some(11 * GIB), false, 6, 4, 14),
            (AbiHostArch::X86_64, Arm64, Some(11 * GIB), true, 8, 6, 16),
            (AbiHostArch::X86_64, Arm64, None, false, 4, 3, 12),
            (
                AbiHostArch::X86_64,
                X86Guest,
                Some(64 * GIB),
                false,
                8,
                6,
                8,
            ),
            (AbiHostArch::Aarch64, Arm64, Some(64 * GIB), false, 8, 6, 8),
            (
                AbiHostArch::Aarch64,
                X86Guest,
                Some(64 * GIB),
                false,
                8,
                6,
                8,
            ),
        ] {
            let caps =
                ContainerLaunchOptions::for_runtime(ContainerEngine::Podman, ram, cache_free)
                    .with_guest(host, guest, ram)
                    .resources;
            assert_eq!(caps.memory_bytes, limit * GIB, "{host:?} {guest:?} {ram:?}");
            assert_eq!(caps.memory_reservation_bytes, Some(reservation * GIB));
            assert_eq!(caps.memory_swap_bytes, Some(combined * GIB));
            assert_eq!(caps.validate(), Ok(()));
        }
    }

    #[test]
    fn discovers_prepared_runtimes_and_formats_apple_ids() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = PathBuf::from(format!("/tmp/xsim-rt-disc-{nanos}"));
        let child = root.join("ios-26.5");
        assert!(fs::create_dir_all(&child).is_ok());
        let json = serde_json::to_string_pretty(&sample_manifest());
        assert!(json.is_ok());
        if let Ok(body) = json {
            assert!(fs::write(child.join("prepared-manifest.json"), body).is_ok());
        }

        let found = discover_prepared_runtimes(&root);
        let Ok(list) = found else {
            panic!("discovery failed: {found:?}");
        };
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].runtime_identifier,
            "com.apple.CoreSimulator.SimRuntime.iOS-26-5"
        );
        assert_eq!(
            list[0].device_type_identifier,
            "com.apple.CoreSimulator.SimDeviceType.iPhone-17e"
        );
        assert_eq!(list[0].product_family, "iPhone");
        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn discovers_flat_and_two_level_nested_runtimes_and_rejects_broken_entries() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = PathBuf::from(format!("/tmp/xsim-rt-nested-{nanos}"));
        let flat = root.join("prepared-ios26.4");
        let nested_ios = root.join("ios/26.5");
        let nested_ipad = root.join("ipados/26.6");
        for dir in [&flat, &nested_ios, &nested_ipad] {
            assert!(fs::create_dir_all(dir).is_ok());
        }
        let mut m264 = sample_manifest();
        m264.runtime_version = "26.4".to_owned();
        let m265 = sample_manifest();
        let mut m266 = sample_manifest();
        m266.runtime_version = "26.6".to_owned();
        m266.coresim.device_type_name = "iPad Pro 13-inch (M4)".to_owned();
        for (dir, mf) in [(&flat, &m264), (&nested_ios, &m265), (&nested_ipad, &m266)] {
            let body = serde_json::to_string_pretty(mf).unwrap();
            assert!(fs::write(dir.join("prepared-manifest.json"), body).is_ok());
        }

        let list = discover_prepared_runtimes(&root).expect("discover flat + nested");
        let versions: Vec<&str> = list.iter().map(|r| r.version.as_str()).collect();
        assert_eq!(versions, ["26.4", "26.5", "26.6"]);
        assert_eq!(list[2].product_family, "iPad");
        assert!(ensure_runtimes_dir_complete_for_pruning(&root).is_ok());

        // Broken symlink fails closed so destructive cleanup cannot misclassify runtimes.
        #[cfg(unix)]
        {
            let broken = root.join("ios/26.9");
            assert!(std::os::unix::fs::symlink(root.join("missing-target"), &broken).is_ok());
            assert!(discover_prepared_runtimes(&root).is_err());
            assert!(fs::remove_file(&broken).is_ok());
        }

        // Corrupt nested manifest fails closed.
        let bad = root.join("ios/26.7");
        assert!(fs::create_dir_all(&bad).is_ok());
        assert!(fs::write(bad.join("prepared-manifest.json"), "{invalid").is_ok());
        assert!(discover_prepared_runtimes(&root).is_err());
        assert!(fs::remove_dir_all(&bad).is_ok());

        // Incomplete runtime directory without manifest blocks pruning.
        let incomplete = root.join("ios/26.8/RuntimeRoot");
        assert!(fs::create_dir_all(&incomplete).is_ok());
        assert!(ensure_runtimes_dir_complete_for_pruning(&root).is_err());

        assert!(fs::remove_dir_all(&root).is_ok());
    }

    fn sample_launch(engine: ContainerEngine) -> PreparedSessionLaunch {
        PreparedSessionLaunch {
            engine,
            session_id: "simctl-123".to_owned(),
            udid: "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE".to_owned(),
            prepared_dir: PathBuf::from("/tmp/prep"),
            manifest: sample_manifest(),
            session_dir: PathBuf::from("/tmp/sess"),
            socket_dir: PathBuf::from("/tmp/sock"),
            boot_script_host_path: PathBuf::from("/tmp/boot.py"),
            metal_enabled: true,
            debug_logs: false,
            refresh_centihz: 12000,
            boot_profile: "fast".to_owned(),
            frame_trace: false,
            host_tz: None,
            diagnostics: GuestDiagnostics::default(),
        }
    }

    fn assert_common_hardened_flags(argv: &[String]) {
        assert!(argv.windows(2).any(|w| w == ["--cap-drop", "ALL"]));
        assert!(argv.windows(2).any(|w| w == ["--cap-add", "SYS_CHROOT"]));
        assert!(argv.windows(2).any(|w| w == ["--cap-add", "CHOWN"]));
        assert!(argv.windows(2).any(|w| w == ["--cap-add", "SETUID"]));
        assert!(argv.windows(2).any(|w| w == ["--device", "/dev/fuse"]));
        assert!(argv.windows(2).any(|w| w == ["--shm-size", "2g"]));
        assert!(argv.windows(2).any(|w| w == ["--pids-limit", "8192"]));
        let cpus = adaptive_container_cpu_millicores(detect_host_cpu_count()) / 1_000;
        assert!(
            argv.windows(2)
                .any(|w| w == ["--cpus", &format!("{cpus}.000")])
        );
        let memory = ContainerLaunchOptions::for_engine(ContainerEngine::Podman)
            .resources
            .memory_bytes;
        assert!(
            argv.windows(2)
                .any(|w| w == ["--memory", &format!("{memory}b")])
        );
        assert!(!argv.iter().any(|a| a == "seccomp=unconfined"));
    }

    #[test]
    fn docker_bootstrap_group_requires_host_membership() {
        let host = ContainerUidGid {
            uid: 1000,
            gid: 1001,
        };
        assert_eq!(host.docker_identity([27, 1000]), ContainerUidGid::default());
        assert_eq!(host.docker_identity([27, 1002]), host);
        assert_eq!(host.docker_identity([]), host);
        let other = ContainerUidGid {
            uid: 1002,
            gid: 1001,
        };
        assert_eq!(other.docker_identity([1000]), other);
    }

    #[test]
    fn builds_podman_docker_detached_launch_and_exec_spawn_argv() {
        let Ok((prog, podman_argv)) = sample_launch(ContainerEngine::Podman).to_detached_run_argv()
        else {
            panic!("detached argv failed");
        };
        assert_eq!(prog, "podman");
        assert!(podman_argv.contains(&"-d".to_owned()));
        assert!(podman_argv.contains(&"/tmp/sock:/run/xsim:rw,Z".to_owned()));
        assert!(podman_argv.contains(&"--metal-socket".to_owned()));
        assert!(podman_argv.contains(&"fast".to_owned()));
        assert!(!podman_argv.contains(&"XSIM_FRAME_TRACE=1".to_owned()));

        let mut traced = sample_launch(ContainerEngine::Podman);
        traced.frame_trace = true;
        let Ok((_, traced_argv)) = traced.to_detached_run_argv() else {
            panic!("traced detached argv failed");
        };
        assert!(
            traced_argv
                .windows(2)
                .any(|w| w == ["-e", "XSIM_FRAME_TRACE=1"])
        );

        let Ok((dprog, docker_argv)) =
            sample_launch(ContainerEngine::Docker).to_detached_run_argv()
        else {
            panic!("docker argv failed");
        };
        assert_eq!(dprog, "docker");
        assert!(docker_argv.contains(&"/tmp/sock:/run/xsim:rw".to_owned()));
        assert!(podman_argv.contains(&"--userns=keep-id:uid=1000,gid=1000".to_owned()));
        assert!(!docker_argv.iter().any(|arg| arg.starts_with("--userns")));
        let host = ContainerUidGid::from_host_non_root();
        let host_user = format!("{}:{}", host.uid, host.gid);
        for (argv, expected_user) in [
            (&podman_argv, "1000:1000".to_owned()),
            (&docker_argv, host_user),
        ] {
            assert!(
                argv.windows(2)
                    .any(|w| w == ["--user", expected_user.as_str()])
            );
            assert!(!argv.iter().any(|a| a == "0:0"));
            assert!(!argv.windows(2).any(|w| w == ["--cap-add", "SYS_NICE"]));
            assert!(argv.windows(2).any(|w| w == ["--cap-add", "SYS_ADMIN"]));
            assert_common_hardened_flags(argv);
        }
        assert!(
            docker_argv
                .windows(2)
                .any(|w| w == ["--blkio-weight", "500"])
        );
        assert_eq!(
            podman_argv
                .windows(2)
                .any(|w| w == ["--blkio-weight", "500"]),
            current_cgroup_has_io_controller()
        );
        assert!(
            docker_argv
                .windows(2)
                .any(|w| w == ["--security-opt", "apparmor=unconfined"])
        );
    }

    #[test]
    fn programs_can_write_only_an_existing_recording_of_the_cache() -> std::io::Result<()> {
        let cache = PathBuf::from(format!("/tmp/xsim-cache-mount-{}", std::process::id()));
        fs::create_dir_all(&cache)?;
        let mut launch = sample_launch(ContainerEngine::Podman);
        if let Some(meta) = &mut launch.manifest.dyld_cache {
            meta.path.clone_from(&cache);
        }
        let mounts = || {
            launch
                .to_detached_run_argv()
                .map(|(_, argv)| argv.join(" "))
        };
        let read_only = format!("{}:{CONTAINER_DYLD_CACHE_MOUNT}:ro", cache.display());
        let recorded = format!("{}/recorded:{CONTAINER_RECORDED_MOUNT}:rw", cache.display());
        let argv = mounts().map_err(std::io::Error::other)?;
        assert!(
            argv.contains(&read_only) && !argv.contains("recorded"),
            "{argv}"
        );
        fs::write(cache.join(RECORDED), "")?;
        let argv = mounts().map_err(std::io::Error::other)?;
        assert!(
            argv.contains(&read_only) && argv.contains(&recorded),
            "{argv}"
        );
        fs::remove_dir_all(cache)
    }

    #[test]
    fn mounts_runtime_root_at_overlay_and_overrides_only_system_libs() {
        for engine in [ContainerEngine::Podman, ContainerEngine::Docker] {
            let Ok((_, argv)) = sample_launch(engine).to_detached_run_argv() else {
                panic!("detached argv failed");
            };
            assert!(
                argv.windows(2)
                    .any(|w| w == ["-v", "/tmp/rt:/var/lib/xsim/overlay:ro"])
            );
            assert!(argv.windows(2).any(|w| {
                w == [
                    "-v",
                    "/tmp/ovl/usr/lib/system:/var/lib/xsim/overlay/usr/lib/system:ro",
                ]
            }));
            assert!(
                !argv
                    .windows(2)
                    .any(|w| w == ["-v", "/tmp/ovl:/var/lib/xsim/overlay:ro"])
            );
            assert!(!argv.windows(2).any(|w| {
                w == [
                    "-v",
                    "/tmp/rt/Applications:/var/lib/xsim/overlay/Applications:ro",
                ]
            }));
        }
    }

    #[test]
    fn sets_docker_nofile_ulimit_and_leaves_podman_unset() {
        let docker_opts = ContainerLaunchOptions::for_engine(ContainerEngine::Docker);
        assert_eq!(
            docker_opts.resources.nofile_limit,
            Some(DEFAULT_CONTAINER_NOFILE_LIMIT)
        );
        let (_, docker_argv) = sample_launch(ContainerEngine::Docker)
            .to_detached_run_argv_with_options(&docker_opts)
            .unwrap();
        assert!(
            docker_argv
                .windows(2)
                .any(|w| w == ["--ulimit", "nofile=65536:65536"])
        );

        let podman_opts = ContainerLaunchOptions::for_engine(ContainerEngine::Podman);
        assert_eq!(podman_opts.resources.nofile_limit, None);
        let (_, podman_argv) = sample_launch(ContainerEngine::Podman)
            .to_detached_run_argv_with_options(&podman_opts)
            .unwrap();
        assert!(!podman_argv.iter().any(|a| a == "--ulimit"));
    }

    #[test]
    fn gates_podman_blkio_weight_on_io_controller() {
        let (_, podman_no_io) = sample_launch(ContainerEngine::Podman)
            .to_detached_run_argv_with_options(
                &ContainerLaunchOptions::for_engine_with_io_controller(
                    ContainerEngine::Podman,
                    false,
                ),
            )
            .unwrap();
        assert!(!podman_no_io.iter().any(|a| a == "--blkio-weight"));
        let (_, podman_with_io) = sample_launch(ContainerEngine::Podman)
            .to_detached_run_argv_with_options(
                &ContainerLaunchOptions::for_engine_with_io_controller(
                    ContainerEngine::Podman,
                    true,
                ),
            )
            .unwrap();
        assert!(
            podman_with_io
                .windows(2)
                .any(|w| w == ["--blkio-weight", "500"])
        );
    }

    #[test]
    fn enforces_custom_seccomp_and_io_caps() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let sec_dir = PathBuf::from(format!("/tmp/xsim-sec-{nanos}"));
        let profile = write_seccomp_profile(&sec_dir).unwrap();
        let profile_text = fs::read_to_string(&profile).unwrap();
        assert!(profile_text.contains("mount"));
        assert!(profile_text.contains("kexec_load"));
        assert!(profile_text.contains("SCMP_ACT_ERRNO"));
        assert!(profile_text.contains("personality"));
        assert!(profile_text.contains("fchmodat2"));
        let mut hardened = ContainerLaunchOptions::for_engine(ContainerEngine::Docker);
        hardened.isolation.seccomp = ContainerSeccompPosture::CustomProfile(profile.clone());
        hardened.isolation.no_new_privileges = true;
        hardened.resources.cgroup_parent = Some("xsim-fleet.slice".to_owned());
        hardened.resources.io_limits.push(BlockIoDeviceLimit {
            device: PathBuf::from("/dev/nvme0n1"),
            read_bps: Some(100_000_000),
            write_bps: Some(50_000_000),
            read_iops: Some(2000),
            write_iops: None,
        });
        let (_, argv) = sample_launch(ContainerEngine::Docker)
            .to_detached_run_argv_with_options(&hardened)
            .unwrap();
        let sec_opt = format!("seccomp={}", profile.display());
        assert!(
            argv.windows(2)
                .any(|w| w == ["--security-opt", sec_opt.as_str()])
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["--security-opt", "no-new-privileges:true"])
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["--cgroup-parent", "xsim-fleet.slice"])
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["--device-read-bps", "/dev/nvme0n1:100000000"])
        );
        assert!(fs::remove_dir_all(&sec_dir).is_ok());
    }

    #[test]
    fn refuses_invalid_uid_caps_and_seccomp() {
        let mut opts = ContainerLaunchOptions::for_engine(ContainerEngine::Docker);
        opts.isolation.identity.uid = 0;
        assert!(
            sample_launch(ContainerEngine::Docker)
                .to_detached_run_argv_with_options(&opts)
                .is_err()
        );
        let mut keep_id_mixed = ContainerLaunchOptions::for_engine(ContainerEngine::Podman);
        keep_id_mixed.isolation.identity = ContainerUidGid { uid: 0, gid: 1000 };
        assert!(keep_id_mixed.validate().is_err());
        opts = ContainerLaunchOptions::for_engine(ContainerEngine::Docker);
        opts.isolation.added_caps.push("bad-cap".to_owned());
        assert!(opts.validate().is_err());
        opts = ContainerLaunchOptions::for_engine(ContainerEngine::Docker);
        opts.isolation.seccomp = ContainerSeccompPosture::CustomProfile(PathBuf::from("rel.json"));
        assert!(opts.validate().is_err());
        assert!(write_seccomp_profile(Path::new("rel_dir")).is_err());
    }

    #[test]
    fn refuses_invalid_resource_and_io_bounds() {
        let cases = [
            ContainerResourceCaps {
                memory_bytes: 64 * 1024 * 1024,
                ..Default::default()
            },
            ContainerResourceCaps {
                memory_swap_bytes: Some(1024),
                ..Default::default()
            },
            ContainerResourceCaps {
                memory_reservation_bytes: Some(DEFAULT_CONTAINER_MEMORY_BYTES + 1),
                ..Default::default()
            },
            ContainerResourceCaps {
                cpus_millicores: 50,
                ..Default::default()
            },
            ContainerResourceCaps {
                pids_limit: 8,
                ..Default::default()
            },
            ContainerResourceCaps {
                shm_size_bytes: 1024,
                ..Default::default()
            },
            ContainerResourceCaps {
                blkio_weight: Some(5),
                ..Default::default()
            },
            ContainerResourceCaps {
                nofile_limit: Some(1024),
                ..Default::default()
            },
            ContainerResourceCaps {
                cgroup_parent: Some("bad slice".to_owned()),
                ..Default::default()
            },
            ContainerResourceCaps {
                io_limits: vec![BlockIoDeviceLimit {
                    device: PathBuf::from("rel/dev"),
                    read_bps: Some(1),
                    write_bps: None,
                    read_iops: None,
                    write_iops: None,
                }],
                ..Default::default()
            },
            ContainerResourceCaps {
                io_limits: vec![BlockIoDeviceLimit {
                    device: PathBuf::from("/dev/nvme0n1"),
                    read_bps: Some(0),
                    write_bps: None,
                    read_iops: None,
                    write_iops: None,
                }],
                ..Default::default()
            },
        ];
        for res in cases {
            let mut bad_opts = ContainerLaunchOptions::for_engine(ContainerEngine::Docker);
            bad_opts.resources = res;
            assert!(bad_opts.validate().is_err());
        }
    }

    #[test]
    fn builds_exec_spawn_argv_with_default_stdio() {
        let spawn_env = SpawnEnv {
            sim_label: "org.xsim.device.U.launchd_sim".to_owned(),
            overlay_darwin: "/Volumes/SystemRoot/var/lib/xsim/overlay".to_owned(),
            helpers_darwin: "/Volumes/SystemRoot/usr/local/libexec/xsim/helpers".to_owned(),
            liblaunch_sim:
                "/Volumes/SystemRoot/var/lib/xsim/overlay/usr/lib/system/host/liblaunch_sim.dylib"
                    .to_owned(),
            data_darwin: "/Volumes/SystemRoot/var/lib/xsim/session/device/data".to_owned(),
            logs_darwin: "/Volumes/SystemRoot/var/lib/xsim/session/logs".to_owned(),
            env: BTreeMap::from([("A_KEY".to_owned(), "1".to_owned())]),
        };
        let (exec_bin, exec_argv) = build_exec_spawn_argv(
            ContainerEngine::Podman,
            "xsim-simctl-123",
            &spawn_env,
            "/Volumes/SystemRoot/var/lib/xsim/session/logs/out.log",
            "/Volumes/SystemRoot/var/lib/xsim/session/logs/err.log",
            "/bin/launchctl",
            &["list".to_owned()],
        );
        assert_eq!(exec_bin, "podman");
        assert!(exec_argv.contains(&"XSIM_BOOTSTRAP_SPAWN_DEFAULT_STDIO=1".to_owned()));
        assert!(
            exec_argv
                .contains(&"/Volumes/SystemRoot/var/lib/xsim/overlay/bin/launchctl".to_owned())
        );
        assert!(exec_argv.contains(&"A_KEY=1".to_owned()));
        assert!(
            exec_argv.ends_with(&[
                "XSIM_SPAWN_STDOUT_PATH=/Volumes/SystemRoot/var/lib/xsim/session/logs/out.log"
                    .to_owned(),
                "XSIM_SPAWN_STDERR_PATH=/Volumes/SystemRoot/var/lib/xsim/session/logs/err.log"
                    .to_owned(),
            ])
        );
    }

    #[test]
    fn merges_simctl_child_env_and_appends_dyld_insert_libraries() {
        let spawn_env = SpawnEnv {
            sim_label: "org.xsim.device.U.launchd_sim".to_owned(),
            overlay_darwin: "/Volumes/SystemRoot/var/lib/xsim/overlay".to_owned(),
            helpers_darwin: "/Volumes/SystemRoot/usr/local/libexec/xsim/helpers".to_owned(),
            liblaunch_sim:
                "/Volumes/SystemRoot/var/lib/xsim/overlay/usr/lib/system/host/liblaunch_sim.dylib"
                    .to_owned(),
            data_darwin: "/Volumes/SystemRoot/var/lib/xsim/session/device/data".to_owned(),
            logs_darwin: "/Volumes/SystemRoot/var/lib/xsim/session/logs".to_owned(),
            env: BTreeMap::from([
                ("A_KEY".to_owned(), "1".to_owned()),
                (
                    "DYLD_INSERT_LIBRARIES".to_owned(),
                    "/base/libA.dylib".to_owned(),
                ),
            ]),
        };
        let extra = BTreeMap::from([
            (
                "DYLD_INSERT_LIBRARIES".to_owned(),
                "/extra/libB.dylib".to_owned(),
            ),
            (
                "DYLD_FRAMEWORK_PATH".to_owned(),
                "/tmp/Frameworks".to_owned(),
            ),
            ("A_KEY".to_owned(), "2".to_owned()),
        ]);
        let (_bin, merged_argv) = build_exec_spawn_argv_with_env(
            ContainerEngine::Podman,
            "xsim-simctl-123",
            &spawn_env,
            "/out.log",
            "/err.log",
            "/Developer/usr/bin/xctest",
            &[],
            &extra,
        );
        assert!(
            merged_argv
                .contains(&"DYLD_INSERT_LIBRARIES=/base/libA.dylib:/extra/libB.dylib".to_owned())
        );
        assert!(merged_argv.contains(&"DYLD_FRAMEWORK_PATH=/tmp/Frameworks".to_owned()));
        assert!(merged_argv.contains(&"A_KEY=2".to_owned()));
    }

    #[test]
    fn detects_cgroup_io_controller_delegation_safely() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = PathBuf::from(format!("/tmp/xsim-cg-{nanos}"));
        let proc_cg = root.join("proc_cgroup");
        let cg_mount = root.join("cgroup");
        let slice_dir = cg_mount.join("user.slice/user-1000.slice/user@1000.service");
        assert!(fs::create_dir_all(&slice_dir).is_ok());

        // Missing proc cgroup must fall back conservatively to false.
        assert!(!cgroup_supports_io_controller(&proc_cg, &cg_mount));

        // Rootless cgroup v2 delegating only cpu memory pids omits io.
        assert!(
            fs::write(
                &proc_cg,
                "0::/user.slice/user-1000.slice/user@1000.service\n"
            )
            .is_ok()
        );
        assert!(fs::write(slice_dir.join("cgroup.controllers"), "cpu memory pids\n").is_ok());
        assert!(!cgroup_supports_io_controller(&proc_cg, &cg_mount));

        // Adding `io` enables default Podman blkio_weight.
        assert!(fs::write(slice_dir.join("cgroup.controllers"), "cpu io memory pids\n").is_ok());
        assert!(cgroup_supports_io_controller(&proc_cg, &cg_mount));

        // Root unified hierarchy (`0::/`) checks `<mount>/cgroup.controllers`.
        assert!(fs::write(&proc_cg, "0::/\n").is_ok());
        assert!(
            fs::write(
                cg_mount.join("cgroup.controllers"),
                "cpuset cpu io memory\n"
            )
            .is_ok()
        );
        assert!(cgroup_supports_io_controller(&proc_cg, &cg_mount));

        // Cgroup v1 blkio fallback checks `blkio/<rel>/blkio.weight`.
        let v1_dir = cg_mount.join("blkio/user.slice");
        assert!(fs::create_dir_all(&v1_dir).is_ok());
        assert!(fs::write(&proc_cg, "4:blkio:/user.slice\n").is_ok());
        assert!(!cgroup_supports_io_controller(&proc_cg, &cg_mount));
        assert!(fs::write(v1_dir.join("blkio.weight"), "500\n").is_ok());
        assert!(cgroup_supports_io_controller(&proc_cg, &cg_mount));

        assert!(fs::remove_dir_all(&root).is_ok());
    }

    #[test]
    fn parses_proc_meminfo_total() {
        let text = "MemTotal:       16384000 kB\nMemFree:  1 kB\n";
        assert_eq!(
            parse_proc_meminfo_total_bytes(text),
            Some(16_384_000 * 1024)
        );
        assert_eq!(parse_proc_meminfo_total_bytes("MemFree: 1 kB\n"), None);
        assert_eq!(parse_proc_meminfo_total_bytes("MemTotal: abc kB\n"), None);
        assert_eq!(parse_proc_meminfo_total_bytes("MemTotal: 5 MB\n"), None);
        assert_eq!(parse_proc_meminfo_total_bytes(""), None);
    }

    #[test]
    fn adaptive_memory_caps_cover_all_tiers() {
        assert_eq!(adaptive_container_memory_caps(None), (4 * GIB, 3 * GIB));
        assert_eq!(
            adaptive_container_memory_caps(Some(64 * GIB)),
            (8 * GIB, 6 * GIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(15 * GIB)),
            (8 * GIB, 6 * GIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(15 * GIB - 1)),
            (6 * GIB, 4 * GIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(11 * GIB)),
            (6 * GIB, 4 * GIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(11 * GIB - 1)),
            (4 * GIB, 3 * GIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(7 * GIB)),
            (4 * GIB, 3 * GIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(7 * GIB - 1)),
            (7 * GIB / 2 - 1, (7 * GIB / 2 - 1) / 4 * 3)
        );
    }

    #[test]
    fn usable_ram_accounts_for_reserved_vm_memory() {
        assert_eq!(
            adaptive_container_memory_caps(Some(116 * GIB / 10)),
            (6 * GIB, 4 * GIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(155 * GIB / 10)),
            (8 * GIB, 6 * GIB)
        );
    }

    #[test]
    fn adaptive_memory_caps_scale_down_on_small_hosts() {
        assert_eq!(
            adaptive_container_memory_caps(Some(6 * GIB)),
            (3 * GIB, 2304 * MIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(2 * GIB)),
            (2 * GIB, 1536 * MIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(GIB)),
            (2 * GIB, 1536 * MIB)
        );
        assert_eq!(
            adaptive_container_memory_caps(Some(0)),
            (2 * GIB, 1536 * MIB)
        );
    }

    #[test]
    fn adaptive_cpu_quota_reserves_host_capacity_and_caps_large_hosts() {
        for (host, expected) in [
            (None, 4_000),
            (Some(0), 4_000),
            (Some(2), 4_000),
            (Some(4), 4_000),
            (Some(5), 4_000),
            (Some(6), 5_000),
            (Some(7), 6_000),
            (Some(8), 6_000),
            (Some(12), 10_000),
            (Some(14), 12_000),
            (Some(32), 12_000),
            (Some(u32::MAX), 12_000),
        ] {
            assert_eq!(
                adaptive_container_cpu_millicores(host),
                expected,
                "{host:?}"
            );
        }
    }

    #[test]
    fn both_engines_apply_host_cpu_and_memory_caps() {
        for engine in [ContainerEngine::Podman, ContainerEngine::Docker] {
            let opts = ContainerLaunchOptions::for_engine_with_host_resources(
                engine,
                false,
                Some(16 * GIB),
                Some(12),
            );
            assert_eq!(opts.resources.cpus_millicores, 10_000);
            assert_eq!(opts.resources.memory_bytes, 8 * GIB);
            assert_eq!(opts.resources.memory_reservation_bytes, Some(6 * GIB));
            let (_, argv) = sample_launch(engine)
                .to_detached_run_argv_with_options(&opts)
                .unwrap();
            assert!(argv.windows(2).any(|w| w == ["--cpus", "10.000"]));
        }
    }

    #[test]
    fn dense_ci_presets_set_limit_reservation_swap_and_cpu_on_both_engines() {
        for engine in [ContainerEngine::Podman, ContainerEngine::Docker] {
            let base = ContainerLaunchOptions::for_engine_with_host_resources(
                engine,
                false,
                Some(24 * GIB),
                Some(12),
            );
            for (name, scale, limit, reservation) in [
                ("lavapipe-1x", 1, 6 * GIB, 2 * GIB),
                ("lavapipe-2x", 2, 6 * GIB, 2560 * MIB),
            ] {
                let mut env = BTreeMap::from([("XSIM_CI_PROFILE".into(), name.into())]);
                let opts = base.clone().with_ci_profile(&env).unwrap();
                assert_eq!(opts.display_scale, Some(scale));
                let (_, argv) = sample_launch(engine)
                    .to_detached_run_argv_with_options(&opts)
                    .unwrap();
                for (flag, bytes) in [
                    ("--memory", limit),
                    ("--memory-swap", limit),
                    ("--memory-reservation", reservation),
                ] {
                    assert!(argv.windows(2).any(|w| w == [flag, &format!("{bytes}b")]));
                }
                assert!(argv.windows(2).any(|w| w == ["--cpus", "8.000"]));
                env.insert("XSIM_DISPLAY_SCALE".into(), "3".into());
                let scaled = base.clone().with_ci_profile(&env).unwrap();
                assert_eq!(scaled.display_scale, Some(3));
                assert_eq!(scaled.resources, opts.resources);
            }
        }
    }

    #[test]
    fn lavapipe_cpu_quota_tracks_host_capacity_up_to_eight_cores() {
        for name in ["lavapipe-1x", "lavapipe-2x"] {
            let env = BTreeMap::from([("XSIM_CI_PROFILE".into(), name.into())]);
            for cpus in [
                None,
                Some(2),
                Some(7),
                Some(9),
                Some(10),
                Some(12),
                Some(32),
            ] {
                let opts = ContainerLaunchOptions::for_engine_with_host_resources(
                    ContainerEngine::Docker,
                    true,
                    Some(24 * GIB),
                    cpus,
                )
                .with_ci_profile(&env)
                .unwrap();
                assert_eq!(
                    opts.resources.cpus_millicores,
                    adaptive_container_cpu_millicores(cpus).min(8_000)
                );
            }
        }
    }

    #[test]
    fn dense_caps_require_a_named_profile_and_never_raise_small_host_limits() {
        let base = ContainerLaunchOptions::for_engine_with_host_resources(
            ContainerEngine::Docker,
            true,
            Some(32 * GIB),
            Some(12),
        );
        let mut env = BTreeMap::from([
            ("XSIM_GPU_BACKEND".into(), "lavapipe".into()),
            ("XSIM_DISPLAY_SCALE".into(), "1".into()),
        ]);
        for name in [None, Some("default")] {
            if let Some(value) = name {
                env.insert("XSIM_CI_PROFILE".into(), value.into());
            }
            assert_eq!(
                base.clone().with_ci_profile(&env).unwrap().resources,
                base.resources
            );
        }
        let small = ContainerLaunchOptions::for_engine_with_host_specs(
            ContainerEngine::Podman,
            false,
            Some(4 * GIB),
        );
        env.insert("XSIM_CI_PROFILE".into(), "lavapipe-2x".into());
        let caps = small.with_ci_profile(&env).unwrap().resources;
        assert_eq!(caps.memory_bytes, 2 * GIB);
        assert_eq!(caps.memory_reservation_bytes, Some(1536 * MIB));
        assert_eq!(caps.memory_swap_bytes, Some(2 * GIB));
    }

    #[test]
    fn launch_options_apply_host_specs_to_cgroup_flags() {
        let big = ContainerLaunchOptions::for_engine_with_host_specs(
            ContainerEngine::Docker,
            true,
            Some(32 * GIB),
        );
        assert_eq!(big.resources.memory_bytes, 8 * GIB);
        assert_eq!(
            big.resources.cpus_millicores,
            DEFAULT_CONTAINER_CPU_MILLICORES
        );
        assert_eq!(big.resources.memory_swap_bytes, Some(8 * GIB));
        assert_eq!(big.resources.memory_reservation_bytes, Some(6 * GIB));
        let (_, argv) = sample_launch(ContainerEngine::Docker)
            .to_detached_run_argv_with_options(&big)
            .unwrap();
        assert!(argv.windows(2).any(|w| w == ["--memory", "8589934592b"]));
        assert!(
            argv.windows(2)
                .any(|w| w == ["--memory-reservation", "6442450944b"])
        );
        let fallback =
            ContainerLaunchOptions::for_engine_with_io_controller(ContainerEngine::Docker, true);
        assert_eq!(
            fallback.resources.cpus_millicores,
            DEFAULT_CONTAINER_CPU_MILLICORES
        );
        assert_eq!(
            fallback.resources.memory_bytes,
            DEFAULT_CONTAINER_MEMORY_BYTES
        );
        let limited = ContainerResourceCaps::default().with_memory_limit(GIB);
        assert_eq!(limited.memory_swap_bytes, Some(GIB));
        assert_eq!(limited.memory_reservation_bytes, Some(GIB / 4 * 3));
        assert!(limited.validate().is_ok());
    }

    #[test]
    fn forwards_host_tz_and_diag_env_only_when_valid() {
        let mut launch = sample_launch(ContainerEngine::Podman);
        let (_, argv) = launch.to_detached_run_argv().unwrap();
        assert!(!argv.iter().any(|a| a.starts_with("XSIM_HOST_TZ=")));
        launch.host_tz = Some("Europe/Paris".to_owned());
        launch.diagnostics = GuestDiagnostics {
            iosurface_diag: true,
            capture_ui_daemon_logs: true,
        };
        let (_, argv) = launch.to_detached_run_argv().unwrap();
        for kv in [
            "XSIM_HOST_TZ=Europe/Paris",
            "XSIM_IOSURFACE_DIAG=1",
            "XSIM_CAPTURE_UI_DAEMON_LOGS=1",
        ] {
            assert!(argv.windows(2).any(|w| w == ["-e", kv]), "{kv}");
        }
        launch.host_tz = Some("../../etc/passwd".to_owned());
        let (_, argv) = launch.to_detached_run_argv().unwrap();
        assert!(!argv.iter().any(|a| a.starts_with("XSIM_HOST_TZ=")));
    }

    #[test]
    fn emits_isolated_network_by_default_and_supports_opt_in_host_and_etc_overlay() {
        let (_, podman_argv) = sample_launch(ContainerEngine::Podman)
            .to_detached_run_argv()
            .unwrap();
        assert!(
            podman_argv.contains(
                &"--network=pasta:-T,none,-U,none,-t,none,-u,none,--no-map-gw".to_owned()
            )
        );
        assert!(!podman_argv.contains(&"--network=host".to_owned()));

        let (_, docker_argv) = sample_launch(ContainerEngine::Docker)
            .to_detached_run_argv()
            .unwrap();
        assert!(!docker_argv.contains(&"--network=host".to_owned()));
        assert!(
            !docker_argv
                .iter()
                .any(|arg| arg.starts_with("--network=pasta:"))
        );

        let mut host_docker = ContainerLaunchOptions::for_engine(ContainerEngine::Docker);
        host_docker.isolation.network = ContainerNetworkMode::Host;
        let (_, host_docker_argv) = sample_launch(ContainerEngine::Docker)
            .to_detached_run_argv_with_options(&host_docker)
            .unwrap();
        assert!(host_docker_argv.contains(&"--network=host".to_owned()));

        let mut pasta_podman = ContainerLaunchOptions::for_engine(ContainerEngine::Podman);
        pasta_podman.isolation.network = ContainerNetworkMode::PastaLoopback;
        let (_, pasta_argv) = sample_launch(ContainerEngine::Podman)
            .to_detached_run_argv_with_options(&pasta_podman)
            .unwrap();
        assert!(pasta_argv.contains(&"--network=pasta:-T,auto,-t,none,-u,none".to_owned()));

        for engine in [ContainerEngine::Podman, ContainerEngine::Docker] {
            let mut isolated = ContainerLaunchOptions::for_engine(engine);
            isolated.isolation.network = ContainerNetworkMode::EngineDefault;
            let (_, iso_argv) = sample_launch(engine)
                .to_detached_run_argv_with_options(&isolated)
                .unwrap();
            assert!(!iso_argv.iter().any(|arg| arg == "--network=host"));
            assert!(
                !iso_argv
                    .iter()
                    .any(|arg| arg.starts_with("--network=pasta:"))
            );
        }

        let mut bad_etc = ContainerLaunchOptions::for_engine(ContainerEngine::Docker);
        bad_etc.etc_overlay_dir = Some(PathBuf::from("rel/etc"));
        assert!(bad_etc.validate().is_err());

        let mut with_etc = ContainerLaunchOptions::for_engine(ContainerEngine::Docker);
        with_etc.etc_overlay_dir = Some(PathBuf::from("/run/user/1000/xs/dev/etc"));
        let (_, argv) = sample_launch(ContainerEngine::Docker)
            .to_detached_run_argv_with_options(&with_etc)
            .unwrap();
        for name in ["hostname", "hosts", "resolv.conf"] {
            assert!(argv.contains(&format!("/run/user/1000/xs/dev/etc/{name}:/etc/{name}:ro")));
        }
        for (uid, mounted) in [(1000, false), (1001, true)] {
            with_etc.isolation.identity = ContainerUidGid { uid, gid: 1000 };
            let (_, argv) = sample_launch(ContainerEngine::Docker)
                .to_detached_run_argv_with_options(&with_etc)
                .unwrap();
            for name in ["passwd", "group"] {
                let mount = format!("/run/user/1000/xs/dev/etc/{name}:/etc/{name}:ro");
                assert_eq!(argv.contains(&mount), mounted, "{uid} {name}");
            }
        }
    }

    #[test]
    fn external_boot_script_requires_a_readiness_file() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(format!("/tmp/xsim-missing-boot-companion-{nanos}"));
        fs::create_dir(&root).unwrap();
        let mut launch = sample_launch(ContainerEngine::Podman);
        launch.boot_script_host_path = root.join("in_container_boot.py");
        fs::write(&launch.boot_script_host_path, EMBEDDED_IN_CONTAINER_BOOT_PY).unwrap();
        let error = launch.to_detached_run_argv().unwrap_err();
        assert_eq!(
            error,
            RuntimeSpecError::MissingHostFile {
                field: "boot companion mount",
                path: root.join("in_container_boot_readiness.py"),
            }
        );
        fs::create_dir(root.join("in_container_boot_readiness.py")).unwrap();
        let opts = ContainerLaunchOptions::for_engine(launch.engine);
        assert_eq!(
            launch.to_detached_run_argv_with_options(&opts).unwrap_err(),
            error.to_string()
        );
        launch.session_dir = root.clone();
        assert!(launch.to_detached_run_argv().is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mounts_external_readiness_companion_read_only_when_present() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(format!("/tmp/xsim-boot-mounts-{nanos}"));
        fs::create_dir(&root).unwrap();
        let mut launch = sample_launch(ContainerEngine::Podman);
        launch.boot_script_host_path = root.join("in_container_boot.py");
        let sibling = root.join("in_container_boot_readiness.py");
        let mount = format!("{}:{CONTAINER_BOOT_READINESS_MOUNT}:ro", sibling.display());
        let (_, without) = launch.to_detached_run_argv().unwrap();
        assert!(
            !without
                .iter()
                .any(|arg| arg.contains(CONTAINER_BOOT_READINESS_MOUNT))
        );
        fs::write(&launch.boot_script_host_path, EMBEDDED_IN_CONTAINER_BOOT_PY).unwrap();
        fs::write(&sibling, EMBEDDED_IN_CONTAINER_BOOT_READINESS_PY).unwrap();
        let (_, external) = launch.to_detached_run_argv().unwrap();
        let script_mount = format!(
            "{}:{CONTAINER_BOOT_SCRIPT_MOUNT}:ro",
            launch.boot_script_host_path.display()
        );
        assert!(external.windows(2).any(|w| w == ["-v", &script_mount]));
        assert!(external.windows(2).any(|w| w == ["-v", &mount]));
        assert!(external.contains(&format!(
            "{}:{CONTAINER_SESSION_MOUNT}:rw",
            launch.session_dir.display()
        )));
        launch.session_dir = root.clone();
        let (_, staged) = launch.to_detached_run_argv().unwrap();
        assert!(staged.contains(&format!(
            "{}:{CONTAINER_SESSION_MOUNT}:rw,Z",
            root.display()
        )));
        assert!(
            !staged
                .iter()
                .any(|arg| arg.contains(CONTAINER_BOOT_READINESS_MOUNT))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn darling_disables_container_labels_only_on_enforcing_hosts() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(format!("/tmp/xsim-selinux-{nonce}"));
        fs::create_dir(&dir).unwrap();
        let enforce = dir.join("enforce");
        for (value, disabled) in [
            (None, false),
            (Some("0"), false),
            (Some("1"), true),
            (Some("1\n"), true),
            (Some(""), false),
            (Some("10"), false),
        ] {
            if let Some(value) = value {
                fs::write(&enforce, value).unwrap();
            }
            for engine in [ContainerEngine::Podman, ContainerEngine::Docker] {
                let launch = sample_launch(engine);
                let mut opts = ContainerLaunchOptions::for_engine_with_io_controller(engine, true);
                opts.isolation.identity = ContainerUidGid::default();
                opts.isolation.seccomp =
                    ContainerSeccompPosture::CustomProfile("/tmp/sess/xsim-seccomp.json".into());
                opts.isolation.configure_selinux(&enforce);
                let (_, argv) = launch.to_detached_run_argv_with_options(&opts).unwrap();
                let pair = |flag: &str, arg: &str| argv.windows(2).any(|w| w == [flag, arg]);
                assert_eq!(pair("--security-opt", "label=disable"), disabled);
                assert!(pair(
                    "--security-opt",
                    "seccomp=/tmp/sess/xsim-seccomp.json"
                ));
                assert!(pair("--cap-drop", "ALL"));
                assert!(pair("--cap-add", "SYS_ADMIN"));
                assert!(pair("--user", "1000:1000"));
                assert!(pair("-v", "/tmp/rt:/var/lib/xsim/overlay:ro"));
                assert!(pair(
                    "-v",
                    &format!("/tmp/prep:{CONTAINER_PREPARED_MOUNT}:ro")
                ));
                assert!(
                    !argv
                        .iter()
                        .any(|arg| arg == "--privileged" || arg == "seccomp=unconfined")
                );
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn managed_docker_session_and_socket_are_private_on_selinux() {
        let mut launch = sample_launch(ContainerEngine::Docker);
        launch.boot_script_host_path = launch.session_dir.join("in_container_boot.py");
        let (_, argv) = launch.to_detached_run_argv().unwrap();
        assert!(argv.contains(&format!("/tmp/sess:{CONTAINER_SESSION_MOUNT}:rw,Z")));
        assert!(argv.contains(&format!("/tmp/sock:{CONTAINER_SOCKET_MOUNT}:rw,Z")));
        assert!(!argv.iter().any(|arg| arg.ends_with(":ro,Z")));
    }

    #[test]
    fn skips_single_file_bind_mount_when_boot_script_is_inside_session_dir() {
        let mut in_session = sample_launch(ContainerEngine::Podman);
        in_session.boot_script_host_path = in_session.session_dir.join("in_container_boot.py");
        let (_, argv) = in_session.to_detached_run_argv().unwrap();
        assert!(
            !argv
                .iter()
                .any(|arg| arg.contains(CONTAINER_BOOT_SCRIPT_MOUNT))
        );
        assert!(argv.windows(2).any(|w| {
            w == [
                "python3",
                &format!("{CONTAINER_SESSION_MOUNT}/in_container_boot.py"),
            ]
        }));

        let external = sample_launch(ContainerEngine::Podman);
        let (_, ext_argv) = external.to_detached_run_argv().unwrap();
        assert!(ext_argv.contains(&format!("/tmp/boot.py:{CONTAINER_BOOT_SCRIPT_MOUNT}:ro")));
        assert!(
            ext_argv
                .windows(2)
                .any(|w| w == ["python3", CONTAINER_BOOT_SCRIPT_MOUNT])
        );
    }
}
