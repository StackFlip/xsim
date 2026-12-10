//! Prepared iOS runtime manifest discovery, detached OCI launch specs, and `spawn` argv builders.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    CONTAINER_CORESIM_MOUNT, CONTAINER_OVERLAY_MOUNT, CONTAINER_PREFIX_MOUNT,
    CONTAINER_PREPARED_MOUNT, CONTAINER_RUNTIME_MOUNT, CONTAINER_SESSION_MOUNT,
    CONTAINER_SOCKET_MOUNT, ContainerEngine, RuntimeSpecError,
};

/// Embedded `in_container_boot.py` entrypoint staged cleanly alongside device sessions.
pub const EMBEDDED_IN_CONTAINER_BOOT_PY: &str =
    include_str!("../../../runtime/in_container_boot.py");
/// In-container read-only mount point for staged `dyld_sim_shared_cache` files.
pub const CONTAINER_DYLD_CACHE_MOUNT: &str = "/var/lib/xsim/dyld-cache";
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

impl PreparedRuntimeManifest {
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

/// Scan `runtimes_dir` directly and 1 directory deep for `prepared-manifest.json`.
///
/// # Errors
/// Returns an error string when directory enumeration or manifest parsing fails.
pub fn discover_prepared_runtimes(runtimes_dir: &Path) -> Result<Vec<DiscoveredRuntime>, String> {
    if !runtimes_dir.exists() {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    if runtimes_dir.join("prepared-manifest.json").is_file() {
        candidates.push(runtimes_dir.to_path_buf());
    }
    if let Ok(entries) = fs::read_dir(runtimes_dir) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if dir.is_dir() && dir.join("prepared-manifest.json").is_file() {
                candidates.push(dir);
            }
        }
    }
    candidates.sort();
    let mut runtimes = Vec::with_capacity(candidates.len());
    for prepared_dir in candidates {
        let resolved_dir = prepared_dir
            .canonicalize()
            .unwrap_or_else(|_| prepared_dir.clone());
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
}

impl PreparedSessionLaunch {
    /// Build detached `(program, argv)` matching `runtime/boot_session.py::build_session_container_argv`.
    ///
    /// # Errors
    /// Returns [`RuntimeSpecError`] on relative host paths or invalid `session_id` / empty `image`.
    pub fn to_detached_run_argv(&self) -> Result<(&'static str, Vec<String>), RuntimeSpecError> {
        self.validate()?;
        let mut argv = vec![
            "run".to_owned(),
            "-d".to_owned(),
            "--name".to_owned(),
            format!("xsim-{}", self.session_id),
            "--user".to_owned(),
            "0:0".to_owned(),
            "--device".to_owned(),
            "/dev/fuse".to_owned(),
            "--cap-add".to_owned(),
            "SYS_ADMIN".to_owned(),
            "--cap-add".to_owned(),
            "SYS_PTRACE".to_owned(),
            "--cap-add".to_owned(),
            "SYS_NICE".to_owned(),
            "--security-opt".to_owned(),
            "apparmor=unconfined".to_owned(),
            "--security-opt".to_owned(),
            "seccomp=unconfined".to_owned(),
            "--shm-size".to_owned(),
            "2g".to_owned(),
            "--pids-limit".to_owned(),
            "8192".to_owned(),
        ];
        self.push_bind_mounts(&mut argv);
        self.push_env_vars(&mut argv);
        argv.push(self.manifest.image.clone());
        self.push_container_cmd(&mut argv);
        Ok((self.engine.binary_name(), argv))
    }

    fn validate(&self) -> Result<(), RuntimeSpecError> {
        if self.manifest.image.trim().is_empty() {
            return Err(RuntimeSpecError::EmptyField { field: "image" });
        }
        if self.boot_profile != "fast" && self.boot_profile != "full" {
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

    fn push_bind_mounts(&self, argv: &mut Vec<String>) {
        let sock_opts = match self.engine {
            ContainerEngine::Podman => "rw,Z",
            ContainerEngine::Docker => "rw",
        };
        let apps_host = self.manifest.runtime_root.join("Applications");
        let apps_target = format!("{CONTAINER_OVERLAY_MOUNT}/Applications");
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
                path_str(&self.manifest.overlay.overlay_dir),
                CONTAINER_OVERLAY_MOUNT,
                "ro",
            ),
            (path_str(&apps_host), apps_target.as_str(), "ro"),
            (path_str(&self.prepared_dir), CONTAINER_PREPARED_MOUNT, "ro"),
            (
                path_str(&self.manifest.coresim.coresim_root),
                CONTAINER_CORESIM_MOUNT,
                "ro",
            ),
            (path_str(&self.session_dir), CONTAINER_SESSION_MOUNT, "rw"),
            (
                path_str(&self.boot_script_host_path),
                CONTAINER_BOOT_SCRIPT_MOUNT,
                "ro",
            ),
        ];
        if let Some(dyld) = &self.manifest.dyld_cache {
            mounts.push((path_str(&dyld.path), CONTAINER_DYLD_CACHE_MOUNT, "ro"));
        }
        for (host, target, mode) in mounts {
            argv.push("-v".to_owned());
            argv.push(format!("{host}:{target}:{mode}"));
        }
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

    fn push_container_cmd(&self, argv: &mut Vec<String>) {
        argv.extend([
            "python3".to_owned(),
            CONTAINER_BOOT_SCRIPT_MOUNT.to_owned(),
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
    #[serde(default)]
    pub audio_dylib_darwin: Option<String>,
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
            image: "localhost/xsim-runtime:wave6.28".to_owned(),
            runtime_root: PathBuf::from("/tmp/rt"),
            runtime_version: "26.5".to_owned(),
            runtime_build: "23F77".to_owned(),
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
            refresh_centihz: 6000,
            boot_profile: "fast".to_owned(),
            frame_trace: false,
        }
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
        for pair in [["--shm-size", "2g"], ["--pids-limit", "8192"]] {
            assert!(podman_argv.windows(2).any(|w| w == pair));
            assert!(docker_argv.windows(2).any(|w| w == pair));
        }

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
            audio_dylib_darwin: None,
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
            audio_dylib_darwin: None,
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
}
