//! Configuration contracts, device summaries, and CLI parsing for `xsim-gpud`.

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Safe upper bound on pipelined Vulkan command-buffer submissions.
pub const MAX_IN_FLIGHT_SUBMITS: u8 = 16;

/// Default pipelined in-flight command-buffer queue depth.
pub const DEFAULT_MAX_IN_FLIGHT_SUBMITS: u8 = 8;

/// Usage banner returned for `--help` and CLI parsing failures.
pub const DAEMON_USAGE: &str = "Usage: xsim-gpud --socket <path> [--cache-dir <path>] [--shm-path <path>] [--display-socket <path>] [--backend auto|hardware|lavapipe] [--device-uuid <uuid>] [--max-in-flight <1..=16>] [--max-clients <n>] [--idle-timeout-secs <n>] [--max-client-textures <n>] [--max-client-buffers <n>] [--max-client-vram-bytes <bytes>] [--quiet] [--frame-trace]";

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

/// Per-client-scope resource limits enforced when multiplexing concurrent devices on one GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientQuotaConfig {
    pub clients: usize,
    pub textures_per_client: usize,
    pub buffers_per_client: usize,
    pub vram_bytes_per_client: u64,
    pub host_imports_per_client: usize,
    pub in_flight_per_client: usize,
}

impl Default for ClientQuotaConfig {
    fn default() -> Self {
        Self {
            clients: 16,
            textures_per_client: 4096,
            buffers_per_client: 4096,
            vram_bytes_per_client: 4 * 1024 * 1024 * 1024,
            host_imports_per_client: 1024,
            in_flight_per_client: usize::from(DEFAULT_MAX_IN_FLIGHT_SUBMITS),
        }
    }
}

/// Format a 16-byte Vulkan `deviceUUID` as 32 lowercase hex digits.
#[must_use]
pub fn format_device_uuid(uuid: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for &b in uuid {
        if let (Some(&hi), Some(&lo)) =
            (HEX.get(usize::from(b >> 4)), HEX.get(usize::from(b & 0xf)))
        {
            out.push(char::from(hi));
            out.push(char::from(lo));
        }
    }
    out
}

/// Parse a 32-hex-digit or 36-char hyphenated Vulkan `deviceUUID`.
///
/// # Errors
/// Returns an error string when `raw` does not contain exactly 32 hexadecimal nibbles.
pub fn parse_device_uuid(raw: &str) -> Result<[u8; 16], String> {
    let hex_only: String = raw.trim().chars().filter(|&c| c != '-').collect();
    if hex_only.len() != 32 {
        return Err(format!(
            "invalid --device-uuid {raw:?}: expected 32 hex digits"
        ));
    }
    let mut out = [0u8; 16];
    for (idx, byte) in out.iter_mut().enumerate() {
        let start = idx * 2;
        let pair = hex_only
            .get(start..start + 2)
            .ok_or_else(|| format!("invalid --device-uuid {raw:?}"))?;
        *byte = u8::from_str_radix(pair, 16)
            .map_err(|_| format!("invalid hex in --device-uuid {raw:?}"))?;
    }
    Ok(out)
}

/// Selected Vulkan physical device summary reported by `VulkanHost`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSummary {
    pub name: String,
    pub device_type: String,
    pub vendor_id: u32,
    pub device_id: u32,
    #[serde(default)]
    pub device_uuid: String,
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
    pub device_uuid: Option<[u8; 16]>,
    pub max_in_flight: u8,
    pub quota: ClientQuotaConfig,
    pub quiet: bool,
    pub frame_trace: bool,
    pub enable_ksm: bool,
    pub idle_timeout_secs: Option<u64>,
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

fn parse_positive_usize(flag: &str, raw: &str) -> Result<usize, String> {
    let val: usize = raw
        .parse()
        .map_err(|_| format!("invalid {flag} value {raw:?}"))?;
    if val == 0 {
        return Err(format!("{flag} must be >= 1"));
    }
    Ok(val)
}

fn parse_positive_u64(flag: &str, raw: &str) -> Result<u64, String> {
    let val: u64 = raw
        .parse()
        .map_err(|_| format!("invalid {flag} value {raw:?}"))?;
    if val == 0 {
        return Err(format!("{flag} must be >= 1"));
    }
    Ok(val)
}

