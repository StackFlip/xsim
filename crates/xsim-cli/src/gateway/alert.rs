//! The `alert` command: read, wait for and answer the alert in front, from the app or the system.

use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::agent::{Agent, AgentError, AgentResult, Command};
use super::screen::{Node, Screen, fold};
use super::touch::{MAX_WAIT, millis};

const DEFAULT_WAIT: Duration = Duration::from_secs(10);
/// An alert may still be appearing, or fading out after its button was pressed.
const TRANSITION: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// Buttons that agree, the most limited permission that lets the app go on first.
const AGREE: [&str; 9] = [
    "allow while using app",
    "allow",
    "allow full access",
    "allow once",
    "ok",
    "yes",
    "continue",
    "open",
    "done",
];
const DECLINE: [&str; 10] = [
    "cancel",
    "don't allow",
    "ask app not to track",
    "not now",
    "no",
    "dismiss",
    "close",
    "later",
    "keep only while using",
    "skip",
];

/// The alert in front.
struct Alert<'s> {
    texts: Vec<&'s str>,
    buttons: Vec<&'s Node>,
}

impl<'s> Alert<'s> {
    fn on(screen: &'s Screen) -> Option<Self> {
        let nodes = || screen.nodes.iter().filter(|node| node.alert);
        let buttons: Vec<_> = nodes()
            .filter(|node| node.interactive && !node.editable())
            .collect();
        let texts = nodes()
            .filter(|node| !node.interactive && !node.text().is_empty())
            .map(Node::text)
            .collect();
        (!buttons.is_empty()).then_some(Self { texts, buttons })
    }

    fn labels(&self) -> Vec<&'s str> {
        self.buttons.iter().map(|button| button.text()).collect()
    }

    fn json(&self) -> Value {
        let (title, message) = match self.texts.split_first() {
            Some((title, message)) => (*title, message.join("\n")),
            None => ("", String::new()),
        };
        json!({"title": title, "message": message, "buttons": self.labels()})
    }

    /// The button that agrees or declines, unless that is open to doubt.
    fn button(&self, accept: bool) -> Option<&'s Node> {
        if let [only] = self.buttons.as_slice() {
            return Some(only);
        }
        let name = |button: &Node| fold(button.text()).replace('\u{2019}', "'");
        let named = |wanted: &str| self.buttons.iter().copied().find(|b| name(b) == wanted);
        let words: &[&str] = if accept { &AGREE } else { &DECLINE };
        if let Some(button) = words.iter().find_map(|word| named(word)) {
            return Some(button);
        }
        // "Delete" or "Log Out" next to "Cancel" can only mean to go on.
        let mut others = self
            .buttons
            .iter()
            .copied()
            .filter(|button| !DECLINE.contains(&name(button).as_str()));
        let other = others.next().filter(|_| accept && others.next().is_none());
        other.filter(|_| self.buttons.len() == 2)
    }
}

impl Agent<'_> {
    pub(super) fn alert(&mut self, command: &Command) -> AgentResult {
        match command.arg(0).unwrap_or("get") {
            "get" => {
                let alert = Alert::on(&self.screen()?).map(|alert| alert.json());
                let (status, message) = if alert.is_some() {
                    ("visible", "Alert visible")
                } else {
                    ("none", "No alert visible")
                };
                Ok(
                    json!({"kind": "alertStatus", "platform": "ios", "action": "get",
                    "alert": alert, "status": status, "message": message}),
                )
            }
            "wait" => {
                let limit = command.millis("timeoutMs").unwrap_or(DEFAULT_WAIT);
                let start = Instant::now();
                let screen = self
                    .screen_with_alert(limit.min(MAX_WAIT))?
                    .ok_or_else(|| {
                        AgentError::from("No alert appeared in time".to_owned())
                            .because("alert-wait-timeout")
                    })?;
                Ok(
                    json!({"kind": "alertWait", "platform": "ios", "action": "wait",
                    "alert": Alert::on(&screen).map(|alert| alert.json()),
                    "waitedMs": millis(start.elapsed()), "message": "Alert visible"}),
                )
            }
            "accept" => self.answer_alert(true),
            "dismiss" => self.answer_alert(false),
            _ => Err(AgentError::invalid(
                "alert takes get, wait, accept or dismiss",
            )),
        }
    }

    fn screen_with_alert(&self, limit: Duration) -> Result<Option<Screen>, AgentError> {
        let start = Instant::now();
        loop {
            let screen = self.screen()?;
            if Alert::on(&screen).is_some() {
                return Ok(Some(screen));
            }
            if start.elapsed() >= limit {
                return Ok(None);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn answer_alert(&mut self, accept: bool) -> AgentResult {
        let screen = self.screen_with_alert(TRANSITION)?;
        let alert = screen.as_ref().and_then(Alert::on).ok_or_else(|| {
            AgentError::from("No alert is on the screen".to_owned()).because("alert-not-found")
        })?;
        let action = if accept { "accept" } else { "dismiss" };
        let button = alert.button(accept).ok_or_else(|| {
            let labels = alert.labels().join("\", \"");
            AgentError::from(format!(
                "Cannot tell which button means {action}: \"{labels}\". Press one by its label."
            ))
            .because("alert_button_undecided")
        })?;
        let (x, y) = button.rect.center();
        self.input(&json!({"type": "tap", "x": x, "y": y}))?;
        self.wait_until_answered(&alert.json())?;
        self.state.nodes.clear();
        Ok(
            json!({"kind": "alertHandled", "platform": "ios", "action": action, "handled": true,
            "alert": alert.json(), "button": button.text(), "coordinates": {"x": x, "y": y},
            "message": format!("Pressed \"{}\"", button.text())}),
        )
    }

    /// The next alert may follow at once, so only this one has to be gone.
    fn wait_until_answered(&self, answered: &Value) -> Result<(), AgentError> {
        let start = Instant::now();
        while start.elapsed() < TRANSITION {
            let screen = self.screen()?;
            if Alert::on(&screen).is_none_or(|alert| alert.json() != *answered) {
                return Ok(());
            }
            thread::sleep(POLL_INTERVAL);
        }
        Err(
            AgentError::from("The button was pressed, but the alert is still there".to_owned())
                .because("alert-window-expired"),
        )
    }
}
