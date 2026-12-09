//! Configuration contracts, device summaries, and CLI parsing for `xsim-gpud`.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Safe upper bound on pipelined Vulkan command-buffer submissions.
pub const MAX_IN_FLIGHT_SUBMITS: u8 = 16;

/// Default pipelined in-flight command-buffer queue depth.
pub const DEFAULT_MAX_IN_FLIGHT_SUBMITS: u8 = 4;

/// Usage banner returned for `--help` and CLI parsing failures.
pub const DAEMON_USAGE: &str = "Usage: xsim-gpud --socket <path> [--cache-dir <path>] [--shm-path <path>] [--display-socket <path>] [--backend auto|hardware|lavapipe] [--max-in-flight <1..=16>] [--quiet] [--frame-trace]";

/// Vulkan execution and backing allocation strategy for `xsim-gpud`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VulkanBackend {
    /// Hardware Vulkan (NVIDIA/Mesa RADV/ANV) exporting `dma-buf` `IOSurface` images.
    HardwareDmaBuf,
    /// Software Mesa `lavapipe` using page-aligned `memfd` `IOSurface` backings.
    LavapipeMemfd,
}

impl VulkanBackend {
    /// Return canonical snake-case tag used in readiness logs and reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HardwareDmaBuf => "hardware_dmabuf",
            Self::LavapipeMemfd => "lavapipe_memfd",
        }
    }
}

/// Requested physical device selection policy for `VulkanHost::open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendPreference {
    /// Prefer discrete/integrated/virtual GPU over CPU `lavapipe`.
    #[default]
    Auto,
    /// Require a non-CPU GPU physical device.
    Hardware,
    /// Require a CPU software rasterizer (`lavapipe`).
    Lavapipe,
}

impl BackendPreference {
    /// Parse a CLI or config backend preference token.
    ///
    /// # Errors
    /// Returns an error if `raw` is not `"auto"`, `"hardware"`, or `"lavapipe"`.
    pub fn parse_name(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "auto" => Ok(Self::Auto),
            "hardware" => Ok(Self::Hardware),
            "lavapipe" => Ok(Self::Lavapipe),
            other => Err(format!(
                "unsupported --backend {other:?} (expected auto|hardware|lavapipe)"
            )),
        }
    }

    /// Return canonical lowercase identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Hardware => "hardware",
            Self::Lavapipe => "lavapipe",
        }
    }
}

/// Selected Vulkan physical device summary reported by `VulkanHost`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSummary {
    pub name: String,
    pub device_type: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub registry_id: u64,
    pub backend: VulkanBackend,
}

/// Parsed command-line options for the `xsim-gpud` daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonArgs {
    pub socket_path: PathBuf,
    pub cache_dir: Option<PathBuf>,
    pub shm_path: Option<PathBuf>,
    pub display_socket: Option<PathBuf>,
    pub backend: BackendPreference,
    pub max_in_flight: u8,
    pub quiet: bool,
    pub frame_trace: bool,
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
            max_in_flight_submits: DEFAULT_MAX_IN_FLIGHT_SUBMITS,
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