fn apply_daemon_flag(
    flag: &str,
    iter: &mut std::vec::IntoIter<std::ffi::OsString>,
    args: &mut DaemonArgs,
    quiet: &mut bool,
    frame_trace: &mut bool,
) -> Result<(), String> {
    match flag {
        "--socket" => args.socket_path = PathBuf::from(next_arg_value(iter, "--socket")?),
        "--cache-dir" => {
            args.cache_dir = Some(PathBuf::from(next_arg_value(iter, "--cache-dir")?));
        }
        "--shm-path" => args.shm_path = Some(PathBuf::from(next_arg_value(iter, "--shm-path")?)),
        "--display-socket" => {
            args.display_socket = Some(PathBuf::from(next_arg_value(iter, "--display-socket")?));
        }
        "--backend" => {
            let val = next_arg_value(iter, "--backend")?;
            args.backend = BackendPreference::parse_name(&val.to_string_lossy())?;
        }
        "--device-uuid" => {
            let val = next_arg_value(iter, "--device-uuid")?;
            args.device_uuid = Some(parse_device_uuid(&val.to_string_lossy())?);
        }
        "--max-in-flight" => {
            let val = next_arg_value(iter, "--max-in-flight")?;
            args.max_in_flight = parse_max_in_flight(&val.to_string_lossy())?;
            args.quota.in_flight_per_client = usize::from(args.max_in_flight);
        }
        "--idle-timeout-secs" => {
            let val = next_arg_value(iter, flag)?;
            args.idle_timeout_secs = Some(parse_positive_u64(flag, &val.to_string_lossy())?);
        }
        "--max-clients" => {
            let val = next_arg_value(iter, "--max-clients")?;
            args.quota.clients = parse_positive_usize("--max-clients", &val.to_string_lossy())?;
        }
        "--max-client-textures" => {
            let val = next_arg_value(iter, "--max-client-textures")?;
            args.quota.textures_per_client =
                parse_positive_usize("--max-client-textures", &val.to_string_lossy())?;
        }
        "--max-client-buffers" => {
            let val = next_arg_value(iter, "--max-client-buffers")?;
            args.quota.buffers_per_client =
                parse_positive_usize("--max-client-buffers", &val.to_string_lossy())?;
        }
        "--max-client-vram-bytes" => {
            let val = next_arg_value(iter, "--max-client-vram-bytes")?;
            args.quota.vram_bytes_per_client =
                parse_positive_u64("--max-client-vram-bytes", &val.to_string_lossy())?;
        }
        "--quiet" => *quiet = true,
        "--frame-trace" => *frame_trace = true,
        "--help" | "-h" => return Err(DAEMON_USAGE.to_owned()),
        other => return Err(format!("unknown argument: {other}")),
    }
    Ok(())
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
    let mut iter = args
        .into_iter()
        .map(Into::into)
        .collect::<Vec<std::ffi::OsString>>()
        .into_iter();
    let mut parsed = DaemonArgs {
        socket_path: PathBuf::new(),
        cache_dir: None,
        shm_path: None,
        display_socket: None,
        backend: BackendPreference::Auto,
        device_uuid: None,
        max_in_flight: DEFAULT_MAX_IN_FLIGHT_SUBMITS,
        quota: ClientQuotaConfig::default(),
        quiet: env_quiet,
        frame_trace: env_frame_trace,
        enable_ksm: false,
        idle_timeout_secs: None,
    };
    let mut quiet = env_quiet;
    let mut frame_trace = env_frame_trace;
    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        apply_daemon_flag(
            s.as_ref(),
            &mut iter,
            &mut parsed,
            &mut quiet,
            &mut frame_trace,
        )?;
    }
    if parsed.socket_path.as_os_str().is_empty() {
        return Err("--socket <path> is required".to_owned());
    }
    parsed.shm_path = parsed.shm_path.filter(|p| !p.as_os_str().is_empty());
    parsed.display_socket = parsed.display_socket.filter(|p| !p.as_os_str().is_empty());
    parsed.quiet = quiet;
    parsed.frame_trace = frame_trace;
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_timeout_is_opt_in_and_positive() -> Result<(), String> {
        let base = ["--socket", "/test"];
        assert_eq!(
            parse_daemon_args(base, false, false)?.idle_timeout_secs,
            None
        );
        let parse = |value| {
            parse_daemon_args(
                ["--socket", "/test", "--idle-timeout-secs", value],
                false,
                false,
            )
        };
        assert_eq!(parse("300")?.idle_timeout_secs, Some(300));
        for value in ["0", "-1", "bad"] {
            assert!(parse(value).is_err());
        }
        Ok(())
    }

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
    fn parses_daemon_cli_arguments() {
        let plain = parse_daemon_args(["--socket", "/tmp/gpud.sock"], false, false)
            .expect("minimal daemon args");
        assert!(!plain.enable_ksm);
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
    }

    #[test]
    fn rejects_invalid_daemon_arguments() {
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
