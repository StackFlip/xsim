//! Deterministic settings for a booted simulator.

use std::fs;
use std::process::Command;

use serde_json::json;
use xsim_runtime::{CONTAINER_PREFIX_MOUNT, DiscoveredRuntime, tz::is_valid_timezone_name};

use crate::dev_ops::{
    BootedSession, exec_location_resolved, exec_privacy_resolved, exec_status_bar_resolved,
    exec_ui_resolved, nonce_tag,
};
use crate::execute::{SimctlContext, SimctlOutcome, json_outcome, resolve_booted_session};
use crate::extra_cmds::{KeychainAction, exec_keychain_resolved};
use crate::session::{boot_device_with_progress, container_is_running};
use crate::store::{SessionRecord, StoredDevice, device_layout};
use crate::{
    LocationAction, PrivacyAction, SimctlCommand, SimctlParseError, StatusBarAction,
    StatusBarOverrides, UiAction, UiAppearance, UiContentSize, valid_locale,
};

pub(crate) const CONFIG: &str = "xsim-preset.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preset {
    name: String,
    locale: String,
    timezone: String,
    appearance: UiAppearance,
    content_size: UiContentSize,
    time: String,
    status_bar: bool,
    location: LocationAction,
    reset_keychain: bool,
    resets: Vec<String>,
    grants: Vec<(String, String)>,
    json: bool,
}

fn invalid(value: &str) -> SimctlParseError {
    SimctlParseError::UnknownFlag {
        subcommand: "preset",
        flag: value.to_owned(),
    }
}

pub(crate) fn parse(mut args: &[String]) -> Result<SimctlCommand, SimctlParseError> {
    if let Some((first, rest)) = args.split_first()
        && first == "apply"
        && !rest.is_empty()
    {
        args = rest;
    }
    let (device, tail) = crate::parse_dev::take_device("preset", args)?;
    let mut iter = tail.iter().peekable();
    let name = iter
        .next_if(|s| !s.starts_with('-'))
        .map_or("ci-default", String::as_str);
    let mut preset = Preset {
        name: name.to_owned(),
        locale: "en_US".to_owned(),
        timezone: "UTC".to_owned(),
        appearance: match name {
            "ci-default" | "ci-clean" => UiAppearance::Light,
            "dark-ci" => UiAppearance::Dark,
            _ => return Err(invalid(name)),
        },
        content_size: UiContentSize::Large,
        time: "9:41".to_owned(),
        status_bar: true,
        location: LocationAction::Clear,
        reset_keychain: true,
        resets: Vec::new(),
        grants: Vec::new(),
        json: false,
    };
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--json" | "-j" => preset.json = true,
            "--no-status-bar" => preset.status_bar = false,
            "--reset-keychain" => preset.reset_keychain = true,
            "--no-reset-keychain" => preset.reset_keychain = false,
            _ => preset.set(flag, iter.next().ok_or_else(|| invalid(flag))?)?,
        }
    }
    Ok(SimctlCommand::Preset { device, preset })
}

fn valid_time(value: &str) -> bool {
    let Some((h, m)) = value.split_once(':') else {
        return false;
    };
    (1..=2).contains(&h.len())
        && m.len() == 2
        && h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit())
        && h.parse::<u8>().is_ok_and(|n| n < 24)
        && m.parse::<u8>().is_ok_and(|n| n < 60)
}

fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn location(value: &str) -> Result<LocationAction, SimctlParseError> {
    if value == "clear" {
        return Ok(LocationAction::Clear);
    }
    let (lat, lon) = value.split_once(',').ok_or_else(|| invalid(value))?;
    if lat.parse::<f64>().is_ok_and(|n| n.abs() <= 90.0)
        && lon.parse::<f64>().is_ok_and(|n| n.abs() <= 180.0)
    {
        return Ok(LocationAction::Set {
            lat: lat.to_owned(),
            lon: lon.to_owned(),
        });
    }
    Err(invalid(value))
}

