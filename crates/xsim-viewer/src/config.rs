//! CLI argument parsing, aspect-ratio viewport projection, and contract configuration for `xsim-viewer`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{PresentMode, TargetFpsTier, ViewerConfig, ViewerConfigError};

/// CLI usage summary for `xsim viewer` and `xsim-viewer`.
pub const VIEWER_USAGE: &str = "usage: xsim viewer [booted|<udid>|<name>] [--shm-path <PATH>] [--gpud-socket <PATH>] [--display-id <ID>] [--serve-socket <PATH> | --serve-http <ADDR:PORT>] [--backend auto|hardware|lavapipe] [--fps-tier 30|60|120] [--present-mode mailbox|fifo] [--width <PX>] [--height <PX>] [--no-toolbar] [--sync-clipboard] [--screenshot-dir <DIR>] [--headless-bench <FRAMES>] [--exit-after-frames <N>] [--exit-after-ms <MS>] [--report-json <PATH>] [--quiet]";

/// Default portrait desktop viewport width (matching `1170x2532` aspect ratio).
pub const DEFAULT_WINDOW_WIDTH: u32 = 420;
/// Default portrait desktop viewport height (matching `1170x2532` aspect ratio).
pub const DEFAULT_WINDOW_HEIGHT: u32 = 910;
const BASIS_SCALE: f64 = 10_000.0;

/// Host Vulkan adapter selection policy for `xsim-viewer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewerBackend {
    #[default]
    Auto,
    Hardware,
    Lavapipe,
}

impl ViewerBackend {
    /// Return canonical lowercase identifier for telemetry reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Hardware => "hardware",
            Self::Lavapipe => "lavapipe",
        }
    }
}

/// Swapchain presentation pacing mode (`FIFO` vs `Mailbox`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SwapchainPresentMode {
    Fifo,
    #[default]
    Mailbox,
}

/// Fitted viewport rectangle inside a desktop window (`i32` origin, `u32` size).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewportRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ViewportRect {
    /// Compute centered aspect-preserving viewport bounds inside `(window_w, window_h)`.
    #[must_use]
    pub fn fit_aspect(window_w: u32, window_h: u32, frame_w: u32, frame_h: u32) -> Self {
        if window_w == 0 || window_h == 0 || frame_w == 0 || frame_h == 0 {
            return Self {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            };
        }
        let win_x = u64::from(window_w);
        let win_y = u64::from(window_h);
        let src_x = u64::from(frame_w);
        let src_y = u64::from(frame_h);
        if win_x.saturating_mul(src_y) > src_x.saturating_mul(win_y) {
            let scaled = (win_y.saturating_mul(src_x) / src_y).max(1);
            let width = u32::try_from(scaled).unwrap_or(window_w).min(window_w);
            let x = i32::try_from((window_w - width) / 2).unwrap_or(0);
            Self {
                x,
                y: 0,
                width,
                height: window_h,
            }
        } else {
            let scaled = (win_x.saturating_mul(src_y) / src_x).max(1);
            let height = u32::try_from(scaled).unwrap_or(window_h).min(window_h);
            let y = i32::try_from((window_h - height) / 2).unwrap_or(0);
            Self {
                x: 0,
                y,
                width: window_w,
                height,
            }
        }
    }

    /// Compute centered aspect-preserving viewport bounds inside `(window_w, window_h - top_inset)`.
    #[must_use]
    pub fn fit_aspect_below_inset(
        window_w: u32,
        window_h: u32,
        top_inset: u32,
        frame_w: u32,
        frame_h: u32,
    ) -> Self {
        let content_h = window_h.saturating_sub(top_inset);
        let mut rect = Self::fit_aspect(window_w, content_h, frame_w, frame_h);
        if rect.width > 0 && rect.height > 0 {
            rect.y = rect.y.saturating_add(i32::try_from(top_inset).unwrap_or(0));
        }
        rect
    }

    /// Map a window-space pointer point strictly inside the viewport to `0..=10000` basis points.
    #[must_use]
    pub fn map_pointer_bp(self, px: f64, py: f64) -> Option<(u16, u16)> {
        if self.width == 0 || self.height == 0 || !px.is_finite() || !py.is_finite() {
            return None;
        }
        let left = f64::from(self.x);
        let top = f64::from(self.y);
        let span_x = f64::from(self.width);
        let span_y = f64::from(self.height);
        if px < left || px > left + span_x || py < top || py > top + span_y {
            return None;
        }
        Some((
            scale_basis_points(px - left, span_x),
            scale_basis_points(py - top, span_y),
        ))
    }

    /// Clamp any window-space pointer point to `0..=10000` basis points along the active viewport.
    #[must_use]
    pub fn clamp_pointer_bp(self, px: f64, py: f64) -> Option<(u16, u16)> {
        if self.width == 0 || self.height == 0 || !px.is_finite() || !py.is_finite() {
            return None;
        }
        let left = f64::from(self.x);
        let top = f64::from(self.y);
        let span_x = f64::from(self.width);
        let span_y = f64::from(self.height);
        Some((
            scale_basis_points(px - left, span_x),
            scale_basis_points(py - top, span_y),
        ))
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "normalized ratio clamped strictly inside [0, 10000]"
)]
fn scale_basis_points(delta: f64, span: f64) -> u16 {
    let norm = (delta / span).clamp(0.0, 1.0);
    (norm * BASIS_SCALE).round() as u16
}

