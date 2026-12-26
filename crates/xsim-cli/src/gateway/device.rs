//! Commands that change the simulator or its apps without touching the screen: installing apps,
//! push notifications, and settings.

use serde_json::{Value, json};

use super::agent::{Agent, AgentError, AgentResult, Command, set};
use super::simulators::Install;

const TEXT_SIZES: [&str; 12] = [
    "extra-small",
    "small",
    "medium",
    "large",
    "extra-large",
    "extra-extra-large",
    "extra-extra-extra-large",
    "accessibility-medium",
    "accessibility-large",
    "accessibility-extra-large",
    "accessibility-extra-extra-large",
    "accessibility-extra-extra-extra-large",
];
/// Permissions that `simctl privacy` can change.
const PERMISSIONS: [&str; 13] = [
    "all",
    "calendar",
    "camera",
    "contacts",
    "contacts-limited",
    "location",
    "location-always",
    "media-library",
    "microphone",
    "motion",
    "photos",
    "reminders",
    "siri",
];

impl Agent<'_> {
    /// `install <path>`, `install <app> <path>` and `reinstall <app> <path>`, after an upload.
    pub(super) fn install(&mut self, command: &Command, replace: bool) -> AgentResult {
        let (wanted, path) = match command.positionals.as_slice() {
            [path] if !replace => (None, path),
            [app, path] => (Some(app.as_str()), path),
            _ => {
                return Err(AgentError::invalid(if replace {
                    "reinstall takes an app and a path"
                } else {
                    "install takes a path, or an app and a path"
                }));
            }
        };
        let id = command.meta.get("uploadedArtifactId");
        let upload = id
            .and_then(Value::as_str)
            .and_then(|id| self.lease.take_upload(id))
            .ok_or_else(|| {
                AgentError::invalid(
                    "The app did not arrive. Pass a local .app folder or .ipa file.",
                )
            })?;
        let source = upload.path();
        let mut reply = self.install_from(&source.to_string_lossy(), wanted, replace)?;
        set(&mut reply, "appPath", json!(path));
        Ok(reply)
    }

    pub(super) fn install_source(&mut self, command: &Command) -> AgentResult {
        let source = command.meta.get("installSource");
        let field = |name: &str| source.and_then(|source| source.get(name));
        if field("headers").is_some_and(|headers| headers != &json!({})) {
            return Err(AgentError::unsupported("--header for a download"));
        }
        let url = field("url")
            .and_then(Value::as_str)
            .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
            .ok_or_else(|| AgentError::invalid("install-from-source takes a web address"))?;
        let mut reply = self.install_from(url, None, false)?;
        let bundle_id = reply.get("bundleId").cloned().unwrap_or_default();
        set(&mut reply, "launchTarget", bundle_id);
        Ok(reply)
    }

    fn install_from(&mut self, source: &str, wanted: Option<&str>, replace: bool) -> AgentResult {
        self.state.nodes.clear();
        let install = Install {
            source,
            wanted,
            replace,
        };
        let app = self.host.install(self.udid(), &install)?;
        Ok(json!({
            "app": wanted.unwrap_or(&app.name), "appName": app.name, "platform": "ios",
            "appId": app.bundle_id, "bundleId": app.bundle_id,
            "message": format!("Installed: {} ({})", app.name, app.bundle_id),
        }))
    }

    pub(super) fn push(&self, command: &Command) -> AgentResult {
        let [app, payload] = command.positionals.as_slice() else {
            return Err(AgentError::invalid(
                "push takes an app and the JSON payload",
            ));
        };
        if !serde_json::from_str::<Value>(payload).is_ok_and(|payload| payload.is_object()) {
            return Err(AgentError::invalid(
                "Pass the payload itself, such as '{\"aps\":{\"alert\":\"Hello\"}}'. The gateway reads no files of the client.",
            ));
        }
        let (bundle_id, name) = self.resolve_app(app)?;
        self.simctl(&["push", self.udid(), &bundle_id, "-"], Some(payload))?;
        Ok(json!({"platform": "ios", "bundleId": bundle_id,
            "message": format!("Sent a push notification to {name}")}))
    }

    /// The simulators of this computer. Which of them are free shows when one is opened.
    pub(super) fn devices(host: &dyn super::simulators::Simulators) -> AgentResult {
        let devices: Vec<Value> = host
            .list()?
            .into_iter()
            .map(|simulator| {
                json!({"platform": "ios", "id": simulator.udid, "name": simulator.model,
                    "kind": "simulator", "target": "mobile", "booted": simulator.booted,
                    "osVersion": simulator.version})
            })
            .collect();
        Ok(json!({"devices": devices}))
    }

    fn simctl(&self, args: &[&str], input: Option<&str>) -> Result<String, AgentError> {
        Ok(self.host.simctl(args, input)?.trim().to_owned())
    }

    /// The app that a setting is for: the one named with `--app`, else the opened one.
    fn setting_app(&self, command: &Command, named: Option<&str>) -> Result<String, AgentError> {
        let named = named.or_else(|| command.input.get("app").and_then(Value::as_str));
        match (named, &self.state.app) {
            (Some(name), _) => Ok(self.resolve_app(name)?.0),
            (None, Some(app)) => Ok(app.clone()),
            (None, None) => Err(AgentError::invalid(
                "Open an app first, or name one with --app",
            )),
        }
    }

    pub(super) fn settings(&mut self, command: &Command) -> AgentResult {
        let args: Vec<&str> = command.positionals.iter().map(String::as_str).collect();
        match args.as_slice() {
            ["appearance" | "text-size" | "locale", ..] => self.interface_setting(&args),
            ["location", state @ ("on" | "off")] => {
                let app = self.setting_app(command, None)?;
                let action = if *state == "on" { "grant" } else { "revoke" };
                self.simctl(&["privacy", self.udid(), action, "location", &app], None)?;
                Ok(done(
                    "location",
                    state,
                    &format!("Location access for {app}: {state}"),
                ))
            }
            ["location", "set", latitude, longitude] => {
                let place = format!("{latitude},{longitude}");
                self.simctl(&["location", self.udid(), "set", &place], None)?;
                Ok(done("location", "set", &format!("Location is now {place}")))
            }
            [
                sensor @ ("faceid" | "touchid"),
                state @ ("match" | "nonmatch" | "enroll" | "unenroll"),
            ] => {
                let kind = if *sensor == "faceid" { "face" } else { "touch" };
                self.simctl(&["biometric", self.udid(), state, "--type", kind], None)?;
                Ok(done(sensor, state, &format!("{sensor}: {state}")))
            }
            [
                "permission",
                action @ ("grant" | "deny" | "reset"),
                rest @ ..,
            ] => self.permission(command, action, rest),
            ["clear-app-state"] | ["clear-app-state", "clear"] => self.clear_app(command, None),
            ["clear-app-state", app] | ["clear-app-state", "clear", app] => {
                self.clear_app(command, Some(app))
            }
            ["reset-keychain", "clear"] => {
                self.simctl(&["keychain", self.udid(), "reset"], None)?;
                let message = "Reset the keychain for all apps";
                Ok(done("reset-keychain", "clear", message))
            }
            _ => Err(unknown_setting(&args)),
        }
    }

    /// Settings of the whole system that change how apps look.
    fn interface_setting(&self, args: &[&str]) -> AgentResult {
        let ui = |option: &[&str]| self.simctl(&[&["ui", self.udid()], option].concat(), None);
        match *args {
            ["appearance", state @ ("light" | "dark" | "toggle")] => {
                let state = match state {
                    "toggle" if ui(&["appearance"])? == "dark" => "light",
                    "toggle" => "dark",
                    state => state,
                };
                ui(&["appearance", state])?;
                Ok(done(
                    "appearance",
                    state,
                    &format!("Appearance is now {state}"),
                ))
            }
            ["text-size"] => {
                let size = ui(&["content_size"])?;
                Ok(
                    json!({"setting": "text-size", "category": size, "platformValue": size,
                    "message": format!("Text size is {size}")}),
                )
            }
            ["text-size", size] if TEXT_SIZES.contains(&size) => {
                ui(&["content_size", size])?;
                Ok(done("text-size", size, &format!("Text size is now {size}")))
            }
            ["locale", locale] if locale != "reset" => {
                let id = locale.replace('-', "_");
                ui(&["locale", &id])?;
                let message = format!("Locale is now {id}. Relaunch the app to see it.");
                Ok(done("locale", &id, &message))
            }
            _ => Err(unknown_setting(args)),
        }
    }

    fn permission(&self, command: &Command, action: &str, rest: &[&str]) -> AgentResult {
        let name = match *rest {
            [name] | [name @ "photos", "full"] if PERMISSIONS.contains(&name) => name,
            ["photos", "limited"] => {
                return Err(AgentError::unsupported("limited access to photos"));
            }
            ["notifications"] => {
                return Err(AgentError::unsupported("a permission for notifications")
                    .advise("Use alert accept or alert dismiss when the app asks."));
            }
            _ => {
                return Err(AgentError::invalid(format!(
                    "settings permission takes one of: {}",
                    PERMISSIONS.join(", ")
                )));
            }
        };
        let app = self.setting_app(command, None)?;
        let verb = if action == "deny" { "revoke" } else { action };
        self.simctl(&["privacy", self.udid(), verb, name, &app], None)?;
        let mut reply = done("permission", action, &format!("{app}: {action} {name}"));
        set(&mut reply, "permission", json!(name));
        Ok(reply)
    }

    fn clear_app(&mut self, command: &Command, named: Option<&str>) -> AgentResult {
        let app = self.setting_app(command, named)?;
        self.state.nodes.clear();
        self.host.clear_app_data(self.udid(), &app)?;
        let mut reply = done(
            "clear-app-state",
            "clear",
            &format!("Cleared the data of {app}"),
        );
        set(&mut reply, "bundleId", json!(app));
        Ok(reply)
    }
}

fn done(setting: &str, state: &str, message: &str) -> Value {
    json!({"setting": setting, "state": state, "message": message})
}

fn unknown_setting(args: &[&str]) -> AgentError {
    match args {
        [name @ ("wifi" | "airplane" | "timezone"), ..] => {
            AgentError::unsupported(&format!("settings {name}"))
        }
        ["locale", "reset"] => AgentError::unsupported("settings locale reset"),
        _ => AgentError::invalid(format!("xsim has no setting \"{}\"", args.join(" "))),
    }
}
