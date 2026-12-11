//! CLI parsers and data models for Wave 3 developer `simctl` subcommands.

use std::path::PathBuf;

use crate::{SimctlCommand, SimctlParseError};

/// UI system appearance passed to `simctl ui <device> appearance`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAppearance {
    Light,
    Dark,
}

impl UiAppearance {
    /// Canonical CLI representation (`"light"` or `"dark"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// UI orientation passed to `simctl ui <device> orientation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiOrientation {
    Portrait,
    PortraitUpsideDown,
    LandscapeLeft,
    LandscapeRight,
}

impl UiOrientation {
    /// Canonical CLI representation matching `xsim-appctl rotate`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Portrait => "portrait",
            Self::PortraitUpsideDown => "portrait-upside-down",
            Self::LandscapeLeft => "landscape-left",
            Self::LandscapeRight => "landscape-right",
        }
    }
}

/// Content size category passed to `simctl ui <device> content_size`.
///
/// `Increment` and `Decrement` are setter-only relative steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiContentSize {
    ExtraSmall,
    Small,
    Medium,
    Large,
    ExtraLarge,
    ExtraExtraLarge,
    ExtraExtraExtraLarge,
    AccessibilityMedium,
    AccessibilityLarge,
    AccessibilityExtraLarge,
    AccessibilityExtraExtraLarge,
    AccessibilityExtraExtraExtraLarge,
    Increment,
    Decrement,
}

impl UiContentSize {
    /// Canonical Apple `xcrun simctl ui content_size` token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExtraSmall => "extra-small",
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::ExtraLarge => "extra-large",
            Self::ExtraExtraLarge => "extra-extra-large",
            Self::ExtraExtraExtraLarge => "extra-extra-extra-large",
            Self::AccessibilityMedium => "accessibility-medium",
            Self::AccessibilityLarge => "accessibility-large",
            Self::AccessibilityExtraLarge => "accessibility-extra-large",
            Self::AccessibilityExtraExtraLarge => "accessibility-extra-extra-large",
            Self::AccessibilityExtraExtraExtraLarge => "accessibility-extra-extra-extra-large",
            Self::Increment => "increment",
            Self::Decrement => "decrement",
        }
    }

    /// Parse an Apple content-size token.
    #[must_use]
    pub fn from_token(token: &str) -> Option<Self> {
        const ALL: [UiContentSize; 14] = [
            UiContentSize::ExtraSmall,
            UiContentSize::Small,
            UiContentSize::Medium,
            UiContentSize::Large,
            UiContentSize::ExtraLarge,
            UiContentSize::ExtraExtraLarge,
            UiContentSize::ExtraExtraExtraLarge,
            UiContentSize::AccessibilityMedium,
            UiContentSize::AccessibilityLarge,
            UiContentSize::AccessibilityExtraLarge,
            UiContentSize::AccessibilityExtraExtraLarge,
            UiContentSize::AccessibilityExtraExtraExtraLarge,
            UiContentSize::Increment,
            UiContentSize::Decrement,
        ];
        ALL.into_iter().find(|c| c.as_str() == token)
    }
}

/// Sub-operation accepted by `simctl ui <device> ...`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAction {
    Appearance(Option<UiAppearance>),
    Orientation(UiOrientation),
    Shake,
    /// `content_size [<category>|increment|decrement]`; `None` queries.
    ContentSize(Option<UiContentSize>),
    /// `increase_contrast [enabled|disabled]`; `None` queries.
    IncreaseContrast(Option<bool>),
}

/// Overrides accepted by `simctl status_bar <device> override`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusBarOverrides {
    pub time: Option<String>,
    pub data_network: Option<String>,
    pub wifi_mode: Option<String>,
    pub wifi_bars: Option<u8>,
    pub cellular_mode: Option<String>,
    pub cellular_bars: Option<u8>,
    pub operator_name: Option<String>,
    pub battery_state: Option<String>,
    pub battery_level: Option<u8>,
}

/// Sub-operation accepted by `simctl status_bar <device> ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusBarAction {
    Override(StatusBarOverrides),
    Clear,
}

/// Sub-operation accepted by `simctl location <device> ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocationAction {
    Set { lat: String, lon: String },
    Clear,
    Start { waypoints: Vec<(String, String)> },
}

/// Action accepted by `simctl privacy <device> grant|revoke|reset <service> [<bundle-id>]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyAction {
    Grant,
    Revoke,
    Reset,
}

impl PrivacyAction {
    /// Canonical CLI verb (`"grant"`, `"revoke"`, or `"reset"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Grant => "grant",
            Self::Revoke => "revoke",
            Self::Reset => "reset",
        }
    }
}

