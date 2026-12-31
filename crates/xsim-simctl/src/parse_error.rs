//! What `simctl` answers when it doesn't understand its arguments: exit codes and streams of Apple's tool.

use std::fmt;

use crate::command_table::{command_help, render_simctl_help};
use crate::execute::SimctlOutcome;
use crate::ns_error::NsError;
use crate::{EXIT_INVALID_DEVICE, EXIT_USAGE};

/// Parse failure for a `simctl` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimctlParseError {
    MissingSubcommand,
    /// Also an unknown option before the subcommand, and `--help`.
    UnknownSubcommand(String),
    UnknownFlag {
        subcommand: &'static str,
        flag: String,
    },
    /// An action that a command such as `keychain` doesn't have.
    UnknownAction {
        subcommand: &'static str,
        action: String,
    },
    MissingArg {
        subcommand: &'static str,
        arg: &'static str,
    },
    /// An option where the device belongs. Apple takes it for the name of one.
    NoSuchDevice {
        subcommand: &'static str,
        name: String,
    },
    /// `bootstatus` alone counts as a wrong device, not as wrong usage.
    MissingDevice,
    /// `--set` with a folder that isn't there.
    MissingSet(String),
    /// A number outside of its range. The simulator refuses it on a Mac.
    OutOfRange(String),
    /// A value that the tool itself refuses, with exit code 1 and only this message.
    WrongValue(String),
    /// A valid option of Apple's tool that xsim doesn't have.
    Unsupported(&'static str),
}

impl fmt::Display for SimctlParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSubcommand => write!(f, "missing simctl subcommand"),
            Self::UnknownSubcommand(cmd) => write!(f, "Unrecognized subcommand: {cmd}"),
            Self::UnknownFlag { subcommand, flag } => {
                write!(f, "unknown argument {flag:?} for simctl {subcommand}")
            }
            Self::UnknownAction { action, .. } => write!(f, "Unknown command '{action}'"),
            Self::MissingArg { subcommand, arg } => {
                write!(
                    f,
                    "missing required argument <{arg}> for simctl {subcommand}"
                )
            }
            Self::NoSuchDevice { subcommand, name } => {
                f.write_str(&invalid_device(subcommand, name))
            }
            Self::MissingDevice => write!(f, "Missing device"),
            Self::MissingSet(path) => write!(f, "Provided set path does not exist: {path}"),
            Self::OutOfRange(message) | Self::WrongValue(message) => f.write_str(message),
            Self::Unsupported(option) => write!(f, "{option} is not supported"),
        }
    }
}

impl std::error::Error for SimctlParseError {}

impl SimctlParseError {
    /// The outcome of the whole invocation.
    #[must_use]
    pub fn outcome(&self) -> SimctlOutcome {
        match self {
            Self::MissingSubcommand => general_usage(String::new()),
            Self::UnknownSubcommand(cmd) if cmd.starts_with('-') => general_usage(String::new()),
            Self::UnknownSubcommand(_) => general_usage(format!("{self}\n")),
            // Apple's `diagnose` explains itself and doesn't name the option.
            Self::UnknownFlag {
                subcommand: "diagnose",
                ..
            } => SimctlOutcome::err(EXIT_USAGE, command_help("diagnose").unwrap_or_default()),
            Self::UnknownFlag { subcommand, .. }
            | Self::UnknownAction { subcommand, .. }
            | Self::MissingArg { subcommand, .. } => wrong_usage(subcommand, &self.to_string()),
            Self::NoSuchDevice { .. } | Self::MissingDevice => {
                SimctlOutcome::err(EXIT_INVALID_DEVICE, self.to_string())
            }
            Self::OutOfRange(message) => NsError::posix(22).request(
                "Simulator device failed to complete the requested operation.",
                message,
                "Invalid argument",
            ),
            Self::MissingSet(_) | Self::Unsupported(_) | Self::WrongValue(_) => {
                SimctlOutcome::err(1, self.to_string())
            }
        }
    }
}

/// The message about a device that isn't there. `boot` also takes pairs, and says so.
pub(crate) fn invalid_device(subcommand: &str, name: &str) -> String {
    let what = if subcommand == "boot" {
        "device or device pair"
    } else {
        "device"
    };
    format!("Invalid {what}: {name}")
}

