//! `simctl status_bar`: overrides that add up until the simulator stops, as on a Mac.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::dev_ops::BootedSession;
use crate::execute::{SimctlOutcome, push_fmt};
use crate::ns_error::NsError;
use crate::status_bar_time::{self, local_clock};
use crate::{StatusBarAction, StatusBarOverrides};

/// The overrides of one start of a simulator.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    /// Start time of the container. After the next start iOS has forgotten the overrides.
    started: Option<u64>,
    overrides: StatusBarOverrides,
}

/// `simctl status_bar`, which takes the times that Apple's does.
pub(crate) fn execute(session: &BootedSession<'_>, action: &StatusBarAction) -> SimctlOutcome {
    let StatusBarAction::Override(new) = action else {
        return apply(session, action);
    };
    let Some(new) = with_shown_time(new.clone(), local_clock) else {
        let reason = "Invalid argument";
        return NsError::posix(22).outcome_from(
            &[
                "Simulator device failed to complete the requested operation.",
                reason,
            ],
            NsError::posix(22),
            &["Invalid, non-ISO date/time string", reason],
        );
    };
    apply(session, &StatusBarAction::Override(new))
}

/// Applies the action with the time as given.
pub(crate) fn apply(session: &BootedSession<'_>, action: &StatusBarAction) -> SimctlOutcome {
    let started = session.record.container_starttime;
    let path = session.record.session_dir.join("status-bar.json");
    let before = load(&path, started);
    let (after, args) = match action {
        StatusBarAction::List => return SimctlOutcome::ok_text(describe(&before)),
        StatusBarAction::Clear => (
            StatusBarOverrides::default(),
            vec!["status-bar-clear".to_owned()],
        ),
        StatusBarAction::Override(new) => {
            let after = merged(before, new);
            let args = guest_args(&after, new);
            (after, args)
        }
    };
    if let Err(refused) = session.run("status_bar", &args) {
        return refused;
    }
    let saved = Saved {
        started,
        overrides: after,
    };
    let written = serde_json::to_vec(&saved)
        .map_err(|err| err.to_string())
        .and_then(|json| fs::write(&path, json).map_err(|err| err.to_string()));
    match written {
        Ok(()) => SimctlOutcome::ok_text(String::new()),
        // The status bar is right. Only the next call starts from nothing.
        Err(err) => SimctlOutcome {
            stderr: format!("warning: cannot remember the overrides: {err}\n"),
            ..SimctlOutcome::ok_text(String::new())
        },
    }
}

fn load(path: &PathBuf, started: Option<u64>) -> StatusBarOverrides {
    let saved = fs::read(path)
        .ok()
        .and_then(|json| serde_json::from_slice::<Saved>(&json).ok());
    saved
        .filter(|saved| started.is_some() && saved.started == started)
        .map_or_default(|saved| saved.overrides)
}

/// The overrides with the time as the status bar shows it. An empty time overrides nothing. `None` for a time
/// that Apple refuses.
fn with_shown_time(
    mut new: StatusBarOverrides,
    local: impl Fn(i64) -> Option<(u64, u64)>,
) -> Option<StatusBarOverrides> {
    new.time = match new.time.as_deref() {
        None | Some("") => None,
        Some(value) => Some(status_bar_time::shown(value, local)?),
    };
    Some(new)
}

/// Mode and bars belong together, like state and level of the battery: a call that names one of them sets both.
fn merged(before: StatusBarOverrides, new: &StatusBarOverrides) -> StatusBarOverrides {
    let wifi = new.wifi_mode.is_some() || new.wifi_bars.is_some();
    let cellular = new.cellular_mode.is_some() || new.cellular_bars.is_some();
    let battery = new.battery_state.is_some() || new.battery_level.is_some();
    let pick = |named: bool, new: &Option<String>, before: Option<String>| {
        if named { new.clone() } else { before }
    };
    let pick_number =
        |named: bool, new: Option<u8>, before: Option<u8>| if named { new } else { before };
    StatusBarOverrides {
        time: pick(new.time.is_some(), &new.time, before.time),
        data_network: pick(
            new.data_network.is_some(),
            &new.data_network,
            before.data_network,
        ),
        wifi_mode: pick(wifi, &new.wifi_mode, before.wifi_mode),
        wifi_bars: pick_number(wifi, new.wifi_bars, before.wifi_bars),
        cellular_mode: pick(cellular, &new.cellular_mode, before.cellular_mode),
        cellular_bars: pick_number(cellular, new.cellular_bars, before.cellular_bars),
        operator_name: pick(
            new.operator_name.is_some(),
            &new.operator_name,
            before.operator_name,
        ),
        battery_state: pick(battery, &new.battery_state, before.battery_state),
        battery_level: pick_number(battery, new.battery_level, before.battery_level),
    }
}

