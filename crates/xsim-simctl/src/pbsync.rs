//! `simctl pbsync`: copies the clipboard of one device, or of this computer, to another.

use xsim_runtime::clipboard::ClipboardTool;

use crate::dev_ops::{exec_pbcopy, exec_pbpaste};
use crate::execute::{SimctlContext, SimctlOutcome};
use crate::{EXIT_OK, EXIT_UNSUPPORTED, SimctlCommand, SimctlParseError};

/// The name of this computer instead of a device.
pub(crate) const HOST: &str = "host";
/// The one kind of content that we copy.
const TEXT_TYPE: &str = "public.utf8-plain-text";
const NO_TOOL: &str = "simctl pbsync: this computer has no clipboard tool. Install wl-clipboard (Wayland), xclip or xsel";

pub(crate) fn parse(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut verbose = false;
    let mut places = Vec::with_capacity(2);
    for arg in args {
        match arg.as_str() {
            "-v" => verbose = true,
            // Asks to hand over large content later. We copy text at once.
            "-p" => {}
            place if !place.starts_with('-') && !place.is_empty() && places.len() < 2 => {
                places.push(place.to_owned());
            }
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "pbsync",
                    flag: arg.clone(),
                });
            }
        }
    }
    let mut places = places.into_iter();
    let mut place = |arg| {
        places.next().ok_or(SimctlParseError::MissingArg {
            subcommand: "pbsync",
            arg,
        })
    };
    Ok(SimctlCommand::PbSync {
        source: place("source device")?,
        destination: place("destination device")?,
        verbose,
    })
}

pub(crate) fn exec(
    ctx: &SimctlContext,
    source: &str,
    destination: &str,
    verbose: bool,
) -> SimctlOutcome {
    let text = if source == HOST {
        match host_tool().and_then(|tool| tool.read_text().map_err(|e| host_error(&e))) {
            Ok(text) => text,
            Err(out) => return out,
        }
    } else {
        let read = exec_pbpaste(ctx, source);
        if read.exit_code != EXIT_OK {
            return read;
        }
        read.stdout
    };
    let mut done = if destination == HOST {
        match host_tool().and_then(|tool| tool.write_text(&text).map_err(|e| host_error(&e))) {
            Ok(()) => SimctlOutcome::ok_text(String::new()),
            Err(out) => return out,
        }
    } else {
        let with_text = SimctlContext {
            stdin_bytes: Some(text.into_bytes()),
            ..ctx.clone()
        };
        exec_pbcopy(&with_text, destination)
    };
    if verbose && done.exit_code == EXIT_OK {
        done.stderr = format!("{TEXT_TYPE}\n");
    }
    done
}

fn host_tool() -> Result<ClipboardTool, SimctlOutcome> {
    ClipboardTool::detect().ok_or_else(|| SimctlOutcome::err(EXIT_UNSUPPORTED, NO_TOOL))
}

fn host_error(err: &str) -> SimctlOutcome {
    SimctlOutcome::err(1, format!("simctl pbsync: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(args: &str) -> Result<SimctlCommand, SimctlParseError> {
        parse(
            &args
                .split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn takes_two_places_and_the_options_of_simctl() {
        for (args, verbose) in [("host booted", false), ("-v -p host booted", true)] {
            assert_eq!(
                ask(args),
                Ok(SimctlCommand::PbSync {
                    source: "host".to_owned(),
                    destination: "booted".to_owned(),
                    verbose,
                }),
                "{args}"
            );
        }
        for (args, missing) in [("", "source device"), ("-v host", "destination device")] {
            assert!(
                matches!(ask(args), Err(SimctlParseError::MissingArg { arg, .. }) if arg == missing),
                "{args}"
            );
        }
        for args in ["host booted other", "-x host booted"] {
            assert!(
                matches!(ask(args), Err(SimctlParseError::UnknownFlag { .. })),
                "{args}"
            );
        }
    }
}
