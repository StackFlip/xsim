//! Actions initiated by the person using a leased display. No CLI command strings.
use super::simulators::Simulators;
use serde_json::{Value, json};
use std::{fs, io::Write as _, os::unix::fs::OpenOptionsExt as _, time::SystemTime};

#[derive(Debug, Default)]
pub(super) struct Tools {
    pub page: &'static str,
    pub value: String,
    pub shift: bool,
    pub symbols: bool,
    pub notice: String,
    pub pending: Option<(&'static str, String)>,
    permission: &'static str,
}

impl Tools {
    pub fn editing(&self) -> bool {
        matches!(
            self.page,
            "url" | "launch" | "location" | "push" | "clipboard"
        )
    }
    pub fn buttons(&self) -> [&'static str; 9] {
        match self.page {
            "tools" => [
                "url", "launch", "capture", "light", "dark", "size", "shake", "location", "more",
            ],
            "size" => [
                "extra-small",
                "small",
                "medium",
                "large",
                "extra-large",
                "extra-extra-large",
                "accessibility-medium",
                "accessibility-large",
                "accessibility-extra-large",
            ],
            "more" => [
                "push",
                "permission",
                "biometric",
                "clipboard",
                "contrast",
                "relaunch",
                "reset-location",
                "terminate",
                "tools",
            ],
            "permission" => [
                "camera",
                "photos",
                "microphone",
                "location-access",
                "contacts",
                "calendar",
                "motion",
                "reminders",
                "siri",
            ],
            "decision" => [
                "grant", "revoke", "reset", "gap", "gap", "gap", "gap", "gap", "gap",
            ],
            "biometric" => [
                "face-match",
                "face-fail",
                "face-enroll",
                "face-remove",
                "touch-match",
                "touch-fail",
                "touch-enroll",
                "touch-remove",
                "more",
            ],
            "contrast" => [
                "enabled", "disabled", "more", "gap", "gap", "gap", "gap", "gap", "gap",
            ],
            "confirm" => [
                "terminate-now",
                "back",
                "gap",
                "gap",
                "gap",
                "gap",
                "gap",
                "gap",
                "gap",
            ],
            _ => [
                "landscape_left",
                "portrait",
                "landscape_right",
                "app_switcher",
                "home",
                "lock",
                "volume_down",
                "toggle_keyboard",
                "volume_up",
            ],
        }
    }
    pub fn rows(&self) -> [&'static str; 4] {
        if self.symbols {
            ["1234567890", "-/:;()$&@?", ".,#!'[]{}%", "_+~=*|<>^~"]
        } else if self.shift {
            ["1234567890", "QWERTYUIOP", "ASDFGHJKL:", "ZXCVBNM./-"]
        } else {
            ["1234567890", "qwertyuiop", "asdfghjkl:", "zxcvbnm./-"]
        }
    }
    pub fn drawing(&self) -> Value {
        json!({"page":self.page,"text":self.value,"notice":self.notice,"buttons":self.buttons(),
            "rows":self.rows(),"editing":self.editing(),"permission":self.permission,"symbols":self.symbols})
    }
    pub fn change(&mut self, page: &'static str) {
        self.page = page;
        self.value.clear();
        self.notice.clear();
        self.shift = false;
        self.symbols = false;
    }
    pub fn edit(&mut self, name: &str) {
        self.notice.clear();
        match name {
            "shift" => {
                self.shift = !self.shift;
                self.symbols = false;
            }
            "symbols" => self.symbols = !self.symbols,
            "delete" => {
                self.value.pop();
            }
            "clear" => self.value.clear(),
            "submit" if !self.value.trim().is_empty() => self.queue(self.page, self.value.clone()),
            "submit" => self.notice = "Enter a value first".into(),
            _ if self.value.len() < 1024 => {
                if let Some(ch) = name
                    .strip_prefix("key")
                    .and_then(|v| v.parse::<usize>().ok())
                    .and_then(|i| self.rows().get(i / 10)?.chars().nth(i % 10))
                {
                    self.value.push(ch);
                    self.shift = false;
                } else if name == "space" {
                    self.value.push(' ');
                }
            }
            _ => self.notice = "Input is full".into(),
        }
    }
    pub fn keyboard(&mut self, packet: &[u8]) {
        let Some((&tag, body)) = packet.split_first() else {
            return;
        };
        let Ok(v) = serde_json::from_slice::<Value>(body) else {
            return;
        };
        if tag == 8 {
            if let Some(text) = v.get("text").and_then(Value::as_str) {
                for ch in text.chars().filter(|c| !c.is_control()) {
                    if self.value.len() + ch.len_utf8() <= 1024 {
                        self.value.push(ch);
                    }
                }
            }
            return;
        }
        let Some(key) = v.get("usage").and_then(Value::as_u64) else {
            return;
        };
        let down = v.get("type").and_then(Value::as_str) == Some("down");
        if matches!(key, 225 | 229) {
            self.shift = down;
            return;
        }
        if !down {
            return;
        }
        match key {
            40 => self.edit("submit"),
            41 => self.change("tools"),
            42 => self.edit("delete"),
            4..=56 if self.value.len() < 1024 => {
                let keys = if self.shift {
                    "ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%^&*()     _+{}| :\"~<>?"
                } else {
                    "abcdefghijklmnopqrstuvwxyz1234567890     -=[]\\ ;'`,./"
                };
                if let Some(c) = usize::try_from(key - 4)
                    .ok()
                    .and_then(|i| keys.chars().nth(i))
                {
                    self.value.push(c);
                }
            }
            _ => {}
        }
    }
    pub fn act(&mut self, name: &'static str) {
        match name {
            "back" => self.change(match self.page {
                "tools" => "",
                "decision" => "permission",
                "biometric" | "contrast" | "confirm" | "permission" | "clipboard" | "push" => {
                    "more"
                }
                _ => "tools",
            }),
            "tools" | "more" | "size" | "permission" | "biometric" | "contrast" | "launch"
            | "location" | "url" | "clipboard" | "push" => self.change(name),
            "terminate" => self.change("confirm"),
            _ if self.page == "permission" => {
                self.permission = if name == "location-access" {
                    "location"
                } else {
                    name
                };
                self.change("decision");
            }
            _ if self.page == "decision" => self.queue(name, self.permission.to_owned()),
            _ if self.editing() => self.edit(name),
            _ => self.queue(name, String::new()),
        }
    }
    fn queue(&mut self, name: &'static str, arg: String) {
        self.pending = Some((name, arg));
        self.notice = "Working…".into();
    }
}

fn foreground(host: &dyn Simulators, id: &str) -> Result<String, String> {
    let v: Value = serde_json::from_slice(&host.request(id, "/foreground", None)?)
        .map_err(|_| "No foreground app")?;
    let bundle = v
        .get("bundleId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "com.apple.springboard")
        .ok_or("Open an app first")?;
    Ok(bundle.to_owned())
}
fn capture(host: &dyn Simulators, id: &str) -> Result<(), String> {
    let bytes = host.request(id, "/screenshot.png", None)?;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("Missing image".into());
    }
    let path =
        std::path::PathBuf::from(std::env::var_os("HOME").ok_or("No home")?).join("Pictures/xsim");
    fs::create_dir_all(&path).map_err(|_| "Save failed")?;
    let t = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| "Clock")?
        .as_millis();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path.join(format!("xsim-{t}.png")))
        .map_err(|_| "Save failed")?;
    file.write_all(&bytes).map_err(|_| "Save failed".into())
}

