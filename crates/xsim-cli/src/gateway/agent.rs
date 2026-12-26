//! The commands of the `agent-device` client, carried out on one leased simulator.
//!
//! Names, arguments and results follow the client's own contract. Coordinates are points, the
//! unit of the element frames that `snapshot` returns.

use std::collections::BTreeMap;
use std::sync::{Arc, MutexGuard};
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use xsim_serve::InputEvent;

use super::lease::Lease;
use super::logs::AppLog;
use super::screen::{Node, Screen};
use super::simulators::Simulators;

const HOME_UNLOCK_WAIT: Duration = Duration::from_millis(700);
const UNLOCK_ATTEMPTS: usize = 4;
const RETURN_KEY: u16 = 0x28;

/// A failure that the client can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AgentError {
    pub code: &'static str,
    pub message: String,
    /// Machine-readable cause of a failed wait or check.
    pub reason: Option<&'static str>,
}

impl AgentError {
    pub(super) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            reason: None,
        }
    }

    pub(super) fn invalid(message: impl Into<String>) -> Self {
        Self::new("INVALID_ARGS", message)
    }

    pub(super) fn unsupported(what: &str) -> Self {
        Self::new(
            "UNSUPPORTED_OPERATION",
            format!("xsim does not support {what} through this gateway yet"),
        )
    }

    /// Add what to do instead.
    pub(super) fn advise(mut self, advice: &str) -> Self {
        self.message = format!("{}. {advice}", self.message);
        self
    }

    pub(super) fn because(self, reason: &'static str) -> Self {
        Self {
            reason: Some(reason),
            ..self
        }
    }
}

/// Failures of the simulator itself.
impl From<String> for AgentError {
    fn from(message: String) -> Self {
        Self::new("COMMAND_FAILED", message)
    }
}

pub(super) type AgentResult = Result<Value, AgentError>;

/// Add a field to a result.
pub(super) fn set(reply: &mut Value, name: &str, value: Value) {
    if let Some(fields) = reply.as_object_mut() {
        fields.insert(name.to_owned(), value);
    }
}

/// What an agent has seen and saved during its lease.
#[derive(Debug, Default)]
pub(super) struct AgentState {
    /// Bumped with every snapshot whose refs the agent received.
    pub generation: u64,
    pub nodes: Vec<Node>,
    /// The app that `open` started, which settings and logs mean.
    pub app: Option<String>,
    pub log: Option<AppLog>,
}

/// One `agent_device.command` call.
#[derive(Debug, Default, Deserialize)]
pub(super) struct Command {
    #[serde(rename = "command")]
    pub name: String,
    #[serde(default)]
    pub positionals: Vec<String>,
    #[serde(default)]
    pub flags: Map<String, Value>,
    #[serde(default)]
    pub input: Map<String, Value>,
    #[serde(default)]
    pub meta: Map<String, Value>,
}

/// Options that would change what a command does. Ignoring one would mislead the agent.
const UNSUPPORTED_FLAGS: [(&str, &str); 4] = [
    ("jitterPx", "--jitter-px"),
    ("snapshotScope", "--scope"),
    ("snapshotDiff", "--diff"),
    ("saveScript", "--save-script"),
];

impl Command {
    pub(super) fn arg(&self, index: usize) -> Option<&str> {
        self.positionals.get(index).map(String::as_str)
    }

    pub(super) fn flag(&self, name: &str) -> bool {
        self.flags.get(name).and_then(Value::as_bool) == Some(true)
    }

    pub(super) fn millis(&self, name: &str) -> Option<Duration> {
        self.flags
            .get(name)
            .and_then(Value::as_u64)
            .map(Duration::from_millis)
    }

    fn check_flags(&self) -> Result<(), AgentError> {
        let is_set = |value: &Value| !matches!(value, Value::Null | Value::Bool(false));
        UNSUPPORTED_FLAGS
            .iter()
            .find(|(name, _)| self.flags.get(*name).is_some_and(is_set))
            .map_or(Ok(()), |(_, shown)| Err(AgentError::unsupported(shown)))
    }
}