/// The whole set for iOS, which replaces what it had. A cellular network that this call asks for hides an
/// older Wi-Fi override, because iOS would show Wi-Fi instead.
fn guest_args(all: &StatusBarOverrides, new: &StatusBarOverrides) -> Vec<String> {
    let network = new.data_network.as_deref();
    let hides_wifi = network.is_some_and(|name| !matches!(name, "wifi" | "hide"))
        && new.wifi_mode.is_none()
        && new.wifi_bars.is_none();
    let number = |value: Option<u8>| value.map(|value| value.to_string());
    let wifi_mode = all.wifi_mode.clone().filter(|_| !hides_wifi);
    let wifi_bars = number(all.wifi_bars).filter(|_| !hides_wifi);
    let options = [
        ("--time", all.time.as_deref().map(shown_time)),
        ("--dataNetwork", all.data_network.clone()),
        ("--wifiMode", wifi_mode),
        ("--wifiBars", wifi_bars),
        ("--cellularMode", all.cellular_mode.clone()),
        ("--cellularBars", number(all.cellular_bars)),
        ("--operatorName", all.operator_name.clone()),
        ("--batteryState", all.battery_state.clone()),
        ("--batteryLevel", number(all.battery_level)),
    ];
    let options = options
        .into_iter()
        .filter_map(|(flag, value)| Some([flag.to_owned(), value?]));
    std::iter::once("status-bar-override".to_owned())
        .chain(options.flatten())
        .collect()
}

/// Apple formats the time and drops " AM", but not the narrow space before it. iOS centres the text with it.
fn shown_time(time: &str) -> String {
    format!("{time}\u{202f}")
}

/// The list with Apple's numbers for the words.
fn describe(overrides: &StatusBarOverrides) -> String {
    let StatusBarOverrides {
        time,
        data_network,
        wifi_mode,
        wifi_bars,
        cellular_mode,
        cellular_bars,
        operator_name,
        battery_state,
        battery_level,
    } = overrides;
    let mode = |name: &Option<String>| match name.as_deref() {
        Some("notSupported") => 0,
        Some("searching") => 1,
        Some("failed") => 2,
        _ => 3,
    };
    let mut out = format!("Current Status Bar Overrides:\n{}\n", "=".repeat(29));
    if let Some(time) = time {
        push_fmt(&mut out, format_args!("Time: {}\n", shown_time(time)));
    }
    let wifi = wifi_mode.is_some() || wifi_bars.is_some();
    let cellular = cellular_mode.is_some() || cellular_bars.is_some();
    if wifi || cellular || data_network.is_some() {
        let number = network_number(data_network.as_deref().unwrap_or("wifi"));
        push_fmt(&mut out, format_args!("DataNetworkType: {number}\n"));
    }
    if wifi {
        let (mode, bars) = (mode(wifi_mode), wifi_bars.unwrap_or(3));
        push_fmt(
            &mut out,
            format_args!("WiFi Mode: {mode}, WiFi Bars: {bars}\n"),
        );
    }
    if cellular {
        let (mode, bars) = (mode(cellular_mode), cellular_bars.unwrap_or(4));
        push_fmt(
            &mut out,
            format_args!("Cell Mode: {mode}, Cell Bars: {bars}\n"),
        );
    }
    if let Some(name) = operator_name {
        push_fmt(&mut out, format_args!("Operator Name: {name}\n"));
    }
    if battery_state.is_some() || battery_level.is_some() {
        let state = match battery_state.as_deref() {
            Some("charging") => 1,
            Some("charged") => 2,
            _ => 0,
        };
        let level = battery_level.unwrap_or(100);
        push_fmt(
            &mut out,
            format_args!("Battery State: {state}, Battery Level: {level}, Not Charging: 0\n"),
        );
    }
    out
}

