#![forbid(unsafe_code)]
//! Host-native headless `xsim-serve` video/HID bridge entrypoint.

use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

#[expect(
    clippy::let_underscore_must_use,
    reason = "best-effort diagnostic output before daemon exit"
)]
fn write_line(mut stream: impl Write, text: &str) {
    let _ = writeln!(stream, "{text}");
}

#[expect(
    clippy::disallowed_methods,
    reason = "serve daemon binary entry point reads process argv and environment"
)]
fn main() -> ExitCode {
    let args = env::args().skip(1);
    match xsim_serve::auth::ServeOptions::from_args_and_lookup(args, |key| env::var(key).ok()) {
        Ok((cfg, opts)) => {
            match xsim_serve::server::run_foreground_with_options(
                &cfg,
                opts,
                &mut io::stdout().lock(),
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(msg) => {
                    write_line(io::stderr(), &format!("xsim-serve error: {msg}"));
                    ExitCode::from(1)
                }
            }
        }
        Err(msg) => {
            if msg == xsim_serve::config::SERVE_USAGE {
                write_line(io::stdout(), &msg);
                ExitCode::SUCCESS
            } else {
                write_line(io::stderr(), &format!("xsim-serve error: {msg}"));
                ExitCode::from(2)
            }
        }
    }
}
