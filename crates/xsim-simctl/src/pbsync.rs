//! `simctl pbsync`: copies the clipboard of one device, or of this computer, to another.

use xsim_runtime::clipboard::{ClipboardKind, ClipboardTool};

use crate::dev_ops::{exec_pbcopy, exec_pbpaste, with_clipboard_file};
use crate::execute::{SimctlContext, SimctlOutcome};
use crate::parse_error::wrong_usage;
use crate::{APPCTL_USAGE, EXIT_OK, EXIT_UNSUPPORTED, SimctlCommand, SimctlParseError};

/// The name of this computer instead of a device.
pub(crate) const HOST: &str = "host";
/// The types of text in iOS, the preferred one first.
const TEXT_TYPES: [&str; 4] = [
    "public.utf8-plain-text",
    "public.plain-text",
    "public.text",
    "public.url",
];
const NO_TOOL: &str = "simctl pbsync: this computer has no clipboard tool. Install wl-clipboard (Wayland), xclip or xsel";
const OLD_RUNTIME: &str = "simctl pbsync: this runtime copies only text. Update it with `xsim setup --pull --refresh-runtimes`";

pub(crate) fn parse(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut verbose = false;
    let mut places = Vec::with_capacity(2);
    for arg in args {
        match arg.as_str() {
            "-v" => verbose = true,
            // Asks to hand over large content later. We copy everything at once.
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
    if source == destination && source != HOST {
        return wrong_usage(
            "pbsync",
            "Source and destination device must not be the same",
        );
    }
    let copied = if source == HOST {
        host_tool().and_then(|tool| tool.read().map_err(|e| host_error(&e)))
    } else {
        read_device(ctx, source)
    };
    let done = copied.and_then(|(kind, bytes)| {
        if destination == HOST {
            host_tool()?
                .write(kind, &bytes)
                .map_err(|e| host_error(&e))?;
        } else {
            write_device(ctx, destination, kind, bytes)?;
        }
        Ok(kind)
    });
    match done {
        Ok(kind) => SimctlOutcome {
            stderr: if verbose {
                format!("{}\n", kind.uti())
            } else {
                String::new()
            },
            ..SimctlOutcome::ok_text(String::new())
        },
        Err(out) => out,
    }
}

/// What the clipboard of a device holds. An empty one counts as empty text.
fn read_device(
    ctx: &SimctlContext,
    device: &str,
) -> Result<(ClipboardKind, Vec<u8>), SimctlOutcome> {
    let read = with_clipboard_file(ctx, device, "pbsync", b"", |file| {
        let pictures = ClipboardKind::PICTURES.map(ClipboardKind::uti);
        let types = TEXT_TYPES.into_iter().chain(pictures).map(str::to_owned);
        ["pb-read".to_owned(), file]
            .into_iter()
            .chain(types)
            .collect()
    });
    match read {
        Ok((printed, bytes)) => {
            let kind = ClipboardKind::PICTURES
                .into_iter()
                .find(|kind| kind.uti() == printed.trim());
            Ok((kind.unwrap_or(ClipboardKind::Text), bytes))
        }
        // A runtime from before `pb-read` knows only text.
        Err(out) if out.exit_code == APPCTL_USAGE => {
            let text = exec_pbpaste(ctx, device);
            if text.exit_code == EXIT_OK {
                Ok((ClipboardKind::Text, text.stdout.into_bytes()))
            } else {
                Err(text)
            }
        }
        Err(out) => Err(out),
    }
}

fn write_device(
    ctx: &SimctlContext,
    device: &str,
    kind: ClipboardKind,
    bytes: Vec<u8>,
) -> Result<(), SimctlOutcome> {
    if kind == ClipboardKind::Text {
        let with_text = SimctlContext {
            stdin_bytes: Some(bytes),
            ..ctx.clone()
        };
        let done = exec_pbcopy(&with_text, device);
        return if done.exit_code == EXIT_OK {
            Ok(())
        } else {
            Err(done)
        };
    }
    with_clipboard_file(ctx, device, "pbsync", &bytes, |file| {
        vec!["pb-write".to_owned(), file, kind.uti().to_owned()]
    })
    .map(drop)
    .map_err(|out| {
        if out.exit_code == APPCTL_USAGE {
            SimctlOutcome::err(EXIT_UNSUPPORTED, OLD_RUNTIME)
        } else {
            out
        }
    })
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