impl Preset {
    fn set(&mut self, flag: &str, value: &str) -> Result<(), SimctlParseError> {
        match flag {
            "--locale" if valid_locale(value) => value.clone_into(&mut self.locale),
            "--timezone" if !value.starts_with('-') && is_valid_timezone_name(value) => {
                value.clone_into(&mut self.timezone);
            }
            "--appearance" => {
                self.appearance = match value {
                    "light" => UiAppearance::Light,
                    "dark" => UiAppearance::Dark,
                    _ => return Err(invalid(value)),
                }
            }
            "--content-size" => {
                self.content_size = UiContentSize::from_token(value)
                    .filter(|s| !matches!(s, UiContentSize::Increment | UiContentSize::Decrement))
                    .ok_or_else(|| invalid(value))?;
            }
            "--status-bar-time" if valid_time(value) => value.clone_into(&mut self.time),
            "--location" => self.location = location(value)?,
            "--reset-privacy" if valid_token(value) => self.resets.push(value.to_owned()),
            "--grant" => {
                let (service, bundle) = value
                    .split_once(':')
                    .filter(|(s, b)| valid_token(s) && valid_token(b))
                    .ok_or_else(|| invalid(value))?;
                self.grants.push((service.to_owned(), bundle.to_owned()));
            }
            _ => return Err(invalid(flag)),
        }
        Ok(())
    }

    fn status(&self) -> StatusBarAction {
        StatusBarAction::Override(StatusBarOverrides {
            time: Some(self.time.clone()),
            wifi_mode: Some("active".to_owned()),
            wifi_bars: Some(3),
            cellular_mode: Some("active".to_owned()),
            cellular_bars: Some(4),
            battery_state: Some("charged".to_owned()),
            battery_level: Some(100),
            ..StatusBarOverrides::default()
        })
    }

    pub(crate) fn execute(&self, ctx: &SimctlContext, selector: &str) -> SimctlOutcome {
        let (dev, record, runtimes) = match resolve_booted_session(ctx, selector) {
            Ok(session) => session,
            Err(err) => return err,
        };
        if let Err(err) = self.apply(ctx, &BootedSession::new(&dev, &record, &runtimes)) {
            return err;
        }
        if !self.json {
            return SimctlOutcome::ok_text(format!(
                "Applied {} to {} ({}, {}, {}, {})\n",
                self.name,
                dev.udid,
                self.locale,
                self.timezone,
                self.appearance.as_str(),
                self.content_size.as_str()
            ));
        }
        let loc = match &self.location {
            LocationAction::Set { lat, lon } => format!("{lat},{lon}"),
            _ => "clear".to_owned(),
        };
        json_outcome(&json!({
            "ok":true,"udid":dev.udid,"preset":self.name,"locale":self.locale,
            "timezone":self.timezone,"appearance":self.appearance.as_str(),
            "content_size":self.content_size.as_str(),"status_bar_time":self.status_bar.then_some(&self.time),
            "location":loc,"reset_keychain":self.reset_keychain,
            "reset_privacy":self.resets,"grants":self.grants
        }))
    }

    fn apply(&self, ctx: &SimctlContext, session: &BootedSession<'_>) -> Result<(), SimctlOutcome> {
        let id = &session.device.udid;
        let check = |out: SimctlOutcome| if out.exit_code == 0 { Ok(()) } else { Err(out) };
        if self.reset_keychain {
            check(exec_keychain_resolved(ctx, session, &KeychainAction::Reset))?;
        }
        check(exec_ui_resolved(
            ctx,
            session,
            &UiAction::Locale(Some(self.locale.clone())),
        ))?;
        timezone(ctx, id, session.record, &self.timezone)
            .map_err(|err| SimctlOutcome::err(1, err))?;
        check(exec_ui_resolved(
            ctx,
            session,
            &UiAction::Appearance(Some(self.appearance)),
        ))?;
        check(exec_ui_resolved(
            ctx,
            session,
            &UiAction::ContentSize(Some(self.content_size)),
        ))?;
        if self.status_bar {
            check(exec_status_bar_resolved(session, &self.status()))?;
        }
        check(exec_location_resolved(session, &self.location))?;
        for service in &self.resets {
            check(exec_privacy_resolved(
                session,
                PrivacyAction::Reset,
                service,
                None,
            ))?;
        }
        for (service, bundle) in &self.grants {
            check(exec_privacy_resolved(
                session,
                PrivacyAction::Grant,
                service,
                Some(bundle),
            ))?;
        }
        Ok(())
    }
}

