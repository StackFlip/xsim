//! Configuration parsing and validation for `xsim-serve`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::auth::ServeOptions;
use crate::codec_ffi::CodecPreference;

/// CLI usage summary for `xsim serve` and `xsim-serve`.
pub const SERVE_USAGE: &str = "usage: xsim serve --display-socket <PATH> --input-socket <PATH> [--shm-path <PATH>] [--serve-socket <PATH>] [--prefetch-dyld-dir <PATH>] [--http-listen <ADDR:PORT>] [--a11y-socket <PATH>] [--audio-socket <PATH>] [--webinspector-socket <PATH>] [--mdns-socket <PATH>] [--allow-host-port <PORT[,PORT...]>] [--audio-backend auto|pipewire|pulse|null] [--simctl-bin <PATH>] [--simctl-udid <UDID>] [--simctl-state-dir <PATH>] [--simctl-runtimes-dir <PATH>] [--simctl-engine <ENGINE>] [--ffmpeg-bin <PATH>] [--watch-only] [--auth-token <TOKEN>] [--oauth-secret <SECRET>] [--oauth-issuer <ISSUER>] [--oauth-audience <AUD>] [--oauth-client <ID:SECRET>] [--codec auto|nvenc|vaapi|openh264] [--state-dir <PATH>] [--disable-mcp] [--quiet] [--frame-trace]";

/// Selected host audio output backend for guest `audio.sock` PCM streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AudioBackendKind {
    #[default]
    Auto,
    PipeWire,
    Pulse,
    Null,
}

impl AudioBackendKind {
    /// Parse an `--audio-backend` CLI value.
    ///
    /// # Errors
    /// Returns a descriptive error for unrecognized backend names.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "auto" => Ok(Self::Auto),
            "pipewire" => Ok(Self::PipeWire),
            "pulse" => Ok(Self::Pulse),
            "null" => Ok(Self::Null),
            other => Err(format!(
                "invalid --audio-backend {other:?}, expected auto|pipewire|pulse|null"
            )),
        }
    }

    /// Canonical lowercase backend identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::PipeWire => "pipewire",
            Self::Pulse => "pulse",
            Self::Null => "null",
        }
    }
}

/// Optional `xsim simctl` invocation parameters for viewer/HTTP control endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimctlControlConfig {
    pub simctl_bin: PathBuf,
    pub udid: String,
    pub state_dir: PathBuf,
    pub runtimes_dir: PathBuf,
    pub engine: String,
}

impl SimctlControlConfig {
    /// Validate non-empty UDID/binary/engine and absolute state/runtimes directories.
    ///
    /// # Errors
    /// Returns a descriptive error string when any control field is invalid.
    pub fn validate(&self) -> Result<(), String> {
        if self.simctl_bin.as_os_str().is_empty() {
            return Err("--simctl-bin cannot be empty".to_owned());
        }
        if self.udid.trim().is_empty() {
            return Err("--simctl-udid cannot be empty".to_owned());
        }
        if self.engine.trim().is_empty() {
            return Err("--simctl-engine cannot be empty".to_owned());
        }
        ensure_abs("simctl_state_dir", &self.state_dir)?;
        ensure_abs("simctl_runtimes_dir", &self.runtimes_dir)?;
        Ok(())
    }
}

