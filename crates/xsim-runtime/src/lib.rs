#![forbid(unsafe_code)]
//! Two-tier boot budget contracts and upstream OCI container engine specification (ADR-0002, ADR-0004).

mod cache_order;
pub mod clipboard;
mod dyld_cache;
pub mod guest_abi;
pub mod host_check;
pub mod jetsam;
pub mod manifest;
pub mod multi_os;
pub mod onboarding;
pub mod pool;
pub mod prepare;
pub mod refresh;
pub mod supervisor;
#[cfg(test)]
mod test_support;
mod translations;
pub mod tz;

pub use dyld_cache::shared_cache_hint;
pub use manifest::{
    BridgePathMeta, BridgesMeta, CONTAINER_BOOT_SCRIPT_MOUNT, CONTAINER_DYLD_CACHE_MOUNT,
    CacheMatch, CatalogMeta, CoreSimMeta, DiscoveredRuntime, DyldCacheMeta,
    EMBEDDED_IN_CONTAINER_BOOT_PY, GuestDiagnostics, HostLibrary, LibraryIdentity, OverlayMeta,
    PreparedRuntimeManifest, PreparedSessionLaunch, STALE_CACHE_HINT, SpawnEnv,
    build_exec_spawn_argv, build_exec_spawn_argv_with_env, device_type_identifier_for_name,
    discover_prepared_runtimes, ensure_runtimes_dir_complete_for_pruning, resolve_guest_binary,
    runtime_identifier_for_version,
};
pub use onboarding::{
    DistroFamily, EngineInstallPlan, check_oci_image_present, detect_host_distro,
    ensure_oci_image_present, install_plan_for_distro, parse_mountinfo_fs_type, parse_os_release,
    probe_filesystem_type, probe_host_engines, probe_host_engines_with_env,
};
pub use prepare::{
    DmgPreflightPlan, RuntimeAddInput, RuntimeSource, RuntimeStageResult, add_runtime,
    preflight_dmg_add, remove_prepared_runtime_tree, validate_catalog_dir, validate_coresim_root,
};
pub use refresh::{RuntimeRefreshInput, refresh_runtime};
pub use translations::{CacheTranslations, TranslateInput};

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Real cold/warm `launchd_sim` boot ceiling targeted in Stage 4.1c (`<= 20 s`).
pub const DEFAULT_REAL_BOOT_MAX_MS: u64 = 20_000;
/// Optional standby/snapshot resume ceiling (`<= 5 s`).
pub const DEFAULT_STANDBY_RESUME_MAX_MS: u64 = 5_000;
/// In-container mount point for the host session socket directory.
pub const CONTAINER_SOCKET_MOUNT: &str = "/run/xsim";
/// In-container read-only APFS mount point for Apple's simulator runtime image.
pub const CONTAINER_RUNTIME_MOUNT: &str = "/ios-mount";
/// In-container mount point for the writable simulator session directory (holds `prefix` and `prefix.workdir`).
pub const CONTAINER_SESSION_MOUNT: &str = "/var/lib/xsim/session";
/// In-container read-only mount point for user-supplied `CoreSimulator` frameworks/profiles.
pub const CONTAINER_CORESIM_MOUNT: &str = "/var/lib/xsim/coresim";
/// In-container read-only mount point for per-runtime prepared bridges, catalog, and overlay.
pub const CONTAINER_PREPARED_MOUNT: &str = "/var/lib/xsim/prepared";
/// In-container read-only mount point for the assembled simulator root overlay.
pub const CONTAINER_OVERLAY_MOUNT: &str = "/var/lib/xsim/overlay";
/// Maximum byte length allowed for `DPREFIX` due to Darling launchd `AF_UNIX` socket path limits.
pub const MAX_DARLING_PREFIX_BYTES: usize = 65;
/// In-container Darling prefix path on the session mount so `prefix.workdir` shares the same filesystem.
pub const CONTAINER_PREFIX_MOUNT: &str = "/var/lib/xsim/session/prefix";

const _: () = assert!(CONTAINER_PREFIX_MOUNT.len() <= MAX_DARLING_PREFIX_BYTES);

/// Upstream OCI container engine supported by `xsim` (no custom `userns`/`bwrap` sandbox runtime).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerEngine {
    /// Rootless `podman` (default engine).
    #[default]
    Podman,
    /// `docker` daemon (first-class supported option running the same signed OCI image).
    Docker,
}

