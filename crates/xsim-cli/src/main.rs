#![forbid(unsafe_code)]
//! Binary entry point for `xsim`.

use std::collections::BTreeMap;
use std::env;
use std::io::{self, Read as _, Write};
use std::process;

const MAX_STDIN_BYTES: u64 = 4 * 1024 * 1024;

#[expect(
    clippy::disallowed_methods,
    reason = "CLI binary entry point reads process argv and environment"
)]
fn main() -> process::ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut env_vars = BTreeMap::new();
    for (k, v) in env::vars_os() {
        if let (Some(key), Some(val)) = (k.to_str(), v.to_str()) {
            env_vars.insert(key.to_owned(), val.to_owned());
        }
    }
    if let Some(code) = xsim_cli::try_run_streaming_stdio(&args, &env_vars) {
        return process::ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    let stdin_buf = read_optional_simctl_stdin(&args);
    let outcome = xsim_cli::run_cli_with_stdin(&args, &env_vars, stdin_buf.as_deref());
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort CLI output write before exit"
    )]
    {
        let _ = io::stdout().write_all(outcome.stdout.as_bytes());
    }
    #[expect(
        clippy::let_underscore_must_use,
        reason = "best-effort CLI output write before exit"
    )]
    {
        let _ = io::stderr().write_all(outcome.stderr.as_bytes());
    }
    process::ExitCode::from(u8::try_from(outcome.exit_code).unwrap_or(1))
}

fn read_optional_simctl_stdin(args: &[String]) -> Option<Vec<u8>> {
    let mut i = 0_usize;
    while i < args.len() {
        let tok = args.get(i)?;
        if tok == "--engine" {
            i = i.saturating_add(2);
            continue;
        }
        if tok.starts_with("--engine=") || tok.starts_with("--") {
            i = i.saturating_add(1);
            continue;
        }
        if tok != "simctl" {
            return None;
        }
        let rest = args.get(i + 1..).unwrap_or_default();
        if !xsim_simctl::simctl_command_reads_stdin(rest) {
            return None;
        }
        let mut buf = Vec::new();
        let mut handle = io::stdin().take(MAX_STDIN_BYTES);
        if handle.read_to_end(&mut buf).is_ok() {
            return Some(buf);
        }
        return None;
    }
    None
}
