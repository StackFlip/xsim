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
    /// A word that an option doesn't take. Apple's tool names both before its help.
    WrongWord {
        subcommand: &'static str,
        option: String,
        value: String,
    },
    /// Wrong usage for which Apple's tool prints a reason of its own before the help.
    Refused {
        subcommand: &'static str,
        reason: String,
    },
    /// A value that the simulator doesn't take, which counts as success on a Mac.
    IgnoredValue,
    /// A valid option of Apple's tool that xsim doesn't have.
    Unsupported(&'static str),
}

impl fmt::Display for SimctlParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSubcommand => write!(f, "missing simctl subcommand"),
            Self::UnknownSubcommand(cmd) => write!(f, "Unrecognized subcommand: {cmd}"),
            Self::UnknownFlag {
                subcommand: "list" | "location" | "runtime" | "runtime list" | "status_bar",
                flag,
            } if flag.starts_with("--") => write!(f, "simctl: unrecognized option `{flag}'"),
            Self::UnknownFlag { subcommand, flag } => {
                write!(f, "unknown argument {flag:?} for simctl {subcommand}")
            }
            Self::UnknownAction { action, .. } => write!(f, "Unknown command '{action}'"),
            Self::MissingArg { subcommand, arg } => {
                // Some callers name one word, others a whole piece of the usage line.
                let (open, close) = if arg.contains('<') {
                    ("", "")
                } else {
                    ("<", ">")
                };
                write!(
                    f,
                    "missing required argument {open}{arg}{close} for simctl {subcommand}"
                )
            }
            Self::NoSuchDevice { subcommand, name } => {
                f.write_str(&invalid_device(subcommand, name))
            }
            Self::MissingDevice => write!(f, "Missing device"),
            Self::MissingSet(path) => write!(f, "Provided set path does not exist: {path}"),
            Self::OutOfRange(message) | Self::WrongValue(message) => f.write_str(message),
            Self::WrongWord { option, value, .. } => write!(f, "Invalid {option}: {value}"),
            Self::Refused { reason, .. } => f.write_str(reason),
            Self::IgnoredValue => f.write_str("Invalid argument"),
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
            | Self::WrongWord { subcommand, .. }
            | Self::Refused { subcommand, .. }
            | Self::MissingArg { subcommand, .. } => wrong_usage(subcommand, &self.to_string()),
            Self::NoSuchDevice { .. } | Self::MissingDevice => {
                SimctlOutcome::err(EXIT_INVALID_DEVICE, self.to_string())
            }
            Self::OutOfRange(message) => NsError::posix(22).request(
                "Simulator device failed to complete the requested operation.",
                message,
                "Invalid argument",
            ),
            Self::IgnoredValue => SimctlOutcome::err(0, self.to_string()),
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
    fn the_reason_before_the_help_is_the_one_of_apples_tool() {
        let unknown = "simctl: unrecognized option `--frobnicate'";
        for (args, reason) in [
            (&["list", "--frobnicate"][..], unknown),
            (&["runtime", "list", "--frobnicate"], unknown),
            (
                &["status_bar", "x", "override", "--frobnicate", "1"],
                unknown,
            ),
            (
                &["location", "x", "start", "--frobnicate=1", "1,1", "2,2"],
                "simctl: unrecognized option `--frobnicate=1'",
            ),
            (
                &["status_bar", "x", "override", "--time"],
                "simctl: option `--time' requires an argument",
            ),
            (
                &["privacy", "x", "grant", "photos"],
                "Bundle identifier is required for grant actions",
            ),
            (
                &["privacy", "x", "revoke", "photos"],
                "Bundle identifier is required for revoke actions",
            ),
            (
                &["privacy", "x", "frobnicate", "photos", "app"],
                "Unknown action 'frobnicate'",
            ),
            (
                &["keychain", "x", "add-cert"],
                "Path to certificate is required",
            ),
            (
                &["io", "x", "screenshot", "--type=frobnicate", "a.png"],
                "Invalid file type: frobnicate. Supported types: PNG, BMP, TIFF, JPEG",
            ),
        ] {
            let outcome = refused(args);
            assert_eq!(outcome.exit_code, 117, "{args:?}");
            assert_eq!(outcome.stderr.lines().next(), Some(reason), "{args:?}");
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
    fn a_wrong_word_is_named_with_its_option() {
        for (option, word) in [
            ("dataNetwork", "frobnicate"),
            ("wifiMode", "Active"),
            ("cellularMode", ""),
            ("batteryState", "full"),
        ] {
            let flag = format!("--{option}");
            let outcome = refused(&["status_bar", "x", "override", &flag, word]);
            assert_eq!(outcome.exit_code, 117, "{option}");
            let first = outcome.stderr.lines().next();
            assert_eq!(first, Some(format!("Invalid {option}: {word}").as_str()));
        }
    }

    #[test]
    fn wrong_values_have_the_exit_codes_of_a_mac() {
        for (args, code, message) in [
            (
                &["ui", "x", "content_size", "huge"][..],
                0,
                "Invalid argument\n",
            ),
            (
                &["ui", "x", "increase_contrast", "yes"],
                0,
                "Invalid argument\n",
            ),
            (
                &["location", "x", "start", "1,1", "home"],
                1,
                "Invalid latitude,longitude pair: home\n",
            ),
            (
                &["location", "x", "start", "--speed=x", "1,1", "2,2"],
                1,
                "Invalid speed value: x\n",
            ),
        ] {
            let outcome = refused(args);
            assert_eq!(outcome.exit_code, code, "{args:?}");
            assert_eq!(outcome.stderr, message, "{args:?}");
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