impl ContainerEngine {
    /// Return canonical lowercase identifier used in config files and `--engine`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Podman => "podman",
            Self::Docker => "docker",
        }
    }

    /// Return the upstream CLI binary name for invoking this engine.
    #[must_use]
    pub const fn binary_name(self) -> &'static str {
        self.as_str()
    }

    /// Parse `--engine` / persisted config value, rejecting custom or unsupported runtimes.
    ///
    /// # Errors
    /// Returns [`RuntimeSpecError::UnsupportedEngine`] if `raw` is not `"podman"` or `"docker"`.
    pub fn parse_name(raw: &str) -> Result<Self, RuntimeSpecError> {
        match raw.trim() {
            "podman" => Ok(Self::Podman),
            "docker" => Ok(Self::Docker),
            other => Err(RuntimeSpecError::UnsupportedEngine(other.to_owned())),
        }
    }
}

impl fmt::Display for ContainerEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Host probe snapshot describing locally installed upstream OCI engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineProbe {
    pub podman_available: bool,
    pub docker_daemon_reachable: bool,
}

/// Onboarding or runtime selection result for choosing `Podman` vs `Docker`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineSelection {
    /// Run cleanly with the resolved upstream engine.
    UseEngine(ContainerEngine),
    /// `podman` is absent while `docker` daemon (`docker info`) is reachable; ask the user to use `docker` or install `podman`.
    PromptUseDockerOrInstallPodman,
    /// Neither engine is available; prompt to install `podman` (`sudo` in CLI setup, 1-click `pkexec` in GPUI `xtoolbox`).
    PromptInstallPodman,
}

/// Resolve container engine following ADR-0002 onboarding precedence:
/// `--engine` override → persisted config → `podman` default → `docker` prompt → install `podman`.
#[must_use]
pub const fn resolve_engine(
    cli_override: Option<ContainerEngine>,
    configured: Option<ContainerEngine>,
    probe: EngineProbe,
) -> EngineSelection {
    if let Some(engine) = cli_override {
        return EngineSelection::UseEngine(engine);
    }
    if let Some(engine) = configured {
        return EngineSelection::UseEngine(engine);
    }
    if probe.podman_available {
        return EngineSelection::UseEngine(ContainerEngine::Podman);
    }
    if probe.docker_daemon_reachable {
        return EngineSelection::PromptUseDockerOrInstallPodman;
    }
    EngineSelection::PromptInstallPodman
}

/// Supported simulator boot modes under the two-tier boot contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootMode {
    /// Clean cold `launchd_sim` boot from reset or newly created prefix.
    Cold,
    /// Optimized warm `launchd_sim` boot reusing prebuilt caches/indexes.
    Warm,
    /// Optional fast restore from a captured standby container/prefix snapshot.
    StandbyResume,
}

/// Time budgets gating boot regressions for real boot and standby resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootBudget {
    pub real_boot_max_ms: u64,
    pub standby_resume_max_ms: u64,
}

impl Default for BootBudget {
    fn default() -> Self {
        Self {
            real_boot_max_ms: DEFAULT_REAL_BOOT_MAX_MS,
            standby_resume_max_ms: DEFAULT_STANDBY_RESUME_MAX_MS,
        }
    }
}

impl BootBudget {
    /// Check whether an elapsed boot duration satisfies the configured tier budget.
    #[must_use]
    pub const fn is_within_target(self, mode: BootMode, elapsed_ms: u64) -> bool {
        match mode {
            BootMode::Cold | BootMode::Warm => elapsed_ms <= self.real_boot_max_ms,
            BootMode::StandbyResume => elapsed_ms <= self.standby_resume_max_ms,
        }
    }
}

/// Upstream OCI container specification strictly scoped to Darling/iOS execution.
/// GPU devices and Xvfb remain on the host; communication occurs via sockets + FDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OciContainerSpec {
    pub engine: ContainerEngine,
    pub image: String,
    pub session_id: String,
    pub host_uid: u32,
    pub host_gid: u32,
    pub runtime_mount: PathBuf,
    pub prefix_dir: PathBuf,
    pub host_socket_dir: PathBuf,
}

/// Errors validating an upstream OCI runtime specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeSpecError {
    EmptyField { field: &'static str },
    MissingHostFile { field: &'static str, path: PathBuf },
    RelativePath { field: &'static str, path: PathBuf },
    InvalidSessionId(String),
    UnsupportedEngine(String),
}

impl fmt::Display for RuntimeSpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyField { field } => write!(f, "runtime spec field {field:?} cannot be empty"),
            Self::MissingHostFile { field, path } => {
                write!(
                    f,
                    "missing required host file for {field:?}: {}",
                    path.display()
                )
            }
            Self::RelativePath { field, path } => {
                write!(
                    f,
                    "runtime spec path {field:?} must be absolute, got {}",
                    path.display()
                )
            }
            Self::InvalidSessionId(id) => {
                write!(
                    f,
                    "invalid session id {id:?}: must be ASCII alphanumeric or '-'/'_'"
                )
            }
            Self::UnsupportedEngine(raw) => {
                write!(
                    f,
                    "unsupported container engine {raw:?}: expected \"podman\" or \"docker\""
                )
            }
        }
    }
}