pub(super) fn perform(
    host: &dyn Simulators,
    id: &str,
    name: &str,
    input: &str,
) -> Result<(), String> {
    let run = |args: &[&str]| host.simctl(args, None).map(drop);
    match name {
        "light" | "dark" => run(&["ui", id, "appearance", name]),
        "enabled" | "disabled" => run(&["ui", id, "increase_contrast", name]),
        "small"
        | "extra-small"
        | "medium"
        | "large"
        | "extra-large"
        | "extra-extra-large"
        | "accessibility-medium"
        | "accessibility-large"
        | "accessibility-extra-large" => run(&["ui", id, "content_size", name]),
        "url"
            if input.split_once(':').is_some_and(|(s, t)| {
                !t.is_empty()
                    && s.starts_with(|c: char| c.is_ascii_alphabetic())
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
            }) =>
        {
            host.open_url(id, input)
        }
        "launch" if !input.starts_with('-') => host.launch(id, input, false),
        "capture" => capture(host, id),
        "shake" => host.request(id, "/control/shake", Some(b"")).map(drop),
        "clipboard" => host
            .request(id, "/clipboard", Some(input.as_bytes()))
            .map(drop),
        "location" => {
            let (lat, lon) = input.split_once(',').ok_or("Coordinates")?;
            let valid = |s: &str, max: f64| s.trim().parse::<f64>().is_ok_and(|n| n.abs() <= max);
            if !valid(lat, 90.0) || !valid(lon, 180.0) {
                return Err("Coordinates".into());
            }
            run(&[
                "location",
                id,
                "set",
                &format!("{},{}", lat.trim(), lon.trim()),
            ])
        }
        "reset-location" => run(&["location", id, "clear"]),
        "relaunch" => host.launch(id, &foreground(host, id)?, true),
        "terminate-now" => host.terminate(id, &foreground(host, id)?),
        "grant" | "revoke" | "reset" => run(&["privacy", id, name, input, &foreground(host, id)?]),
        "push" => host
            .simctl(
                &["push", id, &foreground(host, id)?, "-"],
                Some(&json!({"aps":{"alert":input}}).to_string()),
            )
            .map(drop),
        _ => {
            let (kind, action) = name.split_once('-').ok_or("Unknown control")?;
            if !matches!(kind, "face" | "touch") {
                return Err("Unknown control".into());
            }
            let arg = match action {
                "match" => "match",
                "fail" => "nonmatch",
                "enroll" => "enroll",
                "remove" => "unenroll",
                _ => return Err("Unknown control".into()),
            };
            run(&["biometric", id, arg, "--type", kind])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pure_touch_url_keyboard_queues_only_on_submit() {
        let mut t = Tools::default();
        t.change("url");
        for key in [
            "key20", "key30", "key27", "key29", "key38", "key38", "key18", "key19",
        ] {
            t.act(key);
        }
        assert!(t.pending.is_none());
        assert_eq!(t.value, "azk://op");
        t.act("submit");
        assert_eq!(t.pending.take(), Some(("url", "azk://op".to_owned())));
        t.act("back");
        assert!(t.value.is_empty());
    }
}