/// Runtime configuration for the headless `xsim-serve` daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeConfig {
    pub display_socket: PathBuf,
    pub input_socket: PathBuf,
    pub shm_path: Option<PathBuf>,
    pub serve_socket: Option<PathBuf>,
    /// Prepared host dyld cache directory for optional background warmup.
    pub prefetch_dyld_dir: Option<PathBuf>,
    pub http_listen: Option<SocketAddr>,
    pub ffmpeg_bin: PathBuf,
    pub verbosity: LogVerbosity,
    pub a11y_socket: Option<PathBuf>,
    pub audio_socket: Option<PathBuf>,
    pub webinspector_socket: Option<PathBuf>,
    pub mdns_socket: Option<PathBuf>,
    pub audio_backend: AudioBackendKind,
    pub control: Option<SimctlControlConfig>,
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
        if let Some(path) = &self.prefetch_dyld_dir {
            ensure_abs("--prefetch-dyld-dir", path)?;
        }
        if let Some(path) = &self.audio_socket {
            ensure_abs("audio_socket", path)?;
        }
        self.validate_distinct_opt("--a11y-socket", "a11y_socket", self.a11y_socket.as_ref())?;
        self.validate_distinct_opt(
            "--webinspector-socket",
            "webinspector_socket",
            self.webinspector_socket.as_ref(),
        )?;
        self.validate_distinct_opt("--mdns-socket", "mdns_socket", self.mdns_socket.as_ref())?;
        if let Some(ctrl) = &self.control {
            ctrl.validate()?;
        }
        if self.serve_socket.is_none() && self.http_listen.is_none() {
            return Err("at least one of --serve-socket or --http-listen is required".to_owned());
        }
        if self.ffmpeg_bin.as_os_str().is_empty() {
            return Err("--ffmpeg-bin cannot be empty".to_owned());
        }
        Ok(())
    }

    fn validate_distinct_opt(
        &self,
        flag: &str,
        name: &str,
        target: Option<&PathBuf>,
    ) -> Result<(), String> {
        let Some(path) = target else {
            return Ok(());
        };
        ensure_abs(name, path)?;
        let shm = self.effective_shm_path();
        let matches = [
            Some(&self.display_socket),
            Some(&self.input_socket),
            Some(&shm),
            self.serve_socket.as_ref(),
            self.audio_socket.as_ref(),
            self.a11y_socket.as_ref(),
            self.webinspector_socket.as_ref(),
            self.mdns_socket.as_ref(),
        ]
        .into_iter()
        .flatten()
        .filter(|other| *other == path)
        .count();
        if matches > 1 {
            return Err(format!("{flag} requires a distinct path"));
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

#[derive(Default)]
struct ServeParseBuilder {
    display_socket: Option<PathBuf>,
    input_socket: Option<PathBuf>,
    shm_path: Option<PathBuf>,
    serve_socket: Option<PathBuf>,
    prefetch_dyld_dir: Option<PathBuf>,
    http_listen: Option<SocketAddr>,
    ffmpeg_bin: Option<PathBuf>,
    verbosity: LogVerbosity,
    a11y_socket: Option<PathBuf>,
    audio_socket: Option<PathBuf>,
    webinspector_socket: Option<PathBuf>,
    mdns_socket: Option<PathBuf>,
    audio_backend: AudioBackendKind,
    simctl_bin: Option<PathBuf>,
    simctl_udid: Option<String>,
    simctl_state_dir: Option<PathBuf>,
    simctl_runtimes_dir: Option<PathBuf>,
    simctl_engine: Option<String>,
    options: Option<ServeOptions>,
}

impl ServeParseBuilder {
    fn apply(&mut self, args: &[String], idx: &mut usize, flag: &str) -> Result<(), String> {
        match flag {
            "--help" | "-h" => return Err(SERVE_USAGE.to_owned()),
            "--quiet" => self.verbosity = LogVerbosity::Quiet,
            "--frame-trace" => self.verbosity = LogVerbosity::FrameTrace,
            "--display-socket"
            | "--input-socket"
            | "--shm-path"
            | "--serve-socket"
            | "--prefetch-dyld-dir"
            | "--a11y-socket"
            | "--audio-socket"
            | "--webinspector-socket"
            | "--mdns-socket"
            | "--ffmpeg-bin" => return self.apply_path(args, idx, flag),
            "--audio-backend" => {
                let raw = take_arg_val(args, idx, flag)?;
                self.audio_backend = AudioBackendKind::parse(&raw)?;
                return Ok(());
            }
            "--http-listen" => {
                let raw = take_arg_val(args, idx, flag)?;
                self.http_listen = Some(
                    raw.parse::<SocketAddr>()
                        .map_err(|e| format!("invalid --http-listen {raw:?}: {e}"))?,
                );
                return Ok(());
            }
            "--simctl-bin"
            | "--simctl-udid"
            | "--simctl-state-dir"
            | "--simctl-runtimes-dir"
            | "--simctl-engine" => return self.apply_control(args, idx, flag),
            "--auth-token" | "--oauth-secret" | "--oauth-issuer" | "--oauth-audience"
            | "--oauth-client" | "--codec" | "--state-dir" | "--disable-mcp" | "--watch-only"
            | "--allow-host-port"
                if self.options.is_some() =>
            {
                return self.apply_runtime_option(args, idx, flag);
            }
            other => return Err(format!("unknown flag {other:?}\n{SERVE_USAGE}")),
        }
        *idx = idx.saturating_add(1);
        Ok(())
    }

    fn apply_runtime_option(
        &mut self,
        args: &[String],
        idx: &mut usize,
        flag: &str,
    ) -> Result<(), String> {
        let Some(opts) = self.options.as_mut() else {
            return Err(format!("unknown flag {flag:?}"));
        };
        if flag == "--watch-only" {
            opts.auth.watch_only = true;
            *idx = idx.saturating_add(1);
            return Ok(());
        }
        if flag == "--disable-mcp" {
            opts.mcp_enabled = false;
            *idx = idx.saturating_add(1);
            return Ok(());
        }
        let val = take_arg_val(args, idx, flag)?;
        match flag {
            "--auth-token" | "--oauth-secret" if val.trim().is_empty() => {
                return Err(format!("{flag} cannot be empty"));
            }
            "--auth-token" => opts.auth.add_static_token(&val),
            "--oauth-secret" => opts.auth.oauth_hs256_secret = Some(val.into_bytes()),
            "--oauth-issuer" => opts.auth.oauth_issuer = Some(val),
            "--oauth-audience" => opts.auth.oauth_audience = Some(val),
            "--oauth-client" => {
                let Some((cid, csec)) = val.split_once(':') else {
                    return Err("invalid --oauth-client (expected <ID:SECRET>)".to_owned());
                };
                if cid.is_empty() || csec.is_empty() {
                    return Err("invalid --oauth-client (empty id or secret)".to_owned());
                }
                opts.auth.add_oauth_client(cid, csec);
            }
            "--codec" => opts.codec_preference = CodecPreference::parse(&val)?,
            "--state-dir" => opts.state_dir = Some(PathBuf::from(val)),
            "--allow-host-port" => {
                let parsed = crate::host_ports::parse_allow_host_ports(&val)?;
                opts.allow_host_ports.extend(parsed);
                opts.allow_host_ports =
                    crate::host_ports::validate_allow_host_ports(&opts.allow_host_ports)?;
            }
            other => return Err(format!("unknown option flag {other:?}")),
        }
        Ok(())
    }

    fn apply_path(&mut self, args: &[String], idx: &mut usize, flag: &str) -> Result<(), String> {
        let path = PathBuf::from(take_arg_val(args, idx, flag)?);
        match flag {
            "--display-socket" => self.display_socket = Some(path),
            "--input-socket" => self.input_socket = Some(path),
            "--shm-path" => self.shm_path = Some(path),
            "--serve-socket" => self.serve_socket = Some(path),
            "--prefetch-dyld-dir" => self.prefetch_dyld_dir = Some(path),
            "--a11y-socket" => self.a11y_socket = Some(path),
            "--audio-socket" => self.audio_socket = Some(path),
            "--webinspector-socket" => self.webinspector_socket = Some(path),
            "--mdns-socket" => self.mdns_socket = Some(path),
            "--ffmpeg-bin" => self.ffmpeg_bin = Some(path),
            other => return Err(format!("unknown path flag {other:?}")),
        }
        Ok(())
    }

    fn apply_control(
        &mut self,
        args: &[String],
        idx: &mut usize,
        flag: &str,
    ) -> Result<(), String> {
        let val = take_arg_val(args, idx, flag)?;
        match flag {
            "--simctl-bin" => self.simctl_bin = Some(PathBuf::from(val)),
            "--simctl-udid" => self.simctl_udid = Some(val),
            "--simctl-state-dir" => self.simctl_state_dir = Some(PathBuf::from(val)),
            "--simctl-runtimes-dir" => self.simctl_runtimes_dir = Some(PathBuf::from(val)),
            "--simctl-engine" => self.simctl_engine = Some(val),
            other => return Err(format!("unknown control flag {other:?}")),
        }
        Ok(())
    }

    fn finish_control(&self) -> Result<Option<SimctlControlConfig>, String> {
        let any_set = self.simctl_bin.is_some()
            || self.simctl_udid.is_some()
            || self.simctl_state_dir.is_some()
            || self.simctl_runtimes_dir.is_some()
            || self.simctl_engine.is_some();
        if !any_set {
            return Ok(None);
        }
        Ok(Some(SimctlControlConfig {
            simctl_bin: self
                .simctl_bin
                .clone()
                .unwrap_or_else(|| PathBuf::from("xsim")),
            udid: self
                .simctl_udid
                .clone()
                .ok_or_else(|| "missing --simctl-udid when control flags are set".to_owned())?,
            state_dir: self.simctl_state_dir.clone().ok_or_else(|| {
                "missing --simctl-state-dir when control flags are set".to_owned()
            })?,
            runtimes_dir: self.simctl_runtimes_dir.clone().ok_or_else(|| {
                "missing --simctl-runtimes-dir when control flags are set".to_owned()
            })?,
            engine: self
                .simctl_engine
                .clone()
                .unwrap_or_else(|| "podman".to_owned()),
        }))
    }
}

/// Parse command-line arguments after `xsim serve` or `xsim-serve`.
///
/// # Errors
/// Returns [`SERVE_USAGE`] when `--help`/`-h` is requested, or a descriptive error for invalid flags/values.
pub fn parse_serve_args(args: &[String]) -> Result<ServeConfig, String> {
    parse_serve_args_inner(args, None, || None).map(|(cfg, _)| cfg)
}

/// Parse command-line arguments together with extended auth/hub/codec [`ServeOptions`].
///
/// # Errors
/// Returns [`SERVE_USAGE`] when `--help`/`-h` is requested, or a descriptive error for invalid flags/values.
pub fn parse_serve_args_with_options(
    args: &[String],
) -> Result<(ServeConfig, ServeOptions), String> {
    parse_serve_args_with_options_and_env(args, None)
}

/// Parse extended options with an explicit `XSIM_H264_CODEC` fallback for an omitted `--codec`.
///
/// # Errors
/// Returns the usage text, a CLI validation error, or an invalid codec fallback error.
pub fn parse_serve_args_with_options_and_env(
    args: &[String],
    h264_codec_env: Option<&str>,
) -> Result<(ServeConfig, ServeOptions), String> {
    parse_serve_args_with_codec_fallback(args, || h264_codec_env.map(str::to_owned))
}

// Only the parser knows whether a codec-like argument was consumed as another flag's value.
pub(crate) fn parse_serve_args_with_codec_fallback(
    args: &[String],
    fallback: impl FnOnce() -> Option<String>,
) -> Result<(ServeConfig, ServeOptions), String> {
    parse_serve_args_inner(args, Some(ServeOptions::default()), fallback)
}

fn parse_serve_args_inner(
    args: &[String],
    initial_opts: Option<ServeOptions>,
    codec_fallback: impl FnOnce() -> Option<String>,
) -> Result<(ServeConfig, ServeOptions), String> {
    let mut b = ServeParseBuilder {
        options: initial_opts,
        ..ServeParseBuilder::default()
    };
    let mut idx = 0_usize;
    let mut saw_codec_flag = false;
    while let Some(arg) = args.get(idx) {
        if let Some(opts) = b.options.as_mut()
            && let Some(raw) = arg.strip_prefix("--codec=")
        {
            opts.codec_preference = CodecPreference::parse(raw)?;
            saw_codec_flag = true;
            idx = idx.saturating_add(1);
            continue;
        }
        b.apply(args, &mut idx, arg)?;
        saw_codec_flag |= arg == "--codec";
    }

    let control = b.finish_control()?;
    let mut options = b.options.unwrap_or_default();
    if !saw_codec_flag && let Some(raw) = codec_fallback().filter(|s| !s.trim().is_empty()) {
        options.codec_preference =
            CodecPreference::parse(&raw).map_err(|err| format!("XSIM_H264_CODEC: {err}"))?;
    }
    if options.state_dir.is_none() {
        options.state_dir = control.as_ref().map(|c| c.state_dir.clone());
    }
    let cfg = ServeConfig {
        display_socket: b
            .display_socket
            .ok_or_else(|| format!("missing --display-socket\n{SERVE_USAGE}"))?,
        input_socket: b
            .input_socket
            .ok_or_else(|| format!("missing --input-socket\n{SERVE_USAGE}"))?,
        shm_path: b.shm_path,
        serve_socket: b.serve_socket,
        prefetch_dyld_dir: b.prefetch_dyld_dir,
        http_listen: b.http_listen,
        ffmpeg_bin: b.ffmpeg_bin.unwrap_or_else(|| PathBuf::from("ffmpeg")),
        verbosity: b.verbosity,
        a11y_socket: b.a11y_socket,
        audio_socket: b.audio_socket,
        webinspector_socket: b.webinspector_socket,
        mdns_socket: b.mdns_socket,
        audio_backend: b.audio_backend,
        control,
    };
    cfg.validate()?;
    options.auth.validate()?;
    Ok((cfg, options))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    fn codec_args() -> Vec<String> {
        vecs(&[
            "--display-socket",
            "/tmp/d",
            "--input-socket",
            "/tmp/i",
            "--serve-socket",
            "/tmp/s",
        ])
    }

    #[test]
    fn codec_env_defaults_and_valid_preferences() {
        for (raw, expected) in [
            (None, CodecPreference::Auto),
            (Some("  \t"), CodecPreference::Auto),
            (Some("auto"), CodecPreference::Auto),
            (Some("openh264"), CodecPreference::Openh264),
            (Some("nvenc"), CodecPreference::Nvenc),
            (Some("vaapi"), CodecPreference::Vaapi),
        ] {
            let (_, opts) = parse_serve_args_with_options_and_env(&codec_args(), raw).unwrap();
            assert_eq!(opts.codec_preference, expected);
        }
    }

    #[test]
    fn explicit_codec_even_auto_overrides_invalid_or_conflicting_env() {
        let mut args = codec_args();
        args.extend(vecs(&["--codec", "auto"]));
        for raw in ["bad", "nvenc"] {
            let (_, opts) = parse_serve_args_with_options_and_env(&args, Some(raw)).unwrap();
            assert_eq!(opts.codec_preference, CodecPreference::Auto);
        }
        args.extend(vecs(&["--codec", "vaapi"]));
        let (_, opts) = parse_serve_args_with_options_and_env(&args, Some("openh264")).unwrap();
        assert_eq!(opts.codec_preference, CodecPreference::Vaapi);
    }

    #[test]
    fn invalid_codec_env_is_rejected_even_when_another_flag_has_codec_as_its_value() {
        let mut args = codec_args();
        assert!(parse_serve_args_with_options_and_env(&args, Some("bad")).is_err());
        args.extend(vecs(&["--auth-token", "--codec"]));
        assert!(parse_serve_args_with_options_and_env(&args, Some("bad")).is_err());
    }

    #[test]
    fn prefetch_dyld_dir_is_optional_and_must_be_absolute() {
        let mut args = vecs(&[
            "--display-socket",
            "/tmp/d",
            "--input-socket",
            "/tmp/i",
            "--serve-socket",
            "/tmp/s",
        ]);
        assert_eq!(parse_serve_args(&args).unwrap().prefetch_dyld_dir, None);
        args.push("--prefetch-dyld-dir".to_owned());
        assert!(parse_serve_args(&args).is_err());
        args.push("relative".to_owned());
        assert!(parse_serve_args(&args).unwrap_err().contains("absolute"));
        args.pop();
        args.push("/runtime/dyld".to_owned());
        assert_eq!(
            parse_serve_args(&args).unwrap().prefetch_dyld_dir,
            Some(PathBuf::from("/runtime/dyld"))
        );
    }

    #[test]
    fn accessibility_socket_requires_an_absolute_distinct_path() {
        let mut args = vecs(&[
            "--display-socket",
            "/tmp/d",
            "--input-socket",
            "/tmp/i",
            "--serve-socket",
            "/tmp/s",
            "--a11y-socket",
        ]);
        assert!(parse_serve_args(&args).is_err());
        for invalid in ["", "relative", "/tmp/i", "/tmp/s", "/tmp/frames.shm"] {
            args.push(invalid.to_owned());
            assert!(parse_serve_args(&args).is_err());
            args.pop();
        }
        args.push("/tmp/a11y.sock".to_owned());
        assert_eq!(
            parse_serve_args(&args).unwrap().a11y_socket,
            Some(PathBuf::from("/tmp/a11y.sock"))
        );
    }

    #[test]
    fn webinspector_socket_requires_an_absolute_distinct_path() {
        let mut args = vecs(&[
            "--display-socket",
            "/tmp/d",
            "--input-socket",
            "/tmp/i",
            "--serve-socket",
            "/tmp/s",
            "--a11y-socket",
            "/tmp/a11y.sock",
            "--webinspector-socket",
        ]);
        assert!(parse_serve_args(&args).is_err());
        for invalid in [
            "",
            "relative",
            "/tmp/i",
            "/tmp/s",
            "/tmp/frames.shm",
            "/tmp/a11y.sock",
        ] {
            args.push(invalid.to_owned());
            assert!(parse_serve_args(&args).is_err());
            args.pop();
        }
        args.push("/tmp/webinspector.sock".to_owned());
        assert_eq!(
            parse_serve_args(&args).unwrap().webinspector_socket,
            Some(PathBuf::from("/tmp/webinspector.sock"))
        );
    }

    #[test]
    fn mdns_socket_requires_an_absolute_distinct_path() {
        let mut args = vecs(&[
            "--display-socket",
            "/tmp/d",
            "--input-socket",
            "/tmp/i",
            "--serve-socket",
            "/tmp/s",
            "--webinspector-socket",
            "/tmp/wi.sock",
            "--mdns-socket",
        ]);
        assert!(parse_serve_args(&args).is_err());
        for invalid in ["", "relative", "/tmp/i", "/tmp/wi.sock", "/tmp/frames.shm"] {
            args.push(invalid.to_owned());
            assert!(parse_serve_args(&args).is_err());
            args.pop();
        }
        args.push("/tmp/mdns.sock".to_owned());
        assert_eq!(
            parse_serve_args(&args).unwrap().mdns_socket,
            Some(PathBuf::from("/tmp/mdns.sock"))
        );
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
            "--audio-socket",
            "/tmp/xsim/audio.sock",
            "--audio-backend",
            "pipewire",
            "--simctl-udid",
            "11111111-1111-1111-1111-111111111111",
            "--simctl-state-dir",
            "/tmp/xsim/state",
            "--simctl-runtimes-dir",
            "/tmp/xsim/runtimes",
            "--frame-trace",
        ]))
        .unwrap();
        assert_eq!(
            cfg.effective_shm_path(),
            PathBuf::from("/tmp/xsim/frames.shm")
        );
        assert_eq!(cfg.verbosity, LogVerbosity::FrameTrace);
        assert_eq!(cfg.audio_backend, AudioBackendKind::PipeWire);
        assert!(cfg.control.is_some());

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
        assert!(
            parse_serve_args(&vecs(&[
                "--display-socket",
                "/tmp/d",
                "--input-socket",
                "/tmp/i",
                "--http-listen",
                "127.0.0.1:8080",
                "--audio-backend",
                "alsa"
            ]))
            .is_err()
        );
        assert_eq!(
            parse_serve_args(&vecs(&["--help"])).unwrap_err(),
            SERVE_USAGE
        );
    }
}