/// Sub-operation accepted by `simctl log <device> stream|show ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogAction {
    Stream {
        predicate: Option<String>,
        style: Option<String>,
        timeout_secs: Option<u64>,
    },
    Show {
        predicate: Option<String>,
        last: Option<String>,
        style: Option<String>,
    },
}

pub(crate) fn parse_pbcopy(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let device = require_single_arg("pbcopy", "device", args)?;
    Ok(SimctlCommand::PbCopy { device })
}

pub(crate) fn parse_pbpaste(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let device = require_single_arg("pbpaste", "device", args)?;
    Ok(SimctlCommand::PbPaste { device })
}

pub(crate) fn parse_ui(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, rest) = take_device("ui", args)?;
    let Some((verb, tail)) = rest.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "ui",
            arg: "operation",
        });
    };
    let action = match verb.as_str() {
        "appearance" => parse_ui_appearance(tail)?,
        "orientation" => parse_ui_orientation(tail)?,
        "content_size" => parse_ui_content_size(tail)?,
        "increase_contrast" => parse_ui_increase_contrast(tail)?,
        "shake" => {
            if let Some(extra) = tail.first() {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "ui",
                    flag: extra.clone(),
                });
            }
            UiAction::Shake
        }
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "ui",
                flag: verb.clone(),
            });
        }
    };
    Ok(SimctlCommand::Ui { device, action })
}

fn parse_ui_appearance(args: &[String]) -> Result<UiAction, SimctlParseError> {
    let Some((val, tail)) = args.split_first() else {
        return Ok(UiAction::Appearance(None));
    };
    if let Some(extra) = tail.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "ui",
            flag: extra.clone(),
        });
    }
    let parsed = match val.as_str() {
        "light" => UiAppearance::Light,
        "dark" => UiAppearance::Dark,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "ui",
                flag: val.clone(),
            });
        }
    };
    Ok(UiAction::Appearance(Some(parsed)))
}

fn parse_ui_content_size(args: &[String]) -> Result<UiAction, SimctlParseError> {
    let Some((val, tail)) = args.split_first() else {
        return Ok(UiAction::ContentSize(None));
    };
    if let Some(extra) = tail.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "ui",
            flag: extra.clone(),
        });
    }
    UiContentSize::from_token(val)
        .map(|size| UiAction::ContentSize(Some(size)))
        .ok_or_else(|| SimctlParseError::UnknownFlag {
            subcommand: "ui",
            flag: val.clone(),
        })
}

fn parse_ui_increase_contrast(args: &[String]) -> Result<UiAction, SimctlParseError> {
    let Some((val, tail)) = args.split_first() else {
        return Ok(UiAction::IncreaseContrast(None));
    };
    if let Some(extra) = tail.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "ui",
            flag: extra.clone(),
        });
    }
    match val.as_str() {
        "enabled" => Ok(UiAction::IncreaseContrast(Some(true))),
        "disabled" => Ok(UiAction::IncreaseContrast(Some(false))),
        _ => Err(SimctlParseError::UnknownFlag {
            subcommand: "ui",
            flag: val.clone(),
        }),
    }
}

fn parse_ui_orientation(args: &[String]) -> Result<UiAction, SimctlParseError> {
    let Some((val, tail)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "ui",
            arg: "orientation",
        });
    };
    if let Some(extra) = tail.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "ui",
            flag: extra.clone(),
        });
    }
    let parsed = match val.as_str() {
        "portrait" => UiOrientation::Portrait,
        "portrait-upside-down" | "portraitUpsideDown" => UiOrientation::PortraitUpsideDown,
        "landscape-left" | "landscapeLeft" => UiOrientation::LandscapeLeft,
        "landscape-right" | "landscapeRight" => UiOrientation::LandscapeRight,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "ui",
                flag: val.clone(),
            });
        }
    };
    Ok(UiAction::Orientation(parsed))
}

pub(crate) fn parse_status_bar(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, rest) = take_device("status_bar", args)?;
    let Some((verb, tail)) = rest.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "status_bar",
            arg: "operation",
        });
    };
    let action = match verb.as_str() {
        "clear" => {
            if let Some(extra) = tail.first() {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "status_bar",
                    flag: extra.clone(),
                });
            }
            StatusBarAction::Clear
        }
        "override" => StatusBarAction::Override(parse_sb_overrides(tail)?),
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "status_bar",
                flag: verb.clone(),
            });
        }
    };
    Ok(SimctlCommand::StatusBar { device, action })
}

fn parse_sb_overrides(args: &[String]) -> Result<StatusBarOverrides, SimctlParseError> {
    let mut ov = StatusBarOverrides::default();
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let val = iter.next().ok_or(SimctlParseError::MissingArg {
            subcommand: "status_bar",
            arg: "override-value",
        })?;
        apply_sb_flag(&mut ov, flag, val)?;
    }
    Ok(ov)
}

