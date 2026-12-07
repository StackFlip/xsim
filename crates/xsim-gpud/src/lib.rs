#![forbid(unsafe_code)]
//! Unified host-native GPU, `IOSurface`, and SFB daemon contract (`xsim-gpud`, ADR-0001, ADR-0003).

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Safe upper bound on pipelined Vulkan command-buffer submissions.
pub const MAX_IN_FLIGHT_SUBMITS: u8 = 16;

/// Vulkan execution and backing allocation strategy for `xsim-gpud`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VulkanBackend {
    /// Hardware Vulkan (NVIDIA/Mesa RADV/ANV) exporting `dma-buf` `IOSurface` images.
    HardwareDmaBuf,
    /// Software Mesa `lavapipe` using page-aligned `memfd` `IOSurface` backings.
    LavapipeMemfd,
}

/// Unified configuration for the host `xsim-gpud` daemon process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpudConfig {
    pub socket_dir: PathBuf,
    pub backend: VulkanBackend,
    pub max_in_flight_submits: u8,
    pub use_timeline_semaphores: bool,
    pub sync_wait_in_hot_path: bool,
}

/// Errors validating `xsim-gpud` pipeline settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpudConfigError {
    RelativeSocketDir(PathBuf),
    InvalidQueueDepth(u8),
    ForbiddenSyncWaitInHotPath,
}

impl fmt::Display for GpudConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RelativeSocketDir(path) => {
                write!(
                    f,
                    "gpud socket_dir must be absolute, got {}",
                    path.display()
                )
            }
            Self::InvalidQueueDepth(depth) => {
                write!(
                    f,
                    "max_in_flight_submits {depth} must be between 1 and {MAX_IN_FLIGHT_SUBMITS}"
                )
            }
            Self::ForbiddenSyncWaitInHotPath => {
                write!(
                    f,
                    "synchronous wait_until_completed in hot path violates ADR-0003"
                )
            }
        }
    }
}

impl std::error::Error for GpudConfigError {}

impl GpudConfig {
    /// Construct product defaults (`use_timeline_semaphores: true`, async queue depth 4).
    #[must_use]
    pub const fn product_defaults(socket_dir: PathBuf, backend: VulkanBackend) -> Self {
        Self {
            socket_dir,
            backend,
            max_in_flight_submits: 4,
            use_timeline_semaphores: true,
            sync_wait_in_hot_path: false,
        }
    }

    /// Validate socket root and async GPU submission invariants.
    ///
    /// # Errors
    /// Returns [`GpudConfigError`] if `socket_dir` is relative, queue depth is invalid, or blocking wait is enabled.
    pub fn validate(&self) -> Result<(), GpudConfigError> {
        if !self.socket_dir.is_absolute() {
            return Err(GpudConfigError::RelativeSocketDir(self.socket_dir.clone()));
        }
        if self.max_in_flight_submits == 0 || self.max_in_flight_submits > MAX_IN_FLIGHT_SUBMITS {
            return Err(GpudConfigError::InvalidQueueDepth(
                self.max_in_flight_submits,
            ));
        }
        if self.sync_wait_in_hot_path {
            return Err(GpudConfigError::ForbiddenSyncWaitInHotPath);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_async_gpud_defaults_and_rejects_blocking_hot_path() {
        let cfg = GpudConfig::product_defaults(
            PathBuf::from("/tmp/xsim/sock"),
            VulkanBackend::HardwareDmaBuf,
        );
        assert_eq!(cfg.validate(), Ok(()));

        let blocking = GpudConfig {
            sync_wait_in_hot_path: true,
            ..cfg.clone()
        };
        assert_eq!(
            blocking.validate(),
            Err(GpudConfigError::ForbiddenSyncWaitInHotPath)
        );

        let bad_depth = GpudConfig {
            max_in_flight_submits: 0,
            ..cfg
        };
        assert_eq!(
            bad_depth.validate(),
            Err(GpudConfigError::InvalidQueueDepth(0))
        );
    }
}