// Match in_container_boot.py's guest prefix. Only the chosen zone may have
// been copied at boot, so stage new tzdata before replacing the links.
const SET_ZONE: &str = r#"
prefix=$1
zone=$2
src="/usr/share/zoneinfo/$zone"
test -f "$src"
for root in "$prefix/private/var/db/timezone/zoneinfo" "$prefix/usr/share/zoneinfo"; do
    if ! test -f "$root/$zone"; then
        install -D -m 644 "$src" "$root/$zone"
    fi
done
for link in /private/var/db/timezone/localtime /var/db/timezone/localtime /private/etc/localtime; do
    ln -sfn "/var/db/timezone/zoneinfo/$zone" "$prefix$link"
done
"#;

fn timezone(ctx: &SimctlContext, id: &str, rec: &SessionRecord, zone: &str) -> Result<(), String> {
    if container_is_running(&rec.engine, &rec.container_name) {
        let out = Command::new(&rec.engine)
            .args([
                "exec",
                &rec.container_name,
                "sh",
                "-ec",
                SET_ZONE,
                "_",
                CONTAINER_PREFIX_MOUNT,
                zone,
            ])
            .output()
            .map_err(|e| format!("set timezone: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "set timezone {zone} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    let dir = device_layout(&ctx.paths, id).device_dir;
    let tmp = dir.join(format!(".preset-{}", nonce_tag()));
    fs::write(&tmp, json!({"timezone":zone}).to_string())
        .and_then(|()| fs::rename(&tmp, dir.join(CONFIG)))
        .map_err(|e| {
            drop(fs::remove_file(tmp));
            format!("persist preset timezone: {e}")
        })
}

#[cfg(test)]
pub(crate) fn boot(
    ctx: &SimctlContext,
    rt: &DiscoveredRuntime,
    dev: &StoredDevice,
    fresh: bool,
) -> Result<SessionRecord, String> {
    boot_with_progress(ctx, rt, dev, fresh, &mut |_| {}).map(|(record, _watch)| record)
}

pub(crate) fn boot_with_progress(
    ctx: &SimctlContext,
    rt: &DiscoveredRuntime,
    dev: &StoredDevice,
    fresh: bool,
    on_progress: &mut dyn FnMut(&str),
) -> Result<(SessionRecord, crate::session::BootWatch), String> {
    let guard = crate::snapshot::device_guard(ctx, dev, crate::snapshot::DeviceAccess::Shared)?;
    let path = device_layout(&ctx.paths, &dev.udid).device_dir.join(CONFIG);
    let mut env = ctx.env_vars.clone();
    if !env.contains_key("XSIM_HOST_TZ") && path.try_exists().map_err(|e| e.to_string())? {
        let bytes = fs::read(path).map_err(|e| format!("read preset: {e}"))?;
        let cfg: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| format!("parse preset: {e}"))?;
        let zone = cfg
            .get("timezone")
            .and_then(serde_json::Value::as_str)
            .filter(|z| is_valid_timezone_name(z))
            .ok_or("invalid preset timezone")?;
        env.insert("XSIM_HOST_TZ".to_owned(), zone.to_owned());
    }
    let device_type = &dev.device_type_identifier;
    let selected = crate::device_types::select(rt, device_type).ok_or_else(|| {
        format!(
            "device type {device_type} is not installed for {}",
            rt.runtime_name
        )
    })?;
    boot_device_with_progress(
        &ctx.paths,
        &selected,
        dev,
        ctx.engine,
        fresh,
        &env,
        guard,
        on_progress,
    )
}
