//! `--json-output=<file>` and `--json-fd=<fd>`: the JSON goes there and standard output stays empty.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::PathBuf;

use crate::execute::{SimctlContext, SimctlOutcome, execute_simctl};
use crate::{EXIT_OK, EXIT_UNSUPPORTED, SimctlCommand, SimctlParseError};

/// Where the JSON of a list goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonTarget {
    File(PathBuf),
    /// An open file descriptor of the caller.
    Fd(u32),
}

/// Take the two options out of `args`. The rest gets `--json`, because each of them asks for JSON.
pub(crate) fn take(
    subcommand: &'static str,
    args: &[String],
) -> Result<(Option<JsonTarget>, Vec<String>), SimctlParseError> {
    let mut target = None;
    let mut rest = Vec::with_capacity(args.len());
    for arg in args {
        let found = if let Some(path) = arg.strip_prefix("--json-output=") {
            Some(path)
                .filter(|path| !path.is_empty())
                .map(|path| JsonTarget::File(path.into()))
        } else if let Some(fd) = arg.strip_prefix("--json-fd=") {
            fd.parse().ok().map(JsonTarget::Fd)
        } else {
            rest.push(arg.clone());
            continue;
        };
        if found.is_none() || target.is_some() {
            return Err(SimctlParseError::UnknownFlag {
                subcommand,
                flag: arg.clone(),
            });
        }
        target = found;
    }
    if target.is_some() {
        rest.push("--json".to_owned());
    }
    Ok((target, rest))
}

/// Run `command` and put what it prints to `target`.
pub(crate) fn execute(
    ctx: &SimctlContext,
    command: &SimctlCommand,
    target: &JsonTarget,
    interactive: bool,
) -> SimctlOutcome {
    let mut outcome = execute_simctl(command, ctx);
    if outcome.exit_code != EXIT_OK {
        return outcome;
    }
    let json = std::mem::take(&mut outcome.stdout);
    let written = match target {
        JsonTarget::Fd(1) => {
            outcome.stdout = json;
            Ok(())
        }
        JsonTarget::Fd(2) => {
            outcome.stderr.push_str(&json);
            Ok(())
        }
        // The descriptors of a server are not the caller's.
        JsonTarget::Fd(_) if !interactive => {
            return SimctlOutcome::err(
                EXIT_UNSUPPORTED,
                "--json-fd works at the command line only",
            );
        }
        JsonTarget::Fd(fd) => write_to_fd(*fd, &json),
        JsonTarget::File(path) => fs::write(path, json),
    };
    match written {
        Ok(()) => outcome,
        Err(err) => SimctlOutcome::err(1, format!("cannot write the JSON: {err}")),
    }
}

/// Appending keeps what a shell's `3>>file` already holds.
fn write_to_fd(fd: u32, json: &str) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .append(true)
        .open(format!("/proc/self/fd/{fd}"))?;
    file.write_all(json.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;

    use super::*;

    fn taken(args: &[&str]) -> Result<(Option<JsonTarget>, Vec<String>), SimctlParseError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        take("list", &args)
    }

    #[test]
    fn the_options_ask_for_json_and_are_taken_out() {
        let (target, rest) = taken(&["devices", "--json-output=/a b/c.json"]).unwrap();
        assert_eq!(target, Some(JsonTarget::File("/a b/c.json".into())));
        assert_eq!(rest, ["devices", "--json"]);
        let (target, rest) = taken(&["--json-fd=3"]).unwrap();
        assert_eq!((target, rest.len()), (Some(JsonTarget::Fd(3)), 1));
        let (target, rest) = taken(&["devices", "-j"]).unwrap();
        assert_eq!((target, rest.len()), (None, 2));
        for wrong in [
            &["--json-output="][..],
            &["--json-fd="],
            &["--json-fd=-1"],
            &["--json-fd=one"],
            &["--json-fd=3", "--json-output=/x"],
        ] {
            assert!(taken(wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn an_open_descriptor_gets_the_text() {
        let (mut reader, writer) = io::pipe().unwrap();
        let fd = writer.as_raw_fd().try_into().unwrap();
        write_to_fd(fd, "{}\n").unwrap();
        drop(writer);
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        assert_eq!(text, "{}\n");
        assert!(write_to_fd(999_999, "").is_err());
    }
}
