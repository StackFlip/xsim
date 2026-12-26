#![forbid(unsafe_code)]
//! Binary entry point for `xsim`.

use std::collections::BTreeMap;
use std::env;
use std::io::{self, Read, Write};
use std::process;

use xsim_cli::{CliInvocation, CliOutcome, MAX_STDIN_BYTES};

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
    let outcome = run(&args, &env_vars, io::stdin());
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    if let Err(err) = stdout
        .write_all(outcome.stdout.as_bytes())
        .and_then(|()| stdout.flush())
    {
        drop(writeln!(stderr, "xsim stdout error: {err}"));
        return process::ExitCode::FAILURE;
    }
    if stderr
        .write_all(outcome.stderr.as_bytes())
        .and_then(|()| stderr.flush())
        .is_err()
    {
        return process::ExitCode::FAILURE;
    }
    process::ExitCode::from(u8::try_from(outcome.exit_code).unwrap_or(1))
}

fn run(args: &[String], env_vars: &BTreeMap<String, String>, stdin: impl Read) -> CliOutcome {
    if let [internal, action, rest @ ..] = args
        && internal == "internal"
        && action == "import-document"
    {
        let result = xsim_simctl::import_mapped_document(rest);
        return CliOutcome {
            exit_code: i32::from(result.is_err()),
            stdout: String::new(),
            stderr: result.err().map_or_else(String::new, |e| format!("{e}\n")),
        };
    }
    if let [internal, watch, udid, pid, ticks] = args
        && internal == "internal"
        && watch == "watch-boot"
    {
        return run_boot_watch(env_vars, udid, pid, ticks, stdin);
    }
    let invocation = match CliInvocation::parse(args, env_vars) {
        Ok(invocation) => invocation,
        Err(outcome) => return outcome,
    };
    if let Some(exit_code) = invocation.try_run_streaming_stdio() {
        return CliOutcome {
            exit_code,
            stdout: String::new(),
            stderr: String::new(),
        };
    }
    match read_optional_simctl_stdin(&invocation, stdin) {
        Ok(bytes) => invocation.run(bytes.as_deref()),
        Err(err) => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("simctl stdin error: {err}\n"),
        },
    }
}

fn run_boot_watch(
    env: &BTreeMap<String, String>,
    udid: &str,
    pid: &str,
    ticks: &str,
    stdin: impl Read,
) -> CliOutcome {
    let watch = || {
        let paths = xsim_core::env::XsimPaths::from_env_map(env).map_err(|e| e.to_string())?;
        let pid = pid.parse().map_err(|_| "invalid serve PID")?;
        let ticks = ticks.parse().map_err(|_| "invalid serve start time")?;
        xsim_simctl::session::watch_boot(&paths, udid, pid, ticks, stdin)
    };
    match watch() {
        Ok(()) => CliOutcome {
            exit_code: 0,
            stdout: String::new(),
            stderr: String::new(),
        },
        Err(err) => CliOutcome {
            exit_code: 1,
            stdout: String::new(),
            stderr: format!("boot watch: {err}\n"),
        },
    }
}

fn read_optional_simctl_stdin(
    invocation: &CliInvocation<'_>,
    stdin: impl Read,
) -> io::Result<Option<Vec<u8>>> {
    if !invocation.reads_simctl_stdin() {
        return Ok(None);
    }
    let mut buf = Vec::new();
    let n = stdin.take(MAX_STDIN_BYTES + 1).read_to_end(&mut buf)?;
    if n as u64 > MAX_STDIN_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input exceeds 4 MiB limit",
        ));
    }
    Ok(Some(buf))
}

#[cfg(test)]
mod tests {
    use super::{BTreeMap, MAX_STDIN_BYTES, Read, io, read_optional_simctl_stdin, run};
    use xsim_cli::{CliInvocation, EXIT_USAGE};

    #[test]
    fn pbcopy_reads_stdin_with_either_engine_prefix() -> io::Result<()> {
        let env = BTreeMap::new();
        for args in [
            ["simctl", "--engine", "podman", "pbcopy", "booted"],
            ["--engine", "docker", "simctl", "pbcopy", "booted"],
        ] {
            let args = args.map(str::to_owned);
            let invocation =
                CliInvocation::parse(&args, &env).map_err(|err| io::Error::other(err.stderr))?;
            let payload = read_optional_simctl_stdin(&invocation, b"hello".as_slice())?;
            assert_eq!(payload.as_deref(), Some(b"hello".as_slice()));
        }
        Ok(())
    }

    #[test]
    fn invalid_globals_do_not_consume_stdin() {
        for flag in ["--bogus", "--engine=invalid"] {
            let args = [flag, "simctl", "pbcopy", "booted"].map(str::to_owned);
            let mut input = io::Cursor::new(b"unread");
            let outcome = run(&args, &BTreeMap::new(), &mut input);
            assert_eq!(outcome.exit_code, EXIT_USAGE);
            assert_eq!(outcome.stdout, "");
            assert_eq!(input.position(), 0);
        }
    }

    #[test]
    fn simctl_accepts_exact_limit_and_rejects_overflow_before_dispatch() -> io::Result<()> {
        let args = ["simctl", "pbcopy", "booted"].map(str::to_owned);
        let env = BTreeMap::new();
        let invocation =
            CliInvocation::parse(&args, &env).map_err(|err| io::Error::other(err.stderr))?;
        let exact = io::repeat(0).take(MAX_STDIN_BYTES);
        let payload = read_optional_simctl_stdin(&invocation, exact)?;
        assert_eq!(payload.map(|v| v.len() as u64), Some(MAX_STDIN_BYTES));

        let mut oversized = io::repeat(0).take(MAX_STDIN_BYTES + 2);
        let outcome = run(&args, &env, &mut oversized);
        assert_eq!(oversized.limit(), 1);
        assert_eq!(outcome.exit_code, 1);
        assert_eq!(outcome.stdout, "");
        assert!(outcome.stderr.contains("exceeds 4 MiB"));
        Ok(())
    }
}
