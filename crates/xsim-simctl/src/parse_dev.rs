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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiKeyboardMode {
    Get,
    Show,
    Hide,
    Toggle,
}

impl UiKeyboardMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Show => "show",
            Self::Hide => "hide",
            Self::Toggle => "toggle",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BiometricType {
    Auto,
    Face,
    Touch,
}

impl BiometricType {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Face => "face",
            Self::Touch => "touch",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BiometricOp {
    Enroll,
    Unenroll,
    Status,
    Match,
    NonMatch,
}

impl BiometricOp {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Enroll => "enroll",
            Self::Unenroll => "unenroll",
            Self::Status => "status",
            Self::Match => "match",
            Self::NonMatch => "nonmatch",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BiometricAction {
    pub op: BiometricOp,
    pub kind: BiometricType,
    pub json: bool,
}

/// Sub-operation accepted by simctl ui.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    /// Validated JSON for the serve-sim input endpoint.
    Input(serde_json::Value),
    Keyboard(UiKeyboardMode),
    Locale(Option<String>),
    MemoryWarning,
    Appearance(Option<UiAppearance>),
    Orientation(UiOrientation),
    Shake,
    /// `content_size [<category>|increment|decrement]`; `None` queries.
    ContentSize(Option<UiContentSize>),
    /// `increase_contrast [enabled|disabled]`; `None` queries.
    IncreaseContrast(Option<bool>),
}

/// Overrides accepted by `simctl status_bar <device> override`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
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
    /// Print the overrides.
    List,
    Override(StatusBarOverrides),
    Clear,
}

/// Sub-operation accepted by `simctl location <device> ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocationAction {
    Set {
        lat: String,
        lon: String,
    },
    Clear,
    /// Print the names of the routes.
    List,
    /// Start the route with this name.
    Run(String),
    Start {
        waypoints: Vec<(String, String)>,
        interval_secs: Option<String>,
        speed_mps: Option<String>,
        distance_m: Option<String>,
    },
    /// `start ... -`: a `Start` whose waypoints are on standard input, one per line.
    StartFromStdin {
        interval_secs: Option<String>,
        speed_mps: Option<String>,
        distance_m: Option<String>,
    },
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

/// `-v` asks for more messages. There are none.
fn without_verbose(args: &[String]) -> &[String] {
    match args {
        [first, rest @ ..] if first == "-v" => rest,
        _ => args,
    }
}

pub(crate) fn parse_pbcopy(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let device = require_single_arg("pbcopy", "device", without_verbose(args))?;
    Ok(SimctlCommand::PbCopy { device })
}

pub(crate) fn parse_pbpaste(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let device = require_single_arg("pbpaste", "device", without_verbose(args))?;
    Ok(SimctlCommand::PbPaste { device })
}

pub(crate) fn parse_biometric(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, rest) = take_device("biometric", args)?;
    let mut iter = rest.iter();
    let missing = |arg| SimctlParseError::MissingArg {
        subcommand: "biometric",
        arg,
    };
    let invalid = |flag: &String| SimctlParseError::UnknownFlag {
        subcommand: "biometric",
        flag: flag.clone(),
    };
    let token = iter.next().ok_or_else(|| missing("operation"))?;
    let op = [
        BiometricOp::Enroll,
        BiometricOp::Unenroll,
        BiometricOp::Status,
        BiometricOp::Match,
        BiometricOp::NonMatch,
    ]
    .into_iter()
    .find(|op| op.as_str() == token)
    .ok_or_else(|| invalid(token))?;
    let mut kind = None;
    let mut json = false;
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "-j" | "--json" if !json => json = true,
            "--type" if kind.is_none() => {
                let value = iter.next().ok_or_else(|| missing("type"))?;
                kind = Some(match value.as_str() {
                    "auto" => BiometricType::Auto,
                    "face" => BiometricType::Face,
                    "touch" => BiometricType::Touch,
                    _ => return Err(invalid(value)),
                });
            }
            _ => return Err(invalid(flag)),
        }
    }
    let action = BiometricAction {
        op,
        kind: kind.unwrap_or(BiometricType::Auto),
        json,
    };
    Ok(SimctlCommand::Biometric { device, action })
}

