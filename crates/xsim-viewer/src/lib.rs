#![deny(unsafe_code)]
//! Zero-copy `winit + ash` Vulkan desktop viewport contract (ADR-0003).
//! Rich management UI belongs to the separate `xtoolbox` GPUI application.

#[forbid(unsafe_code)]
pub mod app;
#[forbid(unsafe_code)]
pub mod clipboard;
#[forbid(unsafe_code)]
pub mod config;
#[expect(
    unsafe_code,
    reason = "SCM_RIGHTS recvmsg and fstat inode check for dma-buf IPC"
)]
pub mod dmabuf;
#[forbid(unsafe_code)]
pub mod input_client;
#[forbid(unsafe_code)]
pub mod rotate;
#[forbid(unsafe_code)]
pub mod shm;
#[forbid(unsafe_code)]
pub mod toolbar;
#[expect(unsafe_code, reason = "Vulkan swapchain and staging upload via ash")]
pub mod vulkan;
#[expect(
    unsafe_code,
    reason = "Vulkan graphics render pass and textured quad rotation"
)]
mod vulkan_rotate;

pub use app::{ViewerRunReport, run_viewer};
pub use config::{
    SwapchainPresentMode, VIEWER_USAGE, ViewerBackend, ViewerCliConfig, ViewportRect,
    parse_viewer_args,
};
pub use dmabuf::{DmaBufClient, DmaBufFrameDesc, DmaBufHandle};
pub use shm::{PixelFormat, ShmFrameMeta, ShmRingReader};

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Surface presentation transport between `xsim-gpud` and the optional desktop viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresentMode {
    /// Import `VK_EXT_external_memory_dma_buf` image FD directly onto Vulkan swapchain.
    ZeroCopyDmaBuf,
    /// Zero-copy `memfd` fallback when running on CPU Mesa `lavapipe`.
    MemfdFallback,
}

/// Target frame-pacing tiers from the 2026-12-06 council contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TargetFpsTier {
    Bare30,
    Expected60,
    Stretch120,
}

impl TargetFpsTier {
    /// Return numeric target refresh rate in frames per second.
    #[must_use]
    pub const fn as_hz(self) -> u16 {
        match self {
            Self::Bare30 => 30,
            Self::Expected60 => 60,
            Self::Stretch120 => 120,
        }
    }
}

/// Configuration for attaching an optional bare `winit + ash` window to a headless session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerConfig {
    pub serve_socket: PathBuf,
    pub gpud_socket: PathBuf,
    pub present_mode: PresentMode,
    pub fps_tier: TargetFpsTier,
    pub window_title: String,
}

/// Errors validating viewer startup configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerConfigError {
    RelativeSocket { field: &'static str, path: PathBuf },
    EmptyTitle,
}

impl fmt::Display for ViewerConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RelativeSocket { field, path } => {
                write!(
                    f,
                    "viewer {field:?} socket must be absolute, got {}",
                    path.display()
                )
            }
            Self::EmptyTitle => write!(f, "viewer window title cannot be empty"),
        }
    }
}

impl std::error::Error for ViewerConfigError {}

impl ViewerConfig {
    /// Validate viewer socket paths and window settings.
    ///
    /// # Errors
    /// Returns [`ViewerConfigError`] if sockets are relative or title is blank.
    pub fn validate(&self) -> Result<(), ViewerConfigError> {
        for (field, path) in [
            ("serve_socket", &self.serve_socket),
            ("gpud_socket", &self.gpud_socket),
        ] {
            if !path.is_absolute() {
                return Err(ViewerConfigError::RelativeSocket {
                    field,
                    path: path.clone(),
                });
            }
        }
        if self.window_title.trim().is_empty() {
            return Err(ViewerConfigError::EmptyTitle);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_viewer_config_and_fps_tiers() {
        assert_eq!(TargetFpsTier::Bare30.as_hz(), 30);
        assert_eq!(TargetFpsTier::Expected60.as_hz(), 60);
        assert_eq!(TargetFpsTier::Stretch120.as_hz(), 120);

        let cfg = ViewerConfig {
            serve_socket: PathBuf::from("/tmp/xsim/serve.sock"),
            gpud_socket: PathBuf::from("/tmp/xsim/gpud.sock"),
            present_mode: PresentMode::ZeroCopyDmaBuf,
            fps_tier: TargetFpsTier::Expected60,
            window_title: "xsim".to_owned(),
        };
        assert_eq!(cfg.validate(), Ok(()));

        let bad = ViewerConfig {
            serve_socket: PathBuf::from("rel/serve.sock"),
            ..cfg
        };
        assert!(matches!(
            bad.validate(),
            Err(ViewerConfigError::RelativeSocket {
                field: "serve_socket",
                ..
            })
        ));
    }
}