impl std::error::Error for RuntimeSpecError {}

impl OciContainerSpec {
    /// Validate invariants and build `(program, argv)` for `Podman` or `Docker` without GPU passthrough.
    ///
    /// Both engines run container UID/GID `0:0` with minimal non-privileged Linux capabilities so
    /// FUSE (`apfs-fuse`) and Darling (`darlingserver` overlayfs + ptrace) work identically while
    /// rootless Podman maps container UID `0` to the unprivileged host user.
    ///
    /// # Errors
    /// Returns [`RuntimeSpecError`] if identifiers are malformed or paths are relative.
    pub fn to_engine_command(&self) -> Result<(&'static str, Vec<String>), RuntimeSpecError> {
        self.validate()?;
        let name = format!("xsim-{}", self.session_id);
        let sock_bind = match self.engine {
            ContainerEngine::Podman => format!(
                "{}:{CONTAINER_SOCKET_MOUNT}:rw,Z",
                self.host_socket_dir.display()
            ),
            ContainerEngine::Docker => format!(
                "{}:{CONTAINER_SOCKET_MOUNT}:rw",
                self.host_socket_dir.display()
            ),
        };
        let runtime_bind = format!(
            "{}:{CONTAINER_RUNTIME_MOUNT}:ro",
            self.runtime_mount.display()
        );
        let session_bind = format!("{}:{CONTAINER_SESSION_MOUNT}:rw", self.prefix_dir.display());
        let argv = vec![
            "run".to_owned(),
            "--rm".to_owned(),
            "--name".to_owned(),
            name,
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
            "-v".to_owned(),
            sock_bind,
            "-v".to_owned(),
            runtime_bind,
            "-v".to_owned(),
            session_bind,
            self.image.clone(),
        ];
        Ok((self.engine.binary_name(), argv))
    }

    /// Build the `(program, argv)` command to freeze a booted session container for Tier-2 standby.
    ///
    /// # Errors
    /// Returns [`RuntimeSpecError`] if `session_id` or other fields fail validation.
    pub fn standby_pause_command(&self) -> Result<(&'static str, Vec<String>), RuntimeSpecError> {
        self.validate()?;
        Ok((
            self.engine.binary_name(),
            vec!["pause".to_owned(), format!("xsim-{}", self.session_id)],
        ))
    }

    /// Build the `(program, argv)` command to unfreeze a paused session container on Tier-2 resume.
    ///
    /// # Errors
    /// Returns [`RuntimeSpecError`] if `session_id` or other fields fail validation.
    pub fn standby_unpause_command(&self) -> Result<(&'static str, Vec<String>), RuntimeSpecError> {
        self.validate()?;
        Ok((
            self.engine.binary_name(),
            vec!["unpause".to_owned(), format!("xsim-{}", self.session_id)],
        ))
    }