/// Complete validated CLI configuration for `xsim viewer` and `xsim-viewer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerCliConfig {
    pub shm_path: Option<PathBuf>,
    pub gpud_socket: Option<PathBuf>,
    pub display_id: u32,
    pub serve_socket: Option<PathBuf>,
    pub serve_http: Option<SocketAddr>,
    pub backend: ViewerBackend,
    pub fps_tier: TargetFpsTier,
    pub present_mode: SwapchainPresentMode,
    pub width: u32,
    pub height: u32,
    pub headless_bench_frames: Option<u32>,
    pub exit_after_frames: Option<u64>,
    pub exit_after_ms: Option<u64>,
    pub report_json: Option<PathBuf>,
    pub quiet: bool,
    pub show_toolbar: bool,
    pub sync_clipboard: bool,
    pub screenshot_dir: Option<PathBuf>,
}

impl Default for ViewerCliConfig {
    fn default() -> Self {
        Self {
            shm_path: None,
            gpud_socket: None,
            display_id: 0,
            serve_socket: None,
            serve_http: None,
            backend: ViewerBackend::Auto,
            fps_tier: TargetFpsTier::Expected60,
            present_mode: SwapchainPresentMode::Mailbox,
            width: DEFAULT_WINDOW_WIDTH,
            height: DEFAULT_WINDOW_HEIGHT,
            headless_bench_frames: None,
            exit_after_frames: None,
            exit_after_ms: None,
            report_json: None,
            quiet: false,
            show_toolbar: true,
            sync_clipboard: false,
            screenshot_dir: None,
        }
    }
}

impl ViewerCliConfig {
    /// Convert validated live viewer parameters into the core [`ViewerConfig`] contract.
    ///
    /// # Errors
    /// Returns [`ViewerConfigError`] when `shm_path` parent or socket paths are non-absolute.
    pub fn to_viewer_contract(&self) -> Result<ViewerConfig, ViewerConfigError> {
        let shm_dir = self
            .shm_path
            .as_deref()
            .and_then(Path::parent)
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        let serve_socket = self
            .serve_socket
            .clone()
            .unwrap_or_else(|| shm_dir.join("serve.sock"));
        let gpud_socket = self
            .gpud_socket
            .clone()
            .unwrap_or_else(|| shm_dir.join("gpud.sock"));
        let transport = if self.backend == ViewerBackend::Lavapipe {
            PresentMode::MemfdFallback
        } else {
            PresentMode::ZeroCopyDmaBuf
        };
        let cfg = ViewerConfig {
            serve_socket,
            gpud_socket,
            present_mode: transport,
            fps_tier: self.fps_tier,
            window_title: "xsim viewer".to_owned(),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate CLI flag combinations and path constraints.
    ///
    /// # Errors
    /// Returns a diagnostic message when required arguments or path invariants fail.
    pub fn validate(&self) -> Result<(), String> {
        if self.headless_bench_frames.is_none() && self.shm_path.is_none() {
            return Err("--shm-path is required unless --headless-bench is set".to_owned());
        }
        if let Some(path) = &self.shm_path {
            ensure_abs("--shm-path", path)?;
        }
        if let Some(path) = &self.gpud_socket {
            ensure_abs("--gpud-socket", path)?;
        }
        if let Some(path) = &self.serve_socket {
            ensure_abs("--serve-socket", path)?;
        }
        if self.serve_socket.is_some() && self.serve_http.is_some() {
            return Err("--serve-socket and --serve-http are mutually exclusive".to_owned());
        }
        if let Some(path) = &self.report_json {
            ensure_abs("--report-json", path)?;
        }
        if let Some(path) = &self.screenshot_dir {
            ensure_abs("--screenshot-dir", path)?;
        }
        if self.width == 0 || self.height == 0 {
            return Err("--width and --height must be non-zero".to_owned());
        }
        if self.headless_bench_frames == Some(0) {
            return Err("--headless-bench must be > 0".to_owned());
        }
        Ok(())
    }
}

/// Parse `xsim viewer` / `xsim-viewer` arguments.
///
/// # Errors
/// Returns [`VIEWER_USAGE`] on `--help`/`-h`, or an error string describing invalid options.
pub fn parse_viewer_args(args: &[String]) -> Result<ViewerCliConfig, String> {
    let mut cfg = ViewerCliConfig::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--help" || arg == "-h" {
            return Err(VIEWER_USAGE.to_owned());
        }
        apply_viewer_flag(&mut cfg, arg, &mut iter)?;
    }
    cfg.validate()?;
    Ok(cfg)
}