fn next_arg_value<I>(iter: &mut I, flag: &str) -> Result<std::ffi::OsString, String>
where
    I: Iterator<Item = std::ffi::OsString>,
{
    iter.next()
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn parse_max_in_flight(raw: &str) -> Result<u8, String> {
    let val: u8 = raw
        .parse()
        .map_err(|_| format!("invalid --max-in-flight value {raw:?}"))?;
    if val == 0 || val > MAX_IN_FLIGHT_SUBMITS {
        return Err(format!(
            "--max-in-flight {val} must be between 1 and {MAX_IN_FLIGHT_SUBMITS}"
        ));
    }
    Ok(val)
}

/// Pure CLI argument parser for `xsim-gpud` (`args` excludes `argv[0]`).
///
/// # Errors
/// Returns an explanatory usage or validation error string on invalid arguments or `--help`.
pub fn parse_daemon_args<I, T>(
    args: I,
    env_quiet: bool,
    env_frame_trace: bool,
) -> Result<DaemonArgs, String>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString>,
{
    let mut iter = args.into_iter().map(Into::into);
    let mut socket_path: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;
    let mut shm_path: Option<PathBuf> = None;
    let mut display_socket: Option<PathBuf> = None;
    let mut backend = BackendPreference::Auto;
    let mut max_in_flight = DEFAULT_MAX_IN_FLIGHT_SUBMITS;
    let mut quiet = env_quiet;
    let mut frame_trace = env_frame_trace;

    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--socket" => socket_path = Some(PathBuf::from(next_arg_value(&mut iter, "--socket")?)),
            "--cache-dir" => {
                cache_dir = Some(PathBuf::from(next_arg_value(&mut iter, "--cache-dir")?));
            }
            "--shm-path" => {
                shm_path = Some(PathBuf::from(next_arg_value(&mut iter, "--shm-path")?));
            }
            "--display-socket" => {
                display_socket = Some(PathBuf::from(next_arg_value(
                    &mut iter,
                    "--display-socket",
                )?));
            }
            "--backend" => {
                let val = next_arg_value(&mut iter, "--backend")?;
                backend = BackendPreference::parse_name(&val.to_string_lossy())?;
            }
            "--max-in-flight" => {
                let val = next_arg_value(&mut iter, "--max-in-flight")?;
                max_in_flight = parse_max_in_flight(&val.to_string_lossy())?;
            }
            "--quiet" => quiet = true,
            "--frame-trace" => frame_trace = true,
            "--help" | "-h" => return Err(DAEMON_USAGE.to_owned()),
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let socket_path = socket_path
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "--socket <path> is required".to_owned())?;

    Ok(DaemonArgs {
        socket_path,
        cache_dir,
        shm_path: shm_path.filter(|p| !p.as_os_str().is_empty()),
        display_socket: display_socket.filter(|p| !p.as_os_str().is_empty()),
        backend,
        max_in_flight,
        quiet,
        frame_trace,
    })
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

    #[test]
    fn parses_daemon_cli_arguments_and_rejects_invalid_inputs() {
        let plain = parse_daemon_args(["--socket", "/tmp/gpud.sock"], false, false)
            .expect("minimal daemon args");
        assert_eq!(plain.backend, BackendPreference::Auto);
        assert_eq!(plain.max_in_flight, DEFAULT_MAX_IN_FLIGHT_SUBMITS);
        assert!(!plain.quiet);
        assert!(!plain.frame_trace);
        assert_eq!(plain.shm_path, None);
        assert_eq!(plain.display_socket, None);

        let custom = parse_daemon_args(
            [
                "--socket",
                "/tmp/gpud.sock",
                "--cache-dir",
                "/tmp/cache",
                "--shm-path",
                "/tmp/frames.shm",
                "--display-socket",
                "/tmp/display.sock",
                "--backend",
                "hardware",
                "--max-in-flight",
                "8",
                "--quiet",
                "--frame-trace",
            ],
            false,
            false,
        )
        .expect("full daemon args");
        assert_eq!(custom.backend, BackendPreference::Hardware);
        assert_eq!(custom.max_in_flight, 8);
        assert!(custom.quiet);
        assert!(custom.frame_trace);
        assert_eq!(custom.cache_dir, Some(PathBuf::from("/tmp/cache")));
        assert_eq!(custom.shm_path, Some(PathBuf::from("/tmp/frames.shm")));
        assert_eq!(
            custom.display_socket,
            Some(PathBuf::from("/tmp/display.sock"))
        );

        let env_inherited =
            parse_daemon_args(["--socket", "/tmp/gpud.sock"], true, true).expect("env flags");
        assert!(env_inherited.quiet);
        assert!(env_inherited.frame_trace);

        assert!(
            parse_daemon_args(
                ["--socket", "/tmp/gpud.sock", "--backend", "bogus"],
                false,
                false
            )
            .is_err()
        );
        assert!(
            parse_daemon_args(
                ["--socket", "/tmp/gpud.sock", "--max-in-flight", "0"],
                false,
                false
            )
            .is_err()
        );
        assert!(
            parse_daemon_args(
                ["--socket", "/tmp/gpud.sock", "--max-in-flight", "17"],
                false,
                false
            )
            .is_err()
        );
        assert!(parse_daemon_args::<[&str; 0], &str>([], false, false).is_err());
        let help = parse_daemon_args(["--help"], false, false).unwrap_err();
        assert!(help.contains("xsim-gpud"));
    }
}
