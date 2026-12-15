#![forbid(unsafe_code)]
//! Host-native `xsim-gpud` Metal-on-Vulkan daemon entrypoint.

use std::env;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::process::ExitCode;

#[expect(
    clippy::let_underscore_must_use,
    reason = "best-effort diagnostic output before daemon exit"
)]
fn write_line(mut stream: impl Write, text: &str) {
    let _ = writeln!(stream, "{text}");
}

fn ksm_requested(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "daemon binary entry point reads process env and argv"
)]
fn main() -> ExitCode {
    let env_quiet = env::var_os("XSIM_METAL_QUIET").as_deref() == Some(OsStr::new("1"));
    let env_frame_trace = env::var_os("XSIM_FRAME_TRACE").as_deref() == Some(OsStr::new("1"));
    match xsim_gpud::parse_daemon_args(env::args_os().skip(1), env_quiet, env_frame_trace) {
        Ok(mut args) => {
            args.enable_ksm = ksm_requested(env::var("XSIM_GPUD_KSM").ok().as_deref());
            match xsim_gpud::run_daemon(&args) {
                Ok(code) => code,
                Err(msg) => {
                    write_line(io::stderr(), &format!("xsim-gpud error: {msg}"));
                    ExitCode::from(1)
                }
            }
        }
        Err(msg) => {
            if msg == xsim_gpud::DAEMON_USAGE {
                write_line(io::stdout(), &msg);
                ExitCode::SUCCESS
            } else {
                write_line(io::stderr(), &format!("xsim-gpud error: {msg}"));
                ExitCode::from(2)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ksm_requested;

    #[test]
    fn ksm_requires_an_explicit_opt_in() {
        assert!(!ksm_requested(None));
        for value in ["", "0", "false", "no", "off", "2"] {
            assert!(!ksm_requested(Some(value)), "{value}");
        }
        for value in ["1", " True ", "YES", "on"] {
            assert!(ksm_requested(Some(value)), "{value}");
        }
    }
}