    fn validate(&self) -> Result<(), RuntimeSpecError> {
        if self.image.trim().is_empty() {
            return Err(RuntimeSpecError::EmptyField { field: "image" });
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
            ("runtime_mount", &self.runtime_mount),
            ("prefix_dir", &self.prefix_dir),
            ("host_socket_dir", &self.host_socket_dir),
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_host_file_names_field_and_path() {
        let error = RuntimeSpecError::MissingHostFile {
            field: "boot companion mount",
            path: PathBuf::from("/tmp/boot/in_container_boot_readiness.py"),
        };
        assert_eq!(
            error.to_string(),
            "missing required host file for \"boot companion mount\": /tmp/boot/in_container_boot_readiness.py"
        );
    }

    fn sample_spec(engine: ContainerEngine) -> OciContainerSpec {
        OciContainerSpec {
            engine,
            image: "ghcr.io/stackflip/xsim-runtime:v1-dev".to_owned(),
            session_id: "ios26-01".to_owned(),
            host_uid: 1000,
            host_gid: 1000,
            runtime_mount: PathBuf::from("/tmp/ios-mount"),
            prefix_dir: PathBuf::from("/tmp/prefix"),
            host_socket_dir: PathBuf::from("/tmp/sockets"),
        }
    }

    #[test]
    fn enforces_two_tier_boot_budgets() {
        let budget = BootBudget::default();
        assert!(budget.is_within_target(BootMode::Warm, 18_500));
        assert!(!budget.is_within_target(BootMode::Warm, 20_001));
        assert!(budget.is_within_target(BootMode::StandbyResume, 4_200));
        assert!(!budget.is_within_target(BootMode::StandbyResume, 5_001));
    }

    #[test]
    fn builds_podman_and_docker_argv_over_same_oci_image_without_gpu() {
        assert!(CONTAINER_PREFIX_MOUNT.len() <= MAX_DARLING_PREFIX_BYTES);

        for (engine, expected_bin, expected_sock_bind) in [
            (
                ContainerEngine::Podman,
                "podman",
                "/tmp/sockets:/run/xsim:rw,Z",
            ),
            (
                ContainerEngine::Docker,
                "docker",
                "/tmp/sockets:/run/xsim:rw",
            ),
        ] {
            let (bin, argv) = sample_spec(engine).to_engine_command().unwrap();
            assert_eq!(bin, expected_bin);
            assert!(argv.windows(2).any(|w| w == ["--user", "0:0"]));
            assert!(argv.windows(2).any(|w| w == ["--device", "/dev/fuse"]));
            assert!(argv.windows(2).any(|w| w == ["--cap-add", "SYS_ADMIN"]));
            assert!(argv.windows(2).any(|w| w == ["--cap-add", "SYS_PTRACE"]));
            assert!(argv.windows(2).any(|w| w == ["--cap-add", "SYS_NICE"]));
            assert!(
                argv.windows(2)
                    .any(|w| w == ["--security-opt", "apparmor=unconfined"])
            );
            assert!(
                argv.windows(2)
                    .any(|w| w == ["--security-opt", "seccomp=unconfined"])
            );
            assert!(argv.windows(2).any(|w| w == ["--shm-size", "2g"]));
            assert!(argv.windows(2).any(|w| w == ["--pids-limit", "8192"]));
            assert!(argv.iter().any(|arg| arg == expected_sock_bind));
            assert!(
                argv.iter()
                    .any(|arg| arg == "/tmp/prefix:/var/lib/xsim/session:rw")
            );
            assert!(!argv.iter().any(|arg| arg == "--privileged"
                || arg.starts_with("--userns")
                || arg.contains("/dev/dri")
                || arg.contains("nvidia")));

            assert_eq!(
                sample_spec(engine).standby_pause_command().unwrap(),
                (
                    expected_bin,
                    vec!["pause".to_owned(), "xsim-ios26-01".to_owned()]
                )
            );
            assert_eq!(
                sample_spec(engine).standby_unpause_command().unwrap(),
                (
                    expected_bin,
                    vec!["unpause".to_owned(), "xsim-ios26-01".to_owned()]
                )
            );
        }
    }

    #[test]
    fn resolves_engine_precedence_and_onboarding_prompts() {
        let both = EngineProbe {
            podman_available: true,
            docker_daemon_reachable: true,
        };
        let docker_only = EngineProbe {
            podman_available: false,
            docker_daemon_reachable: true,
        };
        let neither = EngineProbe {
            podman_available: false,
            docker_daemon_reachable: false,
        };

        assert_eq!(
            resolve_engine(
                Some(ContainerEngine::Docker),
                Some(ContainerEngine::Podman),
                neither
            ),
            EngineSelection::UseEngine(ContainerEngine::Docker)
        );
        assert_eq!(
            resolve_engine(None, Some(ContainerEngine::Docker), neither),
            EngineSelection::UseEngine(ContainerEngine::Docker)
        );
        assert_eq!(
            resolve_engine(None, None, both),
            EngineSelection::UseEngine(ContainerEngine::Podman)
        );
        assert_eq!(
            resolve_engine(None, None, docker_only),
            EngineSelection::PromptUseDockerOrInstallPodman
        );
        assert_eq!(
            resolve_engine(None, None, neither),
            EngineSelection::PromptInstallPodman
        );
    }

    #[test]
    fn rejects_unsupported_engines_invalid_ids_and_relative_paths() {
        assert_eq!(
            ContainerEngine::parse_name("bwrap"),
            Err(RuntimeSpecError::UnsupportedEngine("bwrap".to_owned()))
        );
        assert_eq!(
            ContainerEngine::parse_name("docker"),
            Ok(ContainerEngine::Docker)
        );

        let bad_id = OciContainerSpec {
            session_id: "../bad".to_owned(),
            ..sample_spec(ContainerEngine::Podman)
        };
        assert!(matches!(
            bad_id.to_engine_command(),
            Err(RuntimeSpecError::InvalidSessionId(_))
        ));

        let rel = OciContainerSpec {
            runtime_mount: PathBuf::from("relative/mount"),
            ..sample_spec(ContainerEngine::Docker)
        };
        assert!(matches!(
            rel.to_engine_command(),
            Err(RuntimeSpecError::RelativePath {
                field: "runtime_mount",
                ..
            })
        ));
    }
}
