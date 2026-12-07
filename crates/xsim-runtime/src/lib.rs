#![forbid(unsafe_code)]
//! Two-tier boot budget contracts and rootless Podman OCI container specification (ADR-0002, ADR-0004).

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

/// Rootless Podman OCI specification strictly scoped to Darling/iOS execution.
/// GPU devices and Xvfb remain on the host; communication occurs via sockets + FDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodmanContainerSpec {
    pub image: String,
    pub session_id: String,
    pub runtime_mount: PathBuf,
    pub prefix_dir: PathBuf,
    pub host_socket_dir: PathBuf,
}

/// Errors validating a rootless Podman runtime specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeSpecError {
    EmptyField { field: &'static str },
    RelativePath { field: &'static str, path: PathBuf },
    InvalidSessionId(String),
}

impl fmt::Display for RuntimeSpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyField { field } => write!(f, "runtime spec field {field:?} cannot be empty"),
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
        }
    }
}

impl std::error::Error for RuntimeSpecError {}

impl PodmanContainerSpec {
    /// Validate invariants and build rootless `podman run` arguments (no GPU device passthrough).
    ///
    /// # Errors
    /// Returns [`RuntimeSpecError`] if identifiers are malformed or paths are relative.
    pub fn to_podman_argv(&self) -> Result<Vec<String>, RuntimeSpecError> {
        self.validate()?;
        let name = format!("xsim-{}", self.session_id);
        let sock_bind = format!(
            "{}:{CONTAINER_SOCKET_MOUNT}:rw,Z",
            self.host_socket_dir.display()
        );
        let runtime_bind = format!(
            "{}:{CONTAINER_RUNTIME_MOUNT}:ro",
            self.runtime_mount.display()
        );
        let prefix_bind = format!("{}:/var/lib/xsim/prefix:rw", self.prefix_dir.display());
        Ok(vec![
            "run".to_owned(),
            "--rm".to_owned(),
            "--name".to_owned(),
            name,
            "--userns=keep-id".to_owned(),
            "-v".to_owned(),
            sock_bind,
            "-v".to_owned(),
            runtime_bind,
            "-v".to_owned(),
            prefix_bind,
            self.image.clone(),
        ])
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
    fn enforces_two_tier_boot_budgets() {
        let budget = BootBudget::default();
        assert!(budget.is_within_target(BootMode::Warm, 18_500));
        assert!(!budget.is_within_target(BootMode::Warm, 20_001));
        assert!(budget.is_within_target(BootMode::StandbyResume, 4_200));
        assert!(!budget.is_within_target(BootMode::StandbyResume, 5_001));
    }

    #[test]
    fn builds_rootless_podman_argv_without_gpu_devices() {
        let spec = PodmanContainerSpec {
            image: "ghcr.io/stackflip/xsim-runtime:wave6.27e".to_owned(),
            session_id: "ios26-01".to_owned(),
            runtime_mount: PathBuf::from("/tmp/ios-mount"),
            prefix_dir: PathBuf::from("/tmp/prefix"),
            host_socket_dir: PathBuf::from("/tmp/sockets"),
        };
        let argv = spec.to_podman_argv().unwrap();
        assert!(argv.iter().any(|arg| arg == "--userns=keep-id"));
        assert!(
            !argv
                .iter()
                .any(|arg| arg.contains("/dev/dri") || arg.contains("nvidia"))
        );
    }

    #[test]
    fn rejects_invalid_session_ids_and_relative_paths() {
        let spec = PodmanContainerSpec {
            image: "ghcr.io/stackflip/xsim-runtime:wave6.27e".to_owned(),
            session_id: "../bad".to_owned(),
            runtime_mount: PathBuf::from("/tmp/ios-mount"),
            prefix_dir: PathBuf::from("/tmp/prefix"),
            host_socket_dir: PathBuf::from("/tmp/sockets"),
        };
        assert!(matches!(
            spec.to_podman_argv(),
            Err(RuntimeSpecError::InvalidSessionId(_))
        ));

        let rel = PodmanContainerSpec {
            session_id: "good".to_owned(),
            runtime_mount: PathBuf::from("relative/mount"),
            ..spec
        };
        assert!(matches!(
            rel.to_podman_argv(),
            Err(RuntimeSpecError::RelativePath {
                field: "runtime_mount",
                ..
            })
        ));
    }
}