/// The leased simulator together with what its agent knows about it.
pub(super) struct Agent<'a> {
    pub host: &'a dyn Simulators,
    pub lease: &'a Arc<Lease>,
    pub state: MutexGuard<'a, AgentState>,
}

impl Agent<'_> {
    pub(super) fn run(&mut self, command: &Command) -> AgentResult {
        command.check_flags()?;
        match command.name.as_str() {
            "open" => self.open(command),
            "apps" => self.apps(command),
            "appstate" => self.app_state(),
            "snapshot" => self.snapshot(command),
            "screenshot" => self.screenshot(),
            "press" | "click" => self.press(command),
            "longpress" => self.long_press(command),
            "fill" => self.fill(command),
            "type" => self.type_text(command),
            "swipe" => self.swipe(command),
            "scroll" => self.scroll(command),
            "back" => self.back(command),
            "get" => self.get(command),
            "is" => self.is(command),
            "find" => self.find(command),
            "wait" => self.wait(command),
            "install" => self.install(command, false),
            "reinstall" => self.install(command, true),
            "install_source" => self.install_source(command),
            "push" => self.push(command),
            "settings" => self.settings(command),
            "logs" => self.logs(command),
            "gesture" => self.finger_gesture(command),
            "diff" => self.diff(command),
            "home" => self.gesture("home", "home", "Home"),
            "app-switcher" => self.gesture("app-switcher", "app-switcher", "Opened app switcher"),
            "lock-screen" => self.lock_screen(command.arg(0).unwrap_or("status")),
            "orientation" => self.orientation(command),
            "clipboard" => self.clipboard(command),
            "alert" => self.alert(command),
            "keyboard" => self.keyboard(command.arg(0).unwrap_or("status")),
            "shake" => {
                self.post("/control/shake", b"")?;
                Ok(json!({"action": "shake", "message": "Shook device"}))
            }
            other => Err(AgentError::unsupported(&format!("\"{other}\""))),
        }
    }

    pub(super) fn udid(&self) -> &str {
        &self.lease.simulator.udid
    }

    pub(super) fn post(&self, path: &str, body: &[u8]) -> Result<Vec<u8>, AgentError> {
        Ok(self.host.request(self.udid(), path, Some(body))?)
    }

    pub(super) fn input(&self, event: &Value) -> Result<(), AgentError> {
        self.post("/input", event.to_string().as_bytes()).map(drop)
    }

    pub(super) fn key(&self, hid_usage: u16, pressed: bool) -> Result<(), AgentError> {
        let event = InputEvent::KeyPress { hid_usage, pressed };
        let packet = event.encode().map_err(|e| e.to_string())?;
        self.post("/input", &packet).map(drop)
    }

    pub(super) fn screen(&self) -> Result<Screen, AgentError> {
        let json = self.host.request(self.udid(), "/a11y/snapshot", None)?;
        Ok(Screen::parse(&json)?)
    }

    /// Make the refs of `screen` the ones that the agent's next commands mean.
    pub(super) fn publish(&mut self, screen: &Screen) -> u64 {
        self.state.generation += 1;
        self.state.nodes.clone_from(&screen.nodes);
        self.state.generation
    }

    fn open(&mut self, command: &Command) -> AgentResult {
        self.host.boot(self.udid())?;
        let simulator = &self.lease.simulator;
        let mut reply = json!({
            "session": self.lease.owner.session, "platform": "ios", "target": "mobile",
            "device": simulator.model, "id": simulator.udid, "device_udid": simulator.udid,
            "kind": "simulator", "osVersion": simulator.version,
        });
        let Some(target) = command.arg(0) else {
            return Ok(reply);
        };
        self.state.nodes.clear();
        if target.contains("://") {
            self.host.open_url(self.udid(), target)?;
            return Ok(reply);
        }
        let (bundle_id, name) = self.resolve_app(target)?;
        let relaunch = command.flag("relaunch");
        self.host.launch(self.udid(), &bundle_id, relaunch)?;
        if let Some(url) = command.arg(1) {
            self.host.open_url(self.udid(), url)?;
        }
        self.state.app = Some(bundle_id.clone());
        set(&mut reply, "appName", json!(name));
        set(&mut reply, "appBundleId", json!(bundle_id));
        Ok(reply)
    }

    /// End one app. Ending the whole session belongs to the caller, which owns the lease.
    pub(super) fn close_app(&mut self, target: &str) -> AgentResult {
        let (bundle_id, _) = self.resolve_app(target)?;
        self.state.nodes.clear();
        self.host.terminate(self.udid(), &bundle_id)?;
        Ok(json!({"session": self.lease.owner.session, "appBundleId": bundle_id}))
    }

    /// Accept a bundle ID, or the name below an icon when only one app has it.
    pub(super) fn resolve_app(&self, target: &str) -> Result<(String, String), AgentError> {
        let apps = self.host.apps(self.udid())?;
        let mut named = apps
            .iter()
            .filter(|app| app.name.eq_ignore_ascii_case(target));
        let by_name = named.next().filter(|_| named.next().is_none());
        apps.iter()
            .find(|app| app.bundle_id == target)
            .or(by_name)
            .map(|app| (app.bundle_id.clone(), app.name.clone()))
            .ok_or_else(|| {
                AgentError::new(
                    "APP_NOT_INSTALLED",
                    format!("No single installed app is called {target}. Run apps to list them."),
                )
            })
    }

    fn apps(&self, command: &Command) -> AgentResult {
        let all = command.flags.get("appsFilter").and_then(Value::as_str) == Some("all");
        let apps: Vec<String> = self
            .host
            .apps(self.udid())?
            .into_iter()
            .filter(|app| all || app.user_installed)
            .map(|app| format!("{} ({})", app.name, app.bundle_id))
            .collect();
        Ok(json!({"apps": apps}))
    }

    fn app_state(&self) -> AgentResult {
        let bundle_id = self.screen()?.bundle_id;
        let name = self
            .host
            .apps(self.udid())?
            .into_iter()
            .find(|app| Some(&app.bundle_id) == bundle_id.as_ref())
            .map(|app| app.name);
        Ok(json!({
            "platform": "ios", "appName": name.or_else(|| bundle_id.clone()).unwrap_or_default(),
            "appBundleId": bundle_id, "source": "runner", "state": "runningForeground",
            "surface": "app", "device_udid": self.udid(), "ios_simulator_device_set": null,
        }))
    }

    fn snapshot(&mut self, command: &Command) -> AgentResult {
        let screen = self.screen()?;
        let generation = self.publish(&screen);
        Ok(json!({
            "nodes": screen.to_json(command.flag("snapshotInteractiveOnly")),
            "truncated": false, "appBundleId": screen.bundle_id, "refsGeneration": generation,
        }))
    }

    fn screenshot(&self) -> AgentResult {
        let png = self.host.request(self.udid(), "/screenshot.png", None)?;
        let (width, height) = png_size(&png)
            .ok_or_else(|| "the simulator returned an unreadable screenshot".to_owned())?;
        let id = xsim_simctl::store::generate_uuid_v4_upper()?.to_lowercase();
        self.lease.store_screenshot(id.clone(), png);
        Ok(json!({
            "path": "screen.png", "width": width, "height": height,
            "artifacts": [{"artifactId": id, "field": "path", "fileName": "screen.png",
                "artifactType": "file"}],
        }))
    }

    fn gesture(&self, gesture: &str, action: &str, message: &str) -> AgentResult {
        self.input(&json!({"type": "gesture", "gesture": gesture}))?;
        Ok(json!({"action": action, "message": message}))
    }

    fn back(&mut self, command: &Command) -> AgentResult {
        let before = self.before_change(command)?;
        let mode = command.flags.get("backMode").and_then(Value::as_str);
        self.input(&json!({"type": "gesture", "gesture": "back"}))?;
        let reply = json!({"action": "back", "mode": mode.unwrap_or("in-app"), "message": "Back"});
        Ok(self.changed(command, before, reply))
    }

    fn lock_screen(&self, action: &str) -> AgentResult {
        let mut locked = self.screen()?.locked;
        match action {
            "status" => {}
            "lock" if locked => {}
            "lock" => {
                self.input(&json!({"type": "button", "button": "lock"}))?;
                thread::sleep(HOME_UNLOCK_WAIT);
                locked = self.screen()?.locked;
            }
            "unlock" => {
                // The first press can go to waking the display.
                for _ in 0..UNLOCK_ATTEMPTS {
                    if !locked {
                        break;
                    }
                    self.input(&json!({"type": "gesture", "gesture": "home"}))?;
                    thread::sleep(HOME_UNLOCK_WAIT);
                    locked = self.screen()?.locked;
                }
            }
            _ => {
                return Err(AgentError::invalid(
                    "lock-screen takes lock, unlock or status",
                ));
            }
        }
        let state = if locked { "locked" } else { "unlocked" };
        if action != "status" && !state.starts_with(action) {
            return Err(format!("the screen is still {state}").into());
        }
        Ok(
            json!({"action": "lock-screen", "state": state, "message": format!("Screen is {state}")}),
        )
    }

    fn orientation(&mut self, command: &Command) -> AgentResult {
        let wanted = command
            .arg(0)
            .filter(|name| xsim_serve::DisplayOrientation::from_cli_str(name).is_some())
            .ok_or_else(|| {
                AgentError::invalid(
                    "orientation takes portrait, portrait-upside-down, landscape-left or landscape-right",
                )
            })?;
        self.post("/control/orientation", wanted.as_bytes())?;
        self.state.nodes.clear();
        Ok(json!({"action": "orientation", "orientation": wanted,
            "message": format!("Rotated to {wanted}")}))
    }

    fn clipboard(&self, command: &Command) -> AgentResult {
        match (command.arg(0), command.arg(1)) {
            (Some("read"), None) => {
                let bytes = self.host.request(self.udid(), "/clipboard", None)?;
                Ok(json!({"action": "read", "text": String::from_utf8_lossy(&bytes)}))
            }
            (Some("write"), Some(text)) => {
                self.post("/clipboard", text.as_bytes())?;
                Ok(
                    json!({"action": "write", "textLength": text.chars().count(),
                    "message": "Clipboard updated"}),
                )
            }
            _ => Err(AgentError::invalid("clipboard takes read, or write <text>")),
        }
    }

    fn keyboard(&self, action: &str) -> AgentResult {
        let shown = |mode: &str| -> Result<bool, AgentError> {
            let reply = self.post("/control/keyboard", mode.as_bytes())?;
            let reply: BTreeMap<String, Value> =
                serde_json::from_slice(&reply).map_err(|e| e.to_string())?;
            Ok(reply.get("keyboard").and_then(Value::as_str) == Some("shown"))
        };
        match action {
            "status" | "get" => {
                Ok(json!({"platform": "ios", "action": "status", "visible": shown("get")?}))
            }
            "dismiss" => {
                let was_visible = shown("get")?;
                let visible = was_visible && shown("hide")?;
                Ok(
                    json!({"platform": "ios", "action": "dismiss", "wasVisible": was_visible,
                    "visible": visible, "dismissed": was_visible && !visible}),
                )
            }
            "enter" | "return" => {
                self.key(RETURN_KEY, true)?;
                self.key(RETURN_KEY, false)?;
                Ok(json!({"platform": "ios", "action": "enter", "message": "Pressed Return"}))
            }
            _ => Err(AgentError::invalid(
                "keyboard takes status, dismiss or enter",
            )),
        }
    }
}

/// Width and height from the header of a PNG file.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    let header = png.strip_prefix(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")?;
    let (width, rest) = header.split_first_chunk::<4>()?;
    let height = rest.first_chunk::<4>()?;
    Some((u32::from_be_bytes(*width), u32::from_be_bytes(*height)))
}
