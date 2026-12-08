//! Configuration parsing and validation for `xsim-serve`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// CLI usage summary for `xsim serve` and `xsim-serve`.
pub const SERVE_USAGE: &str = "usage: xsim serve --display-socket <PATH> --input-socket <PATH> [--shm-path <PATH>] [--serve-socket <PATH>] [--http-listen <ADDR:PORT>] [--ffmpeg-bin <PATH>] [--quiet] [--frame-trace]";

/// Runtime configuration for the headless `xsim-serve` daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeConfig {
    pub display_socket: PathBuf,
    pub input_socket: PathBuf,
    pub shm_path: Option<PathBuf>,
    pub serve_socket: Option<PathBuf>,
    pub http_listen: Option<SocketAddr>,
    pub ffmpeg_bin: PathBuf,
    pub verbosity: LogVerbosity,
}

/// Logging verbosity selection for `xsim-serve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogVerbosity {
    Quiet,
    #[default]
    Normal,
    FrameTrace,
}

impl ServeConfig {
    /// Return the effective `frames.shm` path (`shm_path` override or sibling of `display_socket`).
    #[must_use]
    pub fn effective_shm_path(&self) -> PathBuf {
        match &self.shm_path {
            Some(path) => path.clone(),
            None => self.display_socket.parent().map_or_else(
                || PathBuf::from("/frames.shm"),
                |parent| parent.join("frames.shm"),
            ),
        }
    }

    /// Validate absolute path invariants and listener targets.
    ///
    /// # Errors
    /// Returns an error string when required socket paths are relative or no server endpoint is enabled.
    pub fn validate(&self) -> Result<(), String> {
        ensure_abs("display_socket", &self.display_socket)?;
        ensure_abs("input_socket", &self.input_socket)?;
        if let Some(path) = &self.shm_path {
            ensure_abs("shm_path", path)?;
        }
        if let Some(path) = &self.serve_socket {
            ensure_abs("serve_socket", path)?;
        }
        if self.serve_socket.is_none() && self.http_listen.is_none() {
            return Err("at least one of --serve-socket or --http-listen is required".to_owned());
        }
        if self.ffmpeg_bin.as_os_str().is_empty() {
            return Err("--ffmpeg-bin cannot be empty".to_owned());
        }
        Ok(())
    }
}

fn ensure_abs(name: &str, path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err(format!("{name} cannot be empty"));
    }
    if !path.is_absolute() {
        return Err(format!("{name} must be absolute, got {}", path.display()));
    }
    Ok(())
}

fn take_arg_val(args: &[String], idx: &mut usize, flag: &str) -> Result<String, String> {
    let next = idx.saturating_add(1);
    let Some(val) = args.get(next) else {
        return Err(format!("missing value after {flag}"));
    };
    *idx = next.saturating_add(1);
    Ok(val.clone())
}

/// Parse command-line arguments after `xsim serve` or `xsim-serve`.
///
/// # Errors
/// Returns [`SERVE_USAGE`] when `--help`/`-h` is requested, or a descriptive error for invalid flags/values.
pub fn parse_serve_args(args: &[String]) -> Result<ServeConfig, String> {
    let mut display_socket: Option<PathBuf> = None;
    let mut input_socket: Option<PathBuf> = None;
    let mut shm_path: Option<PathBuf> = None;
    let mut serve_socket: Option<PathBuf> = None;
    let mut http_listen: Option<SocketAddr> = None;
    let mut ffmpeg_bin = PathBuf::from("ffmpeg");
    let mut verbosity = LogVerbosity::Normal;

    let mut idx = 0_usize;
    while let Some(arg) = args.get(idx) {
        match arg.as_str() {
            "--help" | "-h" => return Err(SERVE_USAGE.to_owned()),
            "--quiet" => {
                verbosity = LogVerbosity::Quiet;
                idx = idx.saturating_add(1);
            }
            "--frame-trace" => {
                verbosity = LogVerbosity::FrameTrace;
                idx = idx.saturating_add(1);
            }
            "--display-socket" => {
                display_socket = Some(PathBuf::from(take_arg_val(args, &mut idx, arg)?));
            }
            "--input-socket" => {
                input_socket = Some(PathBuf::from(take_arg_val(args, &mut idx, arg)?));
            }
            "--shm-path" => shm_path = Some(PathBuf::from(take_arg_val(args, &mut idx, arg)?)),
            "--serve-socket" => {
                serve_socket = Some(PathBuf::from(take_arg_val(args, &mut idx, arg)?));
            }
            "--ffmpeg-bin" => ffmpeg_bin = PathBuf::from(take_arg_val(args, &mut idx, arg)?),
            "--http-listen" => {
                let raw = take_arg_val(args, &mut idx, arg)?;
                http_listen = Some(
                    raw.parse::<SocketAddr>()
                        .map_err(|e| format!("invalid --http-listen {raw:?}: {e}"))?,
                );
            }
            other => return Err(format!("unknown flag {other:?}\n{SERVE_USAGE}")),
        }
    }

    let cfg = ServeConfig {
        display_socket: display_socket
            .ok_or_else(|| format!("missing --display-socket\n{SERVE_USAGE}"))?,
        input_socket: input_socket
            .ok_or_else(|| format!("missing --input-socket\n{SERVE_USAGE}"))?,
        shm_path,
        serve_socket,
        http_listen,
        ffmpeg_bin,
        verbosity,
    };
    cfg.validate()?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_valid_and_rejects_invalid_serve_args() {
        let cfg = parse_serve_args(&vecs(&[
            "--display-socket",
            "/tmp/xsim/display.sock",
            "--input-socket",
            "/tmp/xsim/input.sock",
            "--http-listen",
            "127.0.0.1:0",
            "--frame-trace",
        ]))
        .unwrap();
        assert_eq!(
            cfg.effective_shm_path(),
            PathBuf::from("/tmp/xsim/frames.shm")
        );
        assert_eq!(cfg.verbosity, LogVerbosity::FrameTrace);

        assert!(
            parse_serve_args(&vecs(&[
                "--display-socket",
                "rel/display.sock",
                "--input-socket",
                "/tmp/i",
                "--http-listen",
                "127.0.0.1:8080"
            ]))
            .is_err()
        );
        assert!(
            parse_serve_args(&vecs(&[
                "--display-socket",
                "/tmp/d",
                "--input-socket",
                "/tmp/i"
            ]))
            .is_err()
        );
        assert_eq!(
            parse_serve_args(&vecs(&["--help"])).unwrap_err(),
            SERVE_USAGE
        );
    }
}