fn apply_viewer_flag(
    cfg: &mut ViewerCliConfig,
    flag: &str,
    iter: &mut std::slice::Iter<'_, String>,
) -> Result<(), String> {
    match flag {
        "--shm-path" => cfg.shm_path = Some(PathBuf::from(next_val(flag, iter)?)),
        "--gpud-socket" => cfg.gpud_socket = Some(PathBuf::from(next_val(flag, iter)?)),
        "--display-id" => cfg.display_id = parse_u32(flag, next_val(flag, iter)?)?,
        "--serve-socket" => cfg.serve_socket = Some(PathBuf::from(next_val(flag, iter)?)),
        "--serve-http" => cfg.serve_http = Some(parse_socket_addr(next_val(flag, iter)?)?),
        "--backend" => cfg.backend = parse_backend(next_val(flag, iter)?)?,
        "--fps-tier" => cfg.fps_tier = parse_fps_tier(next_val(flag, iter)?)?,
        "--present-mode" => cfg.present_mode = parse_present_mode(next_val(flag, iter)?)?,
        "--width" => cfg.width = parse_u32(flag, next_val(flag, iter)?)?,
        "--height" => cfg.height = parse_u32(flag, next_val(flag, iter)?)?,
        "--headless-bench" => {
            cfg.headless_bench_frames = Some(parse_u32(flag, next_val(flag, iter)?)?);
        }
        "--exit-after-frames" => {
            cfg.exit_after_frames = Some(parse_u64(flag, next_val(flag, iter)?)?);
        }
        "--exit-after-ms" => cfg.exit_after_ms = Some(parse_u64(flag, next_val(flag, iter)?)?),
        "--report-json" => cfg.report_json = Some(PathBuf::from(next_val(flag, iter)?)),
        "--screenshot-dir" => cfg.screenshot_dir = Some(PathBuf::from(next_val(flag, iter)?)),
        "--no-toolbar" => cfg.show_toolbar = false,
        "--sync-clipboard" => cfg.sync_clipboard = true,
        "--quiet" => cfg.quiet = true,
        other => return Err(format!("unknown option `{other}`\n{VIEWER_USAGE}")),
    }
    Ok(())
}

fn next_val<'a>(flag: &str, iter: &mut std::slice::Iter<'a, String>) -> Result<&'a str, String> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn parse_socket_addr(raw: &str) -> Result<SocketAddr, String> {
    raw.parse::<SocketAddr>()
        .map_err(|err| format!("invalid --serve-http `{raw}`: {err}"))
}

fn parse_backend(raw: &str) -> Result<ViewerBackend, String> {
    match raw {
        "auto" => Ok(ViewerBackend::Auto),
        "hardware" => Ok(ViewerBackend::Hardware),
        "lavapipe" => Ok(ViewerBackend::Lavapipe),
        _ => Err(format!(
            "invalid --backend `{raw}` (expected auto|hardware|lavapipe)"
        )),
    }
}

fn parse_fps_tier(raw: &str) -> Result<TargetFpsTier, String> {
    match raw {
        "30" => Ok(TargetFpsTier::Bare30),
        "60" => Ok(TargetFpsTier::Expected60),
        "120" => Ok(TargetFpsTier::Stretch120),
        _ => Err(format!("invalid --fps-tier `{raw}` (expected 30|60|120)")),
    }
}