fn network_number(name: &str) -> u8 {
    match name {
        "hide" => 0,
        "3g" => 5,
        "4g" => 6,
        "lte" => 7,
        "lte-a" => 9,
        "lte+" => 10,
        "5g" => 11,
        "5g+" => 12,
        "5g-uwb" => 13,
        "5g-uc" => 14,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> String {
        value.to_owned()
    }

    /// The two calls that a Mac was asked for, and what it listed after each.
    #[test]
    fn overrides_add_up_as_on_a_mac() {
        let first = StatusBarOverrides {
            time: Some(text("9:41")),
            wifi_bars: Some(2),
            battery_state: Some(text("charged")),
            battery_level: Some(80),
            ..StatusBarOverrides::default()
        };
        let all = merged(StatusBarOverrides::default(), &first);
        assert_eq!(
            describe(&all),
            "Current Status Bar Overrides:\n=============================\nTime: 9:41\u{202f}\nDataNetworkType: 1\nWiFi Mode: 3, WiFi Bars: 2\nBattery State: 2, Battery Level: 80, Not Charging: 0\n"
        );
        let second = StatusBarOverrides {
            data_network: Some(text("5g")),
            wifi_mode: Some(text("active")),
            cellular_mode: Some(text("active")),
            cellular_bars: Some(3),
            operator_name: Some(text("Parity")),
            ..StatusBarOverrides::default()
        };
        assert_eq!(
            describe(&merged(all, &second)),
            "Current Status Bar Overrides:\n=============================\nTime: 9:41\u{202f}\nDataNetworkType: 11\nWiFi Mode: 3, WiFi Bars: 3\nCell Mode: 3, Cell Bars: 3\nOperator Name: Parity\nBattery State: 2, Battery Level: 80, Not Charging: 0\n"
        );
    }

    #[test]
    fn ios_gets_the_whole_set_but_no_older_wifi_beside_a_new_cellular_network() {
        let before = StatusBarOverrides {
            time: Some(text("9:41")),
            wifi_bars: Some(2),
            ..StatusBarOverrides::default()
        };
        let mut new = StatusBarOverrides {
            data_network: Some(text("lte")),
            ..StatusBarOverrides::default()
        };
        let all = merged(before.clone(), &new);
        assert_eq!(
            guest_args(&all, &new),
            [
                "status-bar-override",
                "--time",
                "9:41\u{202f}",
                "--dataNetwork",
                "lte"
            ]
        );
        new.wifi_bars = Some(1);
        let args = guest_args(&merged(before, &new), &new);
        assert!(args.ends_with(&["--wifiBars".to_owned(), "1".to_owned()]));
    }

    #[test]
    fn a_time_is_kept_as_shown_and_an_empty_one_overrides_nothing() {
        let time = |value: &str| {
            let new = StatusBarOverrides {
                time: Some(text(value)),
                ..StatusBarOverrides::default()
            };
            with_shown_time(new, |_| None).map(|new| new.time)
        };
        assert_eq!(time("21:41"), Some(Some(text("9:41"))));
        assert_eq!(time(""), Some(None));
        assert_eq!(time("9:41 AM"), None);
    }

    #[test]
    fn overrides_of_an_earlier_start_are_forgotten() {
        let path = PathBuf::from(format!("/tmp/xsim-status-bar-{}", std::process::id()));
        let overrides = StatusBarOverrides {
            time: Some(text("9:41")),
            ..StatusBarOverrides::default()
        };
        let saved = Saved {
            started: Some(5),
            overrides: overrides.clone(),
        };
        fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(load(&path, Some(5)), overrides);
        for other in [Some(6), None] {
            assert_eq!(load(&path, other), StatusBarOverrides::default());
        }
        fs::remove_file(path).unwrap();
    }
}
