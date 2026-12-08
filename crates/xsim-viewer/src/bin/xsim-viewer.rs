#![forbid(unsafe_code)]
//! Standalone Vulkan viewer binary for `xsim`.

use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

#[expect(
    clippy::let_underscore_must_use,
    reason = "best-effort diagnostic output before viewer exit"
)]
fn write_line(mut stream: impl Write, text: &str) {
    let _ = writeln!(stream, "{text}");
}

#[expect(
    clippy::disallowed_methods,
    reason = "viewer binary entry point reads process argv"
)]
fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match xsim_viewer::parse_viewer_args(&args) {
        Ok(cfg) => match xsim_viewer::run_viewer(&cfg, &mut io::stdout().lock()) {
            Ok(_) => ExitCode::SUCCESS,
            Err(msg) => {
                write_line(io::stderr(), &format!("xsim-viewer error: {msg}"));
                ExitCode::from(1)
            }
        },
        Err(msg) => {
            if msg == xsim_viewer::VIEWER_USAGE {
                write_line(io::stdout(), &msg);
                ExitCode::SUCCESS
            } else {
                write_line(io::stderr(), &format!("xsim-viewer error: {msg}"));
                ExitCode::from(2)
            }
        }
    }
}