pub(crate) fn valid_locale(id: &str) -> bool {
    !id.starts_with("--")
        && (2..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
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
        "button" | "gesture" | "text" => parse_input(verb, tail)?,
        "appearance" => parse_ui_appearance(tail)?,
        "orientation" => parse_ui_orientation(tail)?,
        "content_size" => parse_ui_content_size(tail)?,
        "increase_contrast" => parse_ui_increase_contrast(tail)?,
        "keyboard" if tail.len() <= 1 => {
            UiAction::Keyboard(match tail.first().map(String::as_str) {
                None | Some("get") => UiKeyboardMode::Get,
                Some("show") => UiKeyboardMode::Show,
                Some("hide") => UiKeyboardMode::Hide,
                Some("toggle") => UiKeyboardMode::Toggle,
                Some(bad) => {
                    return Err(SimctlParseError::UnknownFlag {
                        subcommand: "ui",
                        flag: bad.to_owned(),
                    });
                }
            })
        }
        "locale" if tail.len() <= 1 && tail.first().is_none_or(|s| valid_locale(s)) => {
            UiAction::Locale(tail.first().cloned())
        }
        "memory_warning" if tail.is_empty() => UiAction::MemoryWarning,
        "shake" if tail.is_empty() => UiAction::Shake,
        _ => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "ui",
                flag: verb.clone(),
            });
        }
    };
    Ok(SimctlCommand::Ui { device, action })
}

fn invalid_ui(value: &str) -> SimctlParseError {
    SimctlParseError::UnknownFlag {
        subcommand: "ui",
        flag: value.to_owned(),
    }
}

fn parse_input(verb: &str, tail: &[String]) -> Result<UiAction, SimctlParseError> {
    use serde_json::json;
    let Some((value, options)) = tail.split_first() else {
        return Err(SimctlParseError::MissingArg {
            subcommand: "ui",
            arg: "input",
        });
    };
    let payload = match verb {
        "button"
            if matches!(
                value.as_str(),
                "home" | "lock" | "volume-up" | "volume-down" | "ringer"
            ) =>
        {
            match options {
                [] => json!({"type":"button","button":value}),
                [flag, ms] if flag == "--hold-ms" => {
                    let ms = ms.parse::<u64>().map_err(|_| invalid_ui(ms))?;
                    json!({"type":"button","button":value,"hold_ms":ms})
                }
                _ => return Err(invalid_ui(&options.join(" "))),
            }
        }
        "text" if !value.is_empty() => {
            let mode = match options {
                [] => "auto",
                [flag, mode]
                    if flag == "--mode" && matches!(mode.as_str(), "auto" | "hid" | "paste") =>
                {
                    mode
                }
                _ => return Err(invalid_ui("--mode")),
            };
            json!({"type":"text","text":value,"mode":mode})
        }
        "gesture" if value == "swipe" => parse_swipe(options)?,
        "gesture"
            if options.is_empty()
                && matches!(
                    value.as_str(),
                    "home" | "app-switcher" | "control-center" | "notification-center" | "back"
                ) =>
        {
            json!({"type":"gesture","gesture":value})
        }
        _ => return Err(invalid_ui(value)),
    };
    Ok(UiAction::Input(payload))
}