/// The reason and the help of the command, both on standard error.
pub(crate) fn wrong_usage(subcommand: &str, reason: &str) -> SimctlOutcome {
    let verb = subcommand.split(' ').next().unwrap_or(subcommand);
    let help = if verb == "help" {
        "Usage: simctl help <subcommand>\n".to_owned()
    } else {
        command_help(verb).unwrap_or_default()
    };
    SimctlOutcome::err(EXIT_USAGE, format!("{reason}\n{help}"))
}

/// The list of commands goes to standard output, although the call failed.
fn general_usage(stderr: String) -> SimctlOutcome {
    SimctlOutcome {
        exit_code: 1,
        stderr,
        ..SimctlOutcome::ok_text(render_simctl_help())
    }
}

#[cfg(test)]
mod tests {
    use crate::execute::SimctlOutcome;
    use crate::parse_simctl_args;

    fn refused(args: &[&str]) -> SimctlOutcome {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        parse_simctl_args(&args).unwrap_err().outcome()
    }

    #[test]
    fn an_unknown_action_is_named_before_the_help() {
        let outcome = refused(&["keychain", "booted", "frobnicate"]);
        assert_eq!(outcome.exit_code, crate::EXIT_USAGE);
        let lines: Vec<_> = outcome.stderr.lines().collect();
        assert_eq!(lines.first(), Some(&"Unknown command 'frobnicate'"));
        assert!(outcome.stderr.contains("Usage: simctl keychain"));
    }

    #[test]
    fn wrong_usage_prints_the_help_of_the_command_on_standard_error() {
        for args in [
            &["boot"][..],
            &["clone"],
            &["erase"],
            &["launch", "booted"],
            &["list", "--frobnicate"],
            &["diagnose", "--frobnicate"],
            &["io", "booted"],
            &["io", "booted", "frobnicate"],
            &["ui", "booted"],
            &["pbcopy"],
            &["runtime"],
            &["template", "capture"],
        ] {
            let outcome = refused(args);
            assert_eq!(outcome.exit_code, 117, "{args:?}");
            assert_eq!(outcome.stdout, "", "{args:?}");
            let usage = format!("Usage: simctl {} ", args[0]);
            assert!(
                outcome.stderr.contains(&usage),
                "{args:?}: {}",
                outcome.stderr
            );
        }
    }

    #[test]
    fn an_option_in_the_place_of_the_device_is_an_invalid_device() {
        for (args, message) in [
            (
                &["launch", "--frobnicate", "x", "app"][..],
                "Invalid device: --frobnicate\n",
            ),
            (
                &["launch", "--stdout", "/f", "x", "app"],
                "Invalid device: --stdout\n",
            ),
            (
                &["boot", "--arch=arm64", "x"],
                "Invalid device or device pair: --arch=arm64\n",
            ),
            (
                &["shutdown", "--frobnicate"],
                "Invalid device: --frobnicate\n",
            ),
            (
                &["spawn", "--frobnicate", "x", "ls"],
                "Invalid device: --frobnicate\n",
            ),
            (&["bootstatus"], "Missing device\n"),
        ] {
            let outcome = refused(args);
            assert_eq!(outcome.exit_code, 148, "{args:?}");
            assert_eq!(outcome.stderr, message, "{args:?}");
            assert_eq!(outcome.stdout, "", "{args:?}");
        }
    }

    #[test]
    fn a_number_out_of_range_fails_as_in_the_simulator() {
        let outcome = refused(&["status_bar", "x", "override", "--batteryLevel", "101"]);
        assert_eq!(outcome.exit_code, 22);
        assert!(
            outcome
                .stderr
                .contains("Invalid value for battery level: expected 0-100"),
            "{}",
            outcome.stderr
        );
        assert_eq!(
            refused(&["status_bar", "x", "override", "--batteryLevel", "x"]).exit_code,
            117
        );
    }

    #[test]
    fn without_a_known_subcommand_the_general_help_goes_to_standard_output() {
        for (args, stderr) in [
            (&[][..], ""),
            (&["--help"], ""),
            (&["--frobnicate"], ""),
            (&["frobnicate"], "Unrecognized subcommand: frobnicate\n"),
        ] {
            let outcome = refused(args);
            assert_eq!(outcome.exit_code, 1, "{args:?}");
            assert!(outcome.stdout.starts_with("usage: simctl "), "{args:?}");
            assert_eq!(outcome.stderr, stderr, "{args:?}");
        }
    }
}