fn apply_sb_flag(
    ov: &mut StatusBarOverrides,
    flag: &str,
    val: &str,
) -> Result<(), SimctlParseError> {
    match flag {
        "--time" => ov.time = Some(val.to_owned()),
        "--dataNetwork" => ov.data_network = Some(val.to_owned()),
        "--wifiMode" => ov.wifi_mode = Some(val.to_owned()),
        "--wifiBars" => ov.wifi_bars = Some(parse_bounded_u8("status_bar", flag, val, 3)?),
        "--cellularMode" => ov.cellular_mode = Some(val.to_owned()),
        "--cellularBars" => {
            ov.cellular_bars = Some(parse_bounded_u8("status_bar", flag, val, 4)?);
        }
        "--operatorName" => ov.operator_name = Some(val.to_owned()),
        "--batteryState" => ov.battery_state = Some(val.to_owned()),
        "--batteryLevel" => {
            ov.battery_level = Some(parse_bounded_u8("status_bar", flag, val, 100)?);
        }
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "status_bar",
                flag: flag.to_owned(),
            });
        }
    }
    Ok(())
}

fn parse_bounded_u8(
    subcommand: &'static str,
    flag: &str,
    raw: &str,
    max_val: u8,
) -> Result<u8, SimctlParseError> {
    match raw.parse::<u8>() {
        Ok(v) if v <= max_val => Ok(v),
        _ => Err(SimctlParseError::UnknownFlag {
            subcommand,
            flag: format!("{flag}={raw}"),
        }),
    }
}

pub(crate) fn parse_location(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, rest) = take_device("location", args)?;
    let Some((verb, tail)) = rest.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "location",
            arg: "operation",
        });
    };
    let action = match verb.as_str() {
        "clear" => {
            if let Some(extra) = tail.first() {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "location",
                    flag: extra.clone(),
                });
            }
            LocationAction::Clear
        }
        "set" => parse_location_set(tail)?,
        "start" => parse_location_start(tail)?,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "location",
                flag: verb.clone(),
            });
        }
    };
    Ok(SimctlCommand::Location { device, action })
}

fn parse_location_set(args: &[String]) -> Result<LocationAction, SimctlParseError> {
    let Some((first, tail)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "location",
            arg: "lat,lon",
        });
    };
    if let Some((lat, lon)) = split_coord_pair(first)
        && tail.is_empty()
    {
        return Ok(LocationAction::Set { lat, lon });
    }
    if tail.len() == 1
        && let Some(second) = tail.first()
        && valid_coord_num(first)
        && valid_coord_num(second)
    {
        return Ok(LocationAction::Set {
            lat: first.clone(),
            lon: second.clone(),
        });
    }
    Err(SimctlParseError::UnknownFlag {
        subcommand: "location",
        flag: first.clone(),
    })
}

fn parse_location_start(args: &[String]) -> Result<LocationAction, SimctlParseError> {
    let mut waypoints = Vec::new();
    let mut iter = args.iter();
    while let Some(tok) = iter.next() {
        if tok == "--rate" || tok == "--speed" || tok == "--interval" {
            let _val = iter.next().ok_or(SimctlParseError::MissingArg {
                subcommand: "location",
                arg: "option-value",
            })?;
            continue;
        }
        let Some((lat, lon)) = split_coord_pair(tok) else {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "location",
                flag: tok.clone(),
            });
        };
        waypoints.push((lat, lon));
    }
    if waypoints.is_empty() {
        return Err(SimctlParseError::MissingArg {
            subcommand: "location",
            arg: "waypoints",
        });
    }
    Ok(LocationAction::Start { waypoints })
}

fn split_coord_pair(raw: &str) -> Option<(String, String)> {
    let (a, b) = raw.split_once(',')?;
    let lat = a.trim();
    let lon = b.trim();
    if valid_coord_num(lat) && valid_coord_num(lon) {
        Some((lat.to_owned(), lon.to_owned()))
    } else {
        None
    }
}

fn valid_coord_num(raw: &str) -> bool {
    raw.parse::<f64>().is_ok_and(f64::is_finite)
}

pub(crate) fn parse_push(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, rest) = take_device("push", args)?;
    let Some((bundle_id, rest2)) = rest.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "push",
            arg: "bundle-id",
        });
    };
    let Some((payload, tail)) = rest2.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "push",
            arg: "json-file",
        });
    };
    if let Some(extra) = tail.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand: "push",
            flag: extra.clone(),
        });
    }
    Ok(SimctlCommand::Push {
        device,
        bundle_id: bundle_id.clone(),
        payload_path: PathBuf::from(payload),
    })
}

