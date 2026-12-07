#![forbid(unsafe_code)]
//! Apple `xcrun simctl` CLI parser and JSON schema contract (ADR-0001).

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Parsed Apple `simctl` subcommand and validated arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimctlCommand {
    /// `simctl list [devices] [--json]`
    List { devices_only: bool, json: bool },
    /// `simctl boot <device> [--fresh]`
    Boot { device: String, fresh: bool },
    /// `simctl shutdown <device>`
    Shutdown { device: String },
    /// `simctl spawn <device> <binary> [args...]`
    Spawn {
        device: String,
        binary: String,
        args: Vec<String>,
    },
    /// `simctl io <device> screenshot|recordVideo <path>`
    Io { device: String, action: IoAction },
    /// `simctl openurl <device> <url>`
    OpenUrl { device: String, url: String },
}

/// Capture action supported under `simctl io`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoAction {
    Screenshot { output_path: PathBuf },
    RecordVideo { output_path: PathBuf },
}

/// One simulator device record matching Apple `simctl list devices --json` fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceEntry {
    pub udid: String,
    pub name: String,
    pub state: String,
    pub is_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability_error: Option<String>,
}

/// Top-level JSON output of `xcrun simctl list devices --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceListJson {
    pub devices: BTreeMap<String, Vec<DeviceEntry>>,
}

/// Errors produced when parsing `simctl` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimctlParseError {
    MissingSubcommand,
    UnknownSubcommand(String),
    UnknownFlag {
        subcommand: &'static str,
        flag: String,
    },
    MissingArg {
        subcommand: &'static str,
        arg: &'static str,
    },
}

impl fmt::Display for SimctlParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSubcommand => write!(f, "missing simctl subcommand"),
            Self::UnknownSubcommand(cmd) => write!(f, "unsupported simctl subcommand: {cmd}"),
            Self::UnknownFlag { subcommand, flag } => {
                write!(f, "unknown flag {flag:?} for simctl {subcommand}")
            }
            Self::MissingArg { subcommand, arg } => {
                write!(
                    f,
                    "missing required argument <{arg}> for simctl {subcommand}"
                )
            }
        }
    }
}

impl std::error::Error for SimctlParseError {}

/// Parse argument tokens after `simctl` (`args[0]` is the subcommand name).
///
/// # Errors
/// Returns [`SimctlParseError`] for unknown subcommands, invalid flags, or missing arguments.
pub fn parse_simctl_args(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((sub, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingSubcommand);
    };
    match sub.as_str() {
        "list" => parse_list(rest),
        "boot" => parse_boot(rest),
        "shutdown" => {
            parse_single_device("shutdown", rest).map(|device| SimctlCommand::Shutdown { device })
        }
        "spawn" => parse_spawn(rest),
        "io" => parse_io(rest),
        "openurl" => parse_openurl(rest),
        _ => Err(SimctlParseError::UnknownSubcommand(sub.clone())),
    }
}

fn parse_list(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut devices_only = false;
    let mut json = false;
    for tok in args {
        match tok.as_str() {
            "devices" => devices_only = true,
            "--json" | "-j" => json = true,
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "list",
                    flag: tok.clone(),
                });
            }
        }
    }
    Ok(SimctlCommand::List { devices_only, json })
}

fn parse_boot(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut device: Option<String> = None;
    let mut fresh = false;
    for tok in args {
        if tok == "--fresh" {
            fresh = true;
        } else if tok.starts_with('-') {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "boot",
                flag: tok.clone(),
            });
        } else if device.is_none() {
            device = Some(tok.clone());
        } else {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "boot",
                flag: tok.clone(),
            });
        }
    }
    let Some(device) = device else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "boot",
            arg: "device",
        });
    };
    Ok(SimctlCommand::Boot { device, fresh })
}

fn parse_single_device(sub: &'static str, args: &[String]) -> Result<String, SimctlParseError> {
    let Some((dev, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: sub,
            arg: "device",
        });
    };
    if let Some(extra) = rest.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: sub,
            flag: extra.clone(),
        });
    }
    Ok(dev.clone())
}

fn parse_spawn(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((device, after_dev)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "spawn",
            arg: "device",
        });
    };
    let Some((binary, tail)) = after_dev.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "spawn",
            arg: "binary",
        });
    };
    Ok(SimctlCommand::Spawn {
        device: device.clone(),
        binary: binary.clone(),
        args: tail.to_vec(),
    })
}

fn parse_io(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((device, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "io",
            arg: "device",
        });
    };
    let Some((verb, tail)) = rest.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "io",
            arg: "operation",
        });
    };
    let Some((path, extra)) = tail.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "io",
            arg: "path",
        });
    };
    if let Some(flag) = extra.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "io",
            flag: flag.clone(),
        });
    }
    let output_path = PathBuf::from(path);
    let action = match verb.as_str() {
        "screenshot" => IoAction::Screenshot { output_path },
        "recordVideo" => IoAction::RecordVideo { output_path },
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "io",
                flag: verb.clone(),
            });
        }
    };
    Ok(SimctlCommand::Io {
        device: device.clone(),
        action,
    })
}

fn parse_openurl(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let Some((device, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "openurl",
            arg: "device",
        });
    };
    let Some((url, extra)) = rest.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "openurl",
            arg: "url",
        });
    };
    if let Some(flag) = extra.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "openurl",
            flag: flag.clone(),
        });
    }
    Ok(SimctlCommand::OpenUrl {
        device: device.clone(),
        url: url.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vecs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_valid_simctl_commands_and_json_schema() {
        assert_eq!(
            parse_simctl_args(&vecs(&["list", "devices", "--json"])).unwrap(),
            SimctlCommand::List {
                devices_only: true,
                json: true
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["boot", "booted", "--fresh"])).unwrap(),
            SimctlCommand::Boot {
                device: "booted".to_owned(),
                fresh: true
            }
        );
        assert_eq!(
            parse_simctl_args(&vecs(&["io", "booted", "screenshot", "/tmp/out.png"])).unwrap(),
            SimctlCommand::Io {
                device: "booted".to_owned(),
                action: IoAction::Screenshot {
                    output_path: PathBuf::from("/tmp/out.png")
                }
            }
        );
        let serialized = serde_json::to_string(&DeviceListJson::default()).unwrap();
        assert_eq!(serialized, r#"{"devices":{}}"#);
    }

    #[test]
    fn rejects_unknown_subcommands_flags_and_missing_args() {
        assert!(matches!(
            parse_simctl_args(&[]),
            Err(SimctlParseError::MissingSubcommand)
        ));
        assert!(matches!(
            parse_simctl_args(&vecs(&["invented-cmd"])),
            Err(SimctlParseError::UnknownSubcommand(_))
        ));
        assert!(matches!(
            parse_simctl_args(&vecs(&["boot", "--bogus"])),
            Err(SimctlParseError::UnknownFlag { .. })
        ));
        assert!(matches!(
            parse_simctl_args(&vecs(&["openurl", "booted"])),
            Err(SimctlParseError::MissingArg { arg: "url", .. })
        ));
    }
}