fn parse_swipe(options: &[String]) -> Result<serde_json::Value, SimctlParseError> {
    let mut args = options.iter();
    let (mut from, mut to, mut duration, mut hold) = (None, None, None, None);
    let mut normalized = false;
    while let Some(flag) = args.next() {
        if flag == "--normalized" && !normalized {
            normalized = true;
            continue;
        }
        let val = args.next().ok_or_else(|| invalid_ui(flag))?;
        let ms = || val.parse::<u64>().map_err(|_| invalid_ui(val));
        match flag.as_str() {
            "--from" if from.is_none() => from = Some(val),
            "--to" if to.is_none() => to = Some(val),
            "--duration-ms" if duration.is_none() => duration = Some(ms()?),
            "--hold-ms" if hold.is_none() => hold = Some(ms()?),
            _ => return Err(invalid_ui(flag)),
        }
    }
    let pair = |raw: Option<&String>, arg| {
        let val = raw.ok_or(SimctlParseError::MissingArg {
            subcommand: "ui",
            arg,
        })?;
        let (x, y) = val.split_once(',').ok_or_else(|| invalid_ui(val))?;
        let num = |s: &str| {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n >= 0.0 && (!normalized || *n <= 1.0))
                .ok_or_else(|| invalid_ui(val))
        };
        Ok::<_, SimctlParseError>((num(x)?, num(y)?))
    };
    let (x, y) = pair(from, "--from")?;
    let (end_x, end_y) = pair(to, "--to")?;
    Ok(
        serde_json::json!({"type":"swipe","from_x":x,"from_y":y,"to_x":end_x,"to_y":end_y,
        "duration_ms":duration,"hold_ms":hold,"normalized":normalized}),
    )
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
            // Apple's spelling.
            return Err(SimctlParseError::WrongValue(format!(
                "Unknown apperance: {val}"
            )));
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
        .ok_or(SimctlParseError::IgnoredValue)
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
        _ => Err(SimctlParseError::IgnoredValue),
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
        "clear" | "list" => {
            if let Some(extra) = tail.first() {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "status_bar",
                    flag: extra.clone(),
                });
            }
            if verb == "list" {
                StatusBarAction::List
            } else {
                StatusBarAction::Clear
            }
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
    if args.is_empty() {
        return Err(SimctlParseError::MissingArg {
            subcommand: "status_bar",
            arg: "override",
        });
    }
    let mut iter = args.iter();
    while let Some(tok) = iter.next() {
        let (flag, joined) = match tok.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (tok.as_str(), None),
        };
        let val = joined
            .or_else(|| iter.next().map(String::as_str))
            .ok_or_else(|| SimctlParseError::Refused {
                subcommand: "status_bar",
                reason: format!("simctl: option `{flag}' requires an argument"),
            })?;
        apply_sb_flag(&mut ov, flag, val)?;
    }
    Ok(ov)
}

const DATA_NETWORKS: [&str; 11] = [
    "hide", "wifi", "3g", "4g", "lte", "lte-a", "lte+", "5g", "5g+", "5g-uwb", "5g-uc",
];
const WIFI_MODES: [&str; 3] = ["searching", "failed", "active"];
const CELLULAR_MODES: [&str; 4] = ["notSupported", "searching", "failed", "active"];
const BATTERY_STATES: [&str; 3] = ["charging", "charged", "discharging"];

/// The value of a status bar option that takes certain words only.
fn one_of(flag: &str, value: &str, words: &[&str]) -> Result<String, SimctlParseError> {
    if words.contains(&value) {
        return Ok(value.to_owned());
    }
    Err(SimctlParseError::WrongWord {
        subcommand: "status_bar",
        option: flag.trim_start_matches('-').to_owned(),
        value: value.to_owned(),
    })
}