pub(crate) fn parse_privacy(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, rest) = take_device("privacy", args)?;
    let Some((verb, rest2)) = rest.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "privacy",
            arg: "action",
        });
    };
    let action = match verb.as_str() {
        "grant" => PrivacyAction::Grant,
        "revoke" => PrivacyAction::Revoke,
        "reset" => PrivacyAction::Reset,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "privacy",
                flag: verb.clone(),
            });
        }
    };
    let Some((service, tail)) = rest2.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "privacy",
            arg: "service",
        });
    };
    let bundle_id = if let Some((bid, rest3)) = tail.split_first() {
        if let Some(extra) = rest3.first() {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "privacy",
                flag: extra.clone(),
            });
        }
        Some(bid.clone())
    } else {
        if action != PrivacyAction::Reset {
            return Err(SimctlParseError::MissingArg {
                subcommand: "privacy",
                arg: "bundle-id",
            });
        }
        None
    };
    Ok(SimctlCommand::Privacy {
        device,
        action,
        service: service.clone(),
        bundle_id,
    })
}

pub(crate) fn parse_addmedia(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, rest) = take_device("addmedia", args)?;
    if rest.is_empty() {
        return Err(SimctlParseError::MissingArg {
            subcommand: "addmedia",
            arg: "media-path",
        });
    }
    Ok(SimctlCommand::AddMedia {
        device,
        paths: rest.iter().map(PathBuf::from).collect(),
    })
}

pub(crate) fn parse_log(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, rest) = take_device("log", args)?;
    let Some((verb, tail)) = rest.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "log",
            arg: "stream|show",
        });
    };
    let action = match verb.as_str() {
        "stream" => parse_log_stream(tail)?,
        "show" => parse_log_show(tail)?,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "log",
                flag: verb.clone(),
            });
        }
    };
    Ok(SimctlCommand::Log { device, action })
}

fn parse_log_stream(args: &[String]) -> Result<LogAction, SimctlParseError> {
    let mut predicate = None;
    let mut style = None;
    let mut timeout_secs = None;
    let mut iter = args.iter();
    while let Some(tok) = iter.next() {
        match tok.as_str() {
            "--predicate" => predicate = Some(next_log_val(&mut iter, "predicate")?),
            "--style" => style = Some(next_log_val(&mut iter, "style")?),
            "--timeout" => {
                let raw = next_log_val(&mut iter, "timeout")?;
                let parsed = raw
                    .trim_end_matches('s')
                    .parse::<u64>()
                    .ok()
                    .filter(|&v| v > 0)
                    .ok_or_else(|| SimctlParseError::UnknownFlag {
                        subcommand: "log",
                        flag: format!("--timeout={raw}"),
                    })?;
                timeout_secs = Some(parsed);
            }
            "--debug" | "--info" => {}
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "log",
                    flag: tok.clone(),
                });
            }
        }
    }
    Ok(LogAction::Stream {
        predicate,
        style,
        timeout_secs,
    })
}

fn parse_log_show(args: &[String]) -> Result<LogAction, SimctlParseError> {
    let mut predicate = None;
    let mut last = None;
    let mut style = None;
    let mut iter = args.iter();
    while let Some(tok) = iter.next() {
        match tok.as_str() {
            "--predicate" => predicate = Some(next_log_val(&mut iter, "predicate")?),
            "--last" => last = Some(next_log_val(&mut iter, "last")?),
            "--style" => style = Some(next_log_val(&mut iter, "style")?),
            "--debug" | "--info" => {}
            _ => {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "log",
                    flag: tok.clone(),
                });
            }
        }
    }
    Ok(LogAction::Show {
        predicate,
        last,
        style,
    })
}

fn next_log_val(
    iter: &mut std::slice::Iter<'_, String>,
    arg: &'static str,
) -> Result<String, SimctlParseError> {
    iter.next().cloned().ok_or(SimctlParseError::MissingArg {
        subcommand: "log",
        arg,
    })
}

fn take_device<'a>(
    subcommand: &'static str,
    args: &'a [String],
) -> Result<(String, &'a [String]), SimctlParseError> {
    let Some((dev, rest)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand,
            arg: "device",
        });
    };
    if dev.starts_with('-') {
        return Err(SimctlParseError::UnknownFlag {
            subcommand,
            flag: dev.clone(),
        });
    }
    Ok((dev.clone(), rest))
}

fn require_single_arg(
    subcommand: &'static str,
    arg: &'static str,
    args: &[String],
) -> Result<String, SimctlParseError> {
    let Some((first, tail)) = args.split_first() else {
        return Err(SimctlParseError::MissingArg { subcommand, arg });
    };
    if first.starts_with('-') {
        return Err(SimctlParseError::UnknownFlag {
            subcommand,
            flag: first.clone(),
        });
    }
    if let Some(extra) = tail.first() {
        return Err(SimctlParseError::UnknownFlag {
            subcommand,
            flag: extra.clone(),
        });
    }
    Ok(first.clone())
}