fn parse_present_mode(raw: &str) -> Result<SwapchainPresentMode, String> {
    match raw {
        "mailbox" => Ok(SwapchainPresentMode::Mailbox),
        "fifo" => Ok(SwapchainPresentMode::Fifo),
        _ => Err(format!(
            "invalid --present-mode `{raw}` (expected mailbox|fifo)"
        )),
    }
}

fn parse_u32(flag: &str, raw: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .map_err(|err| format!("invalid `{flag}` `{raw}`: {err}"))
}

fn parse_u64(flag: &str, raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|err| format!("invalid `{flag}` `{raw}`: {err}"))
}

fn ensure_abs(flag: &str, path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("{flag} must be absolute: `{}`", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_live_and_bench_flags() {
        let live = parse_viewer_args(&vec_args(&[
            "--shm-path",
            "/tmp/xsim/frames.shm",
            "--display-id",
            "2",
            "--serve-socket",
            "/tmp/xsim/serve.sock",
            "--backend",
            "hardware",
            "--fps-tier",
            "120",
            "--present-mode",
            "mailbox",
            "--width",
            "500",
            "--height",
            "1000",
            "--exit-after-frames",
            "10",
            "--exit-after-ms",
            "5000",
            "--report-json",
            "/tmp/xsim/report.json",
            "--no-toolbar",
            "--sync-clipboard",
            "--screenshot-dir",
            "/tmp/xsim/shots",
            "--quiet",
        ]));
        let Ok(cfg) = live else {
            panic!("expected valid live config");
        };
        assert_eq!(cfg.display_id, 2);
        assert_eq!(cfg.backend, ViewerBackend::Hardware);
        assert_eq!(cfg.fps_tier, TargetFpsTier::Stretch120);
        assert_eq!(cfg.present_mode, SwapchainPresentMode::Mailbox);
        assert_eq!(cfg.width, 500);
        assert_eq!(cfg.height, 1000);
        assert!(!cfg.show_toolbar);
        assert!(cfg.sync_clipboard);
        assert_eq!(cfg.screenshot_dir, Some(PathBuf::from("/tmp/xsim/shots")));
        assert!(cfg.to_viewer_contract().is_ok());
        assert_eq!(
            ViewerCliConfig::default().present_mode,
            SwapchainPresentMode::Mailbox
        );

        let bench = parse_viewer_args(&vec_args(&[
            "--headless-bench",
            "60",
            "--backend",
            "lavapipe",
        ]));
        assert!(bench.is_ok());
    }

    #[test]
    fn rejects_invalid_flag_combinations() {
        assert_eq!(
            parse_viewer_args(&vec_args(&["--help"])),
            Err(VIEWER_USAGE.to_owned())
        );
        assert!(parse_viewer_args(&vec_args(&[])).is_err());
        assert!(parse_viewer_args(&vec_args(&["--shm-path", "relative.shm"])).is_err());
        assert!(
            parse_viewer_args(&vec_args(&[
                "--headless-bench",
                "10",
                "--serve-socket",
                "/tmp/serve.sock",
                "--serve-http",
                "127.0.0.1:8080",
            ]))
            .is_err()
        );
        assert!(parse_viewer_args(&vec_args(&["--headless-bench", "0"])).is_err());
    }

    #[test]
    fn viewport_preserves_aspect_and_maps_basis_points() {
        let rect = ViewportRect::fit_aspect(1000, 1000, 1170, 2532);
        assert_eq!(rect.height, 1000);
        assert_eq!(rect.width, 462);
        assert_eq!(rect.x, 269);
        assert_eq!(rect.y, 0);

        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(rect.map_pointer_bp(invalid, 500.0), None);
            assert_eq!(rect.map_pointer_bp(500.0, invalid), None);
            assert_eq!(rect.clamp_pointer_bp(invalid, 500.0), None);
        }
        assert_eq!(rect.map_pointer_bp(100.0, 500.0), None);
        assert_eq!(rect.map_pointer_bp(269.0, 0.0), Some((0, 0)));
        assert_eq!(rect.map_pointer_bp(500.0, 500.0), Some((5000, 5000)));
        assert_eq!(rect.map_pointer_bp(731.0, 1000.0), Some((10_000, 10_000)));
        assert_eq!(rect.clamp_pointer_bp(0.0, 2000.0), Some((0, 10_000)));
    }
}