fn apply_sb_flag(
    ov: &mut StatusBarOverrides,
    flag: &str,
    val: &str,
) -> Result<(), SimctlParseError> {
    match flag {
        "--time" => ov.time = Some(val.to_owned()),
        "--dataNetwork" => ov.data_network = Some(one_of(flag, val, &DATA_NETWORKS)?),
        "--wifiMode" => ov.wifi_mode = Some(one_of(flag, val, &WIFI_MODES)?),
        // Apple's spelling.
        "--wifiBars" => ov.wifi_bars = Some(parse_bounded_u8(flag, "wiFiBars", val, 3)?),
        "--cellularMode" => ov.cellular_mode = Some(one_of(flag, val, &CELLULAR_MODES)?),
        "--cellularBars" => {
            ov.cellular_bars = Some(parse_bounded_u8(flag, "cellular bars", val, 4)?);
        }
        "--operatorName" => ov.operator_name = Some(val.to_owned()),
        "--batteryState" => ov.battery_state = Some(one_of(flag, val, &BATTERY_STATES)?),
        "--batteryLevel" => {
            ov.battery_level = Some(parse_bounded_u8(flag, "battery level", val, 100)?);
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

fn parse_bounded_u8(flag: &str, what: &str, raw: &str, max: u8) -> Result<u8, SimctlParseError> {
    let number = raw
        .parse::<i64>()
        .map_err(|_| SimctlParseError::WrongWord {
            subcommand: "status_bar",
            option: flag.trim_start_matches('-').to_owned(),
            value: raw.to_owned(),
        })?;
    u8::try_from(number)
        .ok()
        .filter(|number| *number <= max)
        .ok_or_else(|| {
            SimctlParseError::OutOfRange(format!("Invalid value for {what}: expected 0-{max}"))
        })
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
        "clear" | "list" => {
            if let Some(extra) = tail.first() {
                return Err(SimctlParseError::UnknownFlag {
                    subcommand: "location",
                    flag: extra.clone(),
                });
            }
            if verb == "list" {
                LocationAction::List
            } else {
                LocationAction::Clear
            }
        }
        "run" => LocationAction::Run(require_single_arg("location", "scenario", tail)?),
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
    Err(SimctlParseError::WrongValue(format!(
        "Invalid latitude,longitude pair: {}",
        args.join(" ")
    )))
}

fn parse_location_start(args: &[String]) -> Result<LocationAction, SimctlParseError> {
    let mut waypoints = Vec::new();
    let mut interval_secs = None;
    let mut speed_mps = None;
    let mut distance_m = None;
    let mut from_stdin = false;
    let mut iter = args.iter();
    while let Some(tok) = iter.next() {
        if tok == "-" && waypoints.is_empty() && !from_stdin {
            from_stdin = true;
            continue;
        }
        if let Some(point) = split_coord_pair(tok) {
            waypoints.push(point);
            continue;
        }
        let invalid = || SimctlParseError::UnknownFlag {
            subcommand: "location",
            flag: tok.clone(),
        };
        // Apple documents `--speed=<number>`. The form with a space is ours.
        let (name, joined) = match tok.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (tok.as_str(), None),
        };
        let slot = match name {
            word if !word.starts_with('-') => {
                return Err(SimctlParseError::WrongValue(format!(
                    "Invalid latitude,longitude pair: {tok}"
                )));
            }
            "--rate" | "--interval" => &mut interval_secs,
            "--speed" => &mut speed_mps,
            "--distance" => &mut distance_m,
            _ => return Err(invalid()),
        };
        if slot.is_some() || from_stdin || !waypoints.is_empty() {
            return Err(invalid());
        }
        let raw = joined.or_else(|| iter.next().map(String::as_str)).ok_or(
            SimctlParseError::MissingArg {
                subcommand: "location",
                arg: "option-value",
            },
        )?;
        let value = location_option(name, raw).ok_or_else(|| {
            let option = name.trim_start_matches('-');
            SimctlParseError::WrongValue(format!("Invalid {option} value: {raw}"))
        });
        *slot = Some(value?);
    }
    if from_stdin && waypoints.is_empty() {
        return Ok(LocationAction::StartFromStdin {
            interval_secs,
            speed_mps,
            distance_m,
        });
    }
    // A single waypoint is refused later, by the simulator.
    if from_stdin || waypoints.is_empty() {
        return Err(SimctlParseError::MissingArg {
            subcommand: "location",
            arg: "waypoints",
        });
    }
    Ok(LocationAction::Start {
        waypoints,
        interval_secs,
        speed_mps,
        distance_m,
    })
}

/// The value of an option, which is a positive number. `--rate` becomes an interval.
fn location_option(name: &str, raw: &str) -> Option<String> {
    let positive = |value: &f64| value.is_finite() && *value > 0.0;
    let number = raw.parse::<f64>().ok().filter(positive)?;
    if name == "--rate" {
        Some(number.recip()).filter(positive).map(|v| v.to_string())
    } else {
        Some(raw.to_owned())
    }
}

/// Apple's help: "At least two waypoints are required."
pub(crate) const MIN_WAYPOINTS: usize = 2;

pub(crate) fn split_coord_pair(raw: &str) -> Option<(String, String)> {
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
    let (bundle_id, payload) = match rest {
        [] => {
            return Err(SimctlParseError::MissingArg {
                subcommand: "push",
                arg: "json-file",
            });
        }
        [payload] => (None, payload),
        [bundle_id, payload] => (Some(bundle_id.clone()), payload),
        [_, _, extra, ..] => {
            return Err(SimctlParseError::UnknownFlag {
                subcommand: "push",
                flag: extra.clone(),
            });
        }
    };
    Ok(SimctlCommand::Push {
        device,
        bundle_id,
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
            return Err(SimctlParseError::Refused {
                subcommand: "privacy",
                reason: format!("Unknown action '{verb}'"),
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
            return Err(SimctlParseError::Refused {
                subcommand: "privacy",
                reason: format!("Bundle identifier is required for {verb} actions"),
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

const MAX_LOG_STREAM_TIMEOUT_SECS: u64 = 86_400;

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
                    .filter(|v| (1..=MAX_LOG_STREAM_TIMEOUT_SECS).contains(v))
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

pub(crate) fn take_device<'a>(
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
        return Err(SimctlParseError::NoSuchDevice {
            subcommand,
            name: dev.clone(),
        });
    }
    Ok((dev.clone(), rest))
}

pub(crate) fn require_single_arg(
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

/// Parse once per invocation. Group depth bounds both parsing and evaluation.
const MAX_PREDICATE_DEPTH: usize = 32;

pub(crate) enum Predicate {
    Plain(String),
    Any(Vec<Self>),
    All(Vec<Self>),
    Not(Box<Self>),
    Compare {
        field: &'static str,
        contains: bool,
        options: String,
        value: String,
    },
}

impl Predicate {
    pub(crate) fn parse(raw: Option<&str>) -> Result<Self, SimctlParseError> {
        let raw = raw.unwrap_or_default().trim();
        if !raw.contains("==") && !raw.to_ascii_lowercase().contains("contains") {
            return Ok(Self::Plain(raw.to_lowercase()));
        }
        let mut parser = PredicateParser(raw);
        if let Some(expr) = parser.expression(0)
            && parser.0.trim().is_empty()
        {
            return Ok(expr);
        }
        if !raw.contains("==") && !raw.contains(['"', '\'']) {
            return Ok(Self::Plain(raw.to_lowercase()));
        }
        Err(SimctlParseError::UnknownFlag {
            subcommand: "log",
            flag: format!("--predicate {raw}"),
        })
    }
}

struct PredicateParser<'a>(&'a str);

impl PredicateParser<'_> {
    fn consume(&mut self, token: &str) -> bool {
        let input = self.0.trim_start();
        let Some((word, rest)) = input.split_at_checked(token.len()) else {
            return false;
        };
        if !word.eq_ignore_ascii_case(token) {
            return false;
        }
        self.0 = rest;
        true
    }

    fn expression(&mut self, depth: usize) -> Option<Predicate> {
        let mut alternatives = Vec::new();
        loop {
            let mut group = vec![self.primary(depth)?];
            while self.consume("AND") {
                group.push(self.primary(depth)?);
            }
            alternatives.push(Predicate::All(group));
            if !self.consume("OR") {
                break;
            }
        }
        Some(Predicate::Any(alternatives))
    }

    fn primary(&mut self, depth: usize) -> Option<Predicate> {
        if depth >= MAX_PREDICATE_DEPTH {
            return None;
        }
        if self.consume("NOT") {
            return Some(Predicate::Not(Box::new(self.primary(depth + 1)?)));
        }
        if self.consume("(") {
            let expr = self.expression(depth + 1)?;
            return self.consume(")").then_some(expr);
        }
        let field = [
            "process",
            "eventMessage",
            "composedMessage",
            "subsystem",
            "category",
        ]
        .into_iter()
        .find(|key| self.consume(key))?;
        let contains = self.consume("CONTAINS");
        if !contains && !self.consume("==") {
            return None;
        }
        let mut options = String::new();
        if self.consume("[") {
            let (flags, tail) = self.0.split_once(']')?;
            options = flags.to_ascii_lowercase();
            if !matches!(options.as_str(), "c" | "d" | "cd" | "dc") {
                return None;
            }
            self.0 = tail;
        }
        let value = self.quoted()?;
        Some(Predicate::Compare {
            field,
            contains,
            options,
            value,
        })
    }

    fn quoted(&mut self) -> Option<String> {
        let mut chars = self.0.trim_start().chars();
        let quote = chars.next().filter(|c| matches!(c, '"' | '\''))?;
        let mut value = String::new();
        while let Some(ch) = chars.next() {
            if ch == quote {
                self.0 = chars.as_str();
                return Some(value);
            }
            value.push(if ch == '\\' { chars.next()? } else { ch });
        }
        None
    }
}

/// Host-side PNG comparison, independent of device state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffOptions {
    pub before: PathBuf,
    pub after: PathBuf,
    pub out: Option<PathBuf>,
    pub json: bool,
    // Preserve Eq on SimctlCommand. Only finite percentages enter through the parser.
    threshold_bits: Option<u64>,
}

impl DiffOptions {
    pub(crate) fn threshold(&self) -> f64 {
        self.threshold_bits.map_or(0.0, f64::from_bits)
    }
}

pub(crate) fn parse_diff(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let mut args = args.iter();
    let missing = |arg| SimctlParseError::MissingArg {
        subcommand: "io diff",
        arg,
    };
    let invalid = |flag: &String| SimctlParseError::UnknownFlag {
        subcommand: "io diff",
        flag: flag.clone(),
    };
    let mut value = |arg| {
        args.next()
            .filter(|s| !s.is_empty() && !s.starts_with("--"))
            .ok_or_else(|| missing(arg))
    };
    let mut opts = DiffOptions {
        before: value("before.png")?.into(),
        after: value("after.png")?.into(),
        out: None,
        json: false,
        threshold_bits: None,
    };
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--json" if !opts.json => opts.json = true,
            "--out" if opts.out.is_none() => {
                let path = args
                    .next()
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .ok_or_else(|| missing("diff.png"))?;
                opts.out = Some(path.into());
            }
            "--threshold" if opts.threshold_bits.is_none() => {
                let raw = args.next().ok_or_else(|| missing("percent"))?;
                let pct = raw
                    .parse::<f64>()
                    .ok()
                    .filter(|v| (0.0..=100.0).contains(v))
                    .ok_or_else(|| invalid(raw))?;
                opts.threshold_bits = Some(pct.to_bits());
            }
            _ => return Err(invalid(flag)),
        }
    }
    Ok(SimctlCommand::Diff(opts))
}

pub(crate) fn parse_addfile(args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    let (device, rest) = take_device("io addfile", args)?;
    if rest.is_empty() || rest.iter().any(|s| s.is_empty() || s.starts_with('-')) {
        return Err(SimctlParseError::MissingArg {
            subcommand: "io addfile",
            arg: "document path",
        });
    }
    Ok(SimctlCommand::AddFile {
        device,
        paths: rest.iter().map(PathBuf::from).collect(),
    })
}
