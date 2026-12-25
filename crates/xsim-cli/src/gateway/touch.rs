//! Commands that touch the screen or type, and the check that the screen came to rest.

use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::agent::{Agent, AgentError, AgentResult, Command, set};
use super::screen::{Node, Rect, Screen, Selector, parse_ref, ref_name};

const LEFT_COMMAND_KEY: u16 = 0xE3;
const A_KEY: u16 = 0x04;
const DELETE_KEY: u16 = 0x2A;
const FOCUS_WAIT: Duration = Duration::from_millis(350);
const DOUBLE_TAP_GAP: Duration = Duration::from_millis(60);
const DEFAULT_LONG_PRESS_MS: u64 = 800;
const MAX_HOLD_MS: u64 = 5000;
const MAX_REPEATS: u64 = 20;
const MAX_PAUSE: Duration = Duration::from_secs(5);
const SWIPE_MS: u64 = 120;
const SCROLL_MS: u64 = 300;
/// Share of the screen that one scroll covers.
const SCROLL_AMOUNT: f64 = 0.6;
const MAX_SCROLL_AMOUNT: f64 = 0.8;
const DEFAULT_PASSES: u64 = 10;
const MAX_PASSES: u64 = 30;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const SETTLE_QUIET: Duration = Duration::from_millis(500);
const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Longer waits would outlive the client's own request.
pub(super) const MAX_WAIT: Duration = Duration::from_mins(1);
const MAX_DIFF_LINES: usize = 40;
/// How long `--verify` waits for the screen to show the effect of an action.
const VERIFY_QUIET: Duration = Duration::from_millis(200);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(2);

/// A place on the screen, in points.
pub(super) type Point = (f64, f64);

/// Where a command acts, and how its result names that place.
pub(super) struct Target {
    pub point: Point,
    reply: Value,
    editable: bool,
}

impl Target {
    fn of_node(node: &Node, mut reply: Value) -> Self {
        let (x, y) = node.rect.center();
        set(&mut reply, "x", json!(x));
        set(&mut reply, "y", json!(y));
        set(&mut reply, "refLabel", json!(node.text()));
        Self {
            point: (x, y),
            reply,
            editable: node.editable(),
        }
    }

    /// The reply, with a line for people about what was done to which element.
    fn done(mut self, verb: &str) -> Value {
        let (x, y) = self.point;
        let name = match self.reply.get("refLabel").and_then(Value::as_str) {
            Some(label) if !label.is_empty() => format!(" \"{label}\""),
            _ => String::new(),
        };
        let message = format!("{verb}{name} at ({x:.0}, {y:.0})");
        set(&mut self.reply, "message", json!(message));
        self.reply
    }
}

/// How the screen came to rest after an action.
pub(super) struct Rest {
    pub screen: Screen,
    pub settled: bool,
    pub waited: Duration,
    pub captures: u32,
}

impl Agent<'_> {
    /// Look up a ref on the present screen, so that it still works after the element moved.
    pub(super) fn node_of_ref<'s>(
        &self,
        text: &str,
        screen: &'s Screen,
    ) -> Result<(usize, &'s Node), AgentError> {
        let (index, pin) = parse_ref(text)
            .ok_or_else(|| AgentError::invalid(format!("{text} is not an element ref")))?;
        let stale = || {
            AgentError::new(
                "ELEMENT_NOT_FOUND",
                format!("{text} is not on the screen any more. Run snapshot -i for new refs."),
            )
            .because("stale_ref")
        };
        if pin.is_some_and(|pin| pin != self.state.generation) {
            return Err(stale());
        }
        let known = self.state.nodes.get(index).ok_or_else(stale)?;
        screen.find_again(known).ok_or_else(stale)
    }

    /// Resolve `x y`, `@e4` or a selector from the first arguments, and return the others.
    pub(super) fn target<'c>(
        &self,
        args: &'c [String],
    ) -> Result<(Target, &'c [String]), AgentError> {
        if let [x, y, rest @ ..] = args
            && let (Ok(x), Ok(y)) = (x.parse::<f64>(), y.parse::<f64>())
        {
            let point = on_screen((x, y), self.screen()?.bounds())?;
            let reply = json!({"targetKind": "point", "x": x, "y": y});
            let target = Target {
                point,
                reply,
                editable: true,
            };
            return Ok((target, rest));
        }
        let [first, rest @ ..] = args else {
            return Err(AgentError::invalid(
                "Pass coordinates, an element ref or a selector",
            ));
        };
        let screen = self.screen()?;
        let (node, reply) = if first.starts_with('@') {
            let (_, node) = self.node_of_ref(first, &screen)?;
            let name = first.trim_start_matches('@');
            (node, json!({"targetKind": "ref", "ref": name}))
        } else {
            let (_, node) = screen.select_one(&Selector::parse(first)?)?;
            (node, json!({"targetKind": "selector", "selector": first}))
        };
        let target = Target::of_node(node, reply);
        on_screen(target.point, screen.bounds()).map_err(|_| {
            AgentError::from(format!(
                "{first} is outside the screen. Scroll to it first."
            ))
        })?;
        Ok((target, rest))
    }

    fn tap(&self, (x, y): Point) -> Result<(), AgentError> {
        self.input(&json!({"type": "tap", "x": x, "y": y}))
    }

    fn hold(&self, point: Point, ms: u64) -> Result<(), AgentError> {
        self.drag(point, point, ms.min(MAX_HOLD_MS))
    }

    fn drag(&self, from: Point, to: Point, ms: u64) -> Result<(), AgentError> {
        self.input(&json!({"type": "swipe", "from_x": from.0, "from_y": from.1,
            "to_x": to.0, "to_y": to.1, "duration_ms": ms}))
    }

    pub(super) fn press(&mut self, command: &Command) -> AgentResult {
        let before = self.before_change(command)?;
        let (target, rest) = self.target(&command.positionals)?;
        no_more(rest)?;
        self.tap_target(command, target.point)?;
        Ok(self.changed(command, before, target.done("Tapped")))
    }

    pub(super) fn tap_target(&self, command: &Command, point: Point) -> Result<(), AgentError> {
        let hold = command.millis("holdMs");
        repeat(command, "intervalMs", |_| {
            if let Some(hold) = hold {
                return self.hold(point, millis(hold));
            }
            if command.flag("doubleTap") {
                self.tap(point)?;
                thread::sleep(DOUBLE_TAP_GAP);
            }
            self.tap(point)
        })
    }

    pub(super) fn long_press(&mut self, command: &Command) -> AgentResult {
        let before = self.before_change(command)?;
        let (mut target, rest) = self.target(&command.positionals)?;
        let ms = match rest {
            [] => command
                .millis("durationMs")
                .map_or(DEFAULT_LONG_PRESS_MS, millis),
            [ms] => ms
                .parse()
                .map_err(|_| AgentError::invalid(format!("{ms} is not a duration")))?,
            _ => return no_more(rest).map(|()| Value::Null),
        };
        self.hold(target.point, ms)?;
        set(&mut target.reply, "gesture", json!("longpress"));
        set(&mut target.reply, "durationMs", json!(ms));
        Ok(self.changed(command, before, target.done("Long pressed")))
    }

    /// Replace the text of a field.
    pub(super) fn fill(&mut self, command: &Command) -> AgentResult {
        let before = self.before_change(command)?;
        let (mut target, rest) = self.target(&command.positionals)?;
        if rest.is_empty() {
            return Err(AgentError::invalid("fill needs the new text"));
        }
        if !target.editable {
            return Err("this element is not a text field".to_owned().into());
        }
        let text = rest.join(" ");
        self.replace_text(target.point, &text)?;
        set(&mut target.reply, "text", json!(text));
        Ok(self.changed(command, before, target.done("Filled")))
    }

    pub(super) fn replace_text(&self, point: Point, text: &str) -> Result<(), AgentError> {
        self.tap(point)?;
        thread::sleep(FOCUS_WAIT);
        self.key(LEFT_COMMAND_KEY, true)?;
        let selected = self.key(A_KEY, true).and_then(|()| self.key(A_KEY, false));
        // A modifier that stays down would turn the next letters into shortcuts.
        self.key(LEFT_COMMAND_KEY, false)?;
        selected?;
        if text.is_empty() {
            self.key(DELETE_KEY, true)?;
            return self.key(DELETE_KEY, false);
        }
        self.enter_text(text)
    }

    pub(super) fn enter_text(&self, text: &str) -> Result<(), AgentError> {
        self.input(&json!({"type": "text", "text": text}))
    }

    pub(super) fn type_text(&self, command: &Command) -> AgentResult {
        let text = command.positionals.join(" ");
        if text.is_empty() {
            return Err(AgentError::invalid("type needs text"));
        }
        self.enter_text(&text)?;
        Ok(json!({"text": text, "message": format!("Typed {} characters", text.chars().count())}))
    }

    pub(super) fn swipe(&mut self, command: &Command) -> AgentResult {
        let point = |name: &str| {
            let point = command.input.get(name)?;
            Some((point.get("x")?.as_f64()?, point.get("y")?.as_f64()?))
        };
        let (Some(from), Some(to)) = (point("from"), point("to")) else {
            return Err(AgentError::invalid("swipe needs x1 y1 x2 y2"));
        };
        let before = self.before_change(command)?;
        let bounds = self.screen()?.bounds();
        let (from, to) = (on_screen(from, bounds)?, on_screen(to, bounds)?);
        let ping_pong = command.flags.get("pattern").and_then(Value::as_str) == Some("ping-pong");
        repeat(command, "pauseMs", |pass| {
            if ping_pong && pass % 2 == 1 {
                self.drag(to, from, SWIPE_MS)
            } else {
                self.drag(from, to, SWIPE_MS)
            }
        })?;
        let reply = json!({"from": {"x": from.0, "y": from.1}, "to": {"x": to.0, "y": to.1},
            "message": "Swiped"});
        Ok(self.changed(command, before, reply))
    }

    pub(super) fn scroll(&mut self, command: &Command) -> AgentResult {
        let before = self.before_change(command)?;
        let asked = command.arg(0).unwrap_or("down");
        let (direction, edge) = match asked {
            "top" => ("up", true),
            "bottom" => ("down", true),
            "up" | "down" | "left" | "right" => (asked, false),
            _ => {
                return Err(AgentError::invalid(
                    "scroll takes up, down, left, right, top or bottom",
                ));
            }
        };
        let screen = self.screen()?;
        let (from, to) = scroll_path(command, direction, screen.bounds())?;
        let ms = command.millis("durationMs").map_or(SCROLL_MS, millis);
        let until = command.flags.get("until").and_then(Value::as_str);
        let mut reply = json!({"direction": direction, "message": format!("Scrolled {asked}")});
        if !edge && until.is_none() {
            self.drag(from, to, ms)?;
            return Ok(self.changed(command, before, reply));
        }
        let selector = until.map(Selector::parse).transpose()?;
        let passes = self.scroll_until(command, screen, selector.as_ref(), || {
            self.drag(from, to, ms)
        })?;
        set(&mut reply, "passes", json!(passes));
        match until {
            Some(text) => set(&mut reply, "until", json!(text)),
            None => set(&mut reply, "edge", json!(asked)),
        }
        Ok(self.changed(command, before, reply))
    }

    /// Scroll until `wanted` is visible, or without it until nothing moves any more.
    fn scroll_until(
        &self,
        command: &Command,
        mut screen: Screen,
        wanted: Option<&Selector>,
        pass: impl Fn() -> Result<(), AgentError>,
    ) -> Result<u64, AgentError> {
        let limit = command
            .flags
            .get("maxPasses")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_PASSES)
            .min(MAX_PASSES);
        let found = |screen: &Screen| {
            wanted.is_some_and(|selector| {
                let matches = screen.select(selector);
                matches.iter().any(|(_, node)| screen.visible(node))
            })
        };
        for passes in 0..limit {
            if found(&screen) {
                return Ok(passes);
            }
            pass()?;
            let rest = self.rest(POLL_INTERVAL * 2, SETTLE_TIMEOUT)?;
            let moved = rest.screen.nodes != screen.nodes;
            screen = rest.screen;
            if !moved && wanted.is_none() {
                return Ok(passes + 1);
            }
            if !moved {
                break;
            }
        }
        if wanted.is_none() || found(&screen) {
            return Ok(limit);
        }
        Err(AgentError::new(
            "ELEMENT_NOT_FOUND",
            "The end of the content was reached and nothing matches",
        ))
    }

    /// Capture until the screen stays the same for `quiet`.
    pub(super) fn rest(&self, quiet: Duration, timeout: Duration) -> Result<Rest, AgentError> {
        let start = Instant::now();
        let mut screen = self.screen()?;
        let (mut since, mut captures) = (Instant::now(), 1);
        loop {
            let settled = since.elapsed() >= quiet;
            if settled || start.elapsed() >= timeout.min(MAX_WAIT) {
                return Ok(Rest {
                    screen,
                    settled,
                    waited: start.elapsed(),
                    captures,
                });
            }
            thread::sleep(POLL_INTERVAL);
            let next = self.screen()?;
            captures += 1;
            if next.nodes != screen.nodes {
                since = Instant::now();
            }
            screen = next;
        }
    }

    /// The screen before an action, when the agent wants to know what it changed.
    pub(super) fn before_change(&self, command: &Command) -> Result<Option<Screen>, AgentError> {
        (command.flag("settle") || command.flag("verify"))
            .then(|| self.screen())
            .transpose()
    }

    /// Add what changed to the result of an action. Failing here must not fail the action.
    pub(super) fn changed(
        &mut self,
        command: &Command,
        before: Option<Screen>,
        mut reply: Value,
    ) -> Value {
        let Some(before) = before else {
            return reply;
        };
        let mut seen = None;
        if command.flag("settle") {
            let settle = self.settle(command, &before, &mut seen);
            set(&mut reply, "settle", settle);
        }
        if command.flag("verify") {
            let after = seen.map_or_else(
                || Ok(self.rest(VERIFY_QUIET, VERIFY_TIMEOUT)?.screen),
                Ok::<_, AgentError>,
            );
            match after {
                Ok(after) => set(&mut reply, "evidence", evidence(&before, &after)),
                Err(error) => set(&mut reply, "hint", json!(error.message)),
            }
        }
        reply
    }

    fn settle(&mut self, command: &Command, before: &Screen, seen: &mut Option<Screen>) -> Value {
        let quiet = command.millis("settleQuietMs").unwrap_or(SETTLE_QUIET);
        let timeout = command.millis("timeoutMs").unwrap_or(SETTLE_TIMEOUT);
        let mut settle = match self.rest(quiet, timeout) {
            Ok(rest) if rest.settled => {
                let generation = self.publish(&rest.screen);
                let mut settle = changes(before, &rest.screen);
                set(&mut settle, "refsGeneration", json!(generation));
                set(&mut settle, "waitedMs", json!(millis(rest.waited)));
                set(&mut settle, "captures", json!(rest.captures));
                *seen = Some(rest.screen);
                settle
            }
            Ok(rest) => json!({"waitedMs": millis(rest.waited), "captures": rest.captures,
                "hint": "The screen is still changing. Run snapshot -i."}),
            Err(error) => json!({"waitedMs": 0, "captures": 0, "hint": error.message}),
        };
        let settled = settle.get("refsGeneration").is_some();
        set(&mut settle, "settled", json!(settled));
        set(&mut settle, "quietMs", json!(millis(quiet)));
        set(&mut settle, "timeoutMs", json!(millis(timeout)));
        settle
    }

    /// `diff snapshot`: what changed since the last snapshot the agent received.
    pub(super) fn diff(&mut self, command: &Command) -> AgentResult {
        if command.arg(0) != Some("snapshot") {
            return Err(AgentError::invalid(
                "diff takes snapshot, or screenshot --baseline <path>",
            ));
        }
        let interactive_only = command.flag("snapshotInteractiveOnly");
        let before = std::mem::take(&mut self.state.nodes);
        let screen = self.screen()?;
        let generation = self.publish(&screen);
        let first = before.is_empty();
        let before = if first { &screen.nodes } else { &before };
        let mut reply = diff(before, &screen.nodes, interactive_only);
        set(&mut reply, "mode", json!("snapshot"));
        set(&mut reply, "baselineInitialized", json!(first));
        set(&mut reply, "refsGeneration", json!(generation));
        if reply.get("truncated").is_some() {
            let warning = "Only the first changes are listed. Run snapshot for the whole screen.";
            set(&mut reply, "warnings", json!([warning]));
        }
        Ok(reply)
    }
}

/// A short proof of what an action did, without the elements themselves.
fn evidence(before: &Screen, after: &Screen) -> Value {
    let digest = |screen: &Screen| {
        let mut lines: Vec<String> = screen.nodes.iter().map(describe).collect();
        lines.sort_unstable();
        let mut hasher = DefaultHasher::new();
        (&screen.bundle_id, lines).hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    };
    let controls = after.nodes.iter().filter(|node| node.interactive).count();
    let mut proof = json!({"nodeCount": after.nodes.len(), "interactiveNodeCount": controls,
        "digest": digest(after), "changedFromBefore": digest(after) != digest(before)});
    if let Some(app) = &after.bundle_id {
        set(&mut proof, "foregroundApp", json!(app));
    }
    proof
}

fn no_more(rest: &[String]) -> Result<(), AgentError> {
    rest.first().map_or(Ok(()), |extra| {
        Err(AgentError::invalid(format!(
            "Unexpected argument {extra}. Quote a selector that has spaces."
        )))
    })
}

pub(super) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn on_screen((x, y): Point, bounds: Rect) -> Result<Point, AgentError> {
    let inside = (0.0..bounds.width).contains(&x) && (0.0..bounds.height).contains(&y);
    inside.then_some((x, y)).ok_or_else(|| {
        AgentError::invalid(format!(
            "({x}, {y}) is outside the screen, which is {} by {} points",
            bounds.width, bounds.height
        ))
    })
}

pub(super) fn repeat(
    command: &Command,
    pause: &str,
    mut action: impl FnMut(u64) -> Result<(), AgentError>,
) -> Result<(), AgentError> {
    let count = command.flags.get("count").and_then(Value::as_u64);
    let count = count.unwrap_or(1);
    if !(1..=MAX_REPEATS).contains(&count) {
        return Err(AgentError::invalid(format!(
            "--count is 1 to {MAX_REPEATS}"
        )));
    }
    let pause = command.millis(pause).unwrap_or_default().min(MAX_PAUSE);
    for pass in 0..count {
        if pass > 0 {
            thread::sleep(pause);
        }
        action(pass)?;
    }
    Ok(())
}

/// Finger path through the middle of the screen. Scrolling down moves the finger up.
fn scroll_path(
    command: &Command,
    direction: &str,
    bounds: Rect,
) -> Result<(Point, Point), AgentError> {
    let horizontal = matches!(direction, "left" | "right");
    let length = if horizontal {
        bounds.width
    } else {
        bounds.height
    };
    let amount = match (
        command.flags.get("pixels").and_then(Value::as_f64),
        command.arg(1),
    ) {
        (Some(points), _) => points / length,
        (None, Some(text)) => text
            .parse()
            .map_err(|_| AgentError::invalid(format!("{text} is not a scroll amount")))?,
        (None, None) => SCROLL_AMOUNT,
    };
    if !(amount > 0.0 && amount.is_finite()) {
        return Err(AgentError::invalid("The scroll amount has to be positive"));
    }
    let half = length * amount.min(MAX_SCROLL_AMOUNT) / 2.0;
    let half = if matches!(direction, "up" | "left") {
        -half
    } else {
        half
    };
    let (x, y) = bounds.center();
    Ok(if horizontal {
        ((x + half, y), (x - half, y))
    } else {
        ((x, y + half), (x, y - half))
    })
}

fn describe(node: &Node) -> String {
    let value = node.value.as_deref().filter(|v| *v != node.label);
    let value = value.map_or_else(String::new, |v| format!(" value=\"{v}\""));
    format!("[{}] \"{}\"{value}", node.role, node.label)
}

/// New and gone elements. With `interactive_only`, plain text does not count.
fn diff(before: &[Node], after: &[Node], interactive_only: bool) -> Value {
    let counts = |node: &&Node| !interactive_only || node.interactive;
    let mut gone: Vec<String> = before.iter().filter(counts).map(describe).collect();
    let mut lines = Vec::new();
    let mut unchanged = 0;
    for (index, node) in after.iter().enumerate().filter(|(_, node)| counts(node)) {
        let text = describe(node);
        if let Some(position) = gone.iter().position(|old| *old == text) {
            gone.remove(position);
            unchanged += 1;
        } else {
            let name = ref_name(index);
            lines.push(json!({"kind": "added", "text": format!("@{name} {text}"), "ref": name}));
        }
    }
    let (additions, removals) = (lines.len(), gone.len());
    lines.extend(
        gone.iter()
            .map(|text| json!({"kind": "removed", "text": text})),
    );
    let mut diff = json!({"summary": {"additions": additions, "removals": removals,
        "unchanged": unchanged}});
    if lines.len() > MAX_DIFF_LINES {
        lines.truncate(MAX_DIFF_LINES);
        set(&mut diff, "truncated", json!(true));
    }
    set(&mut diff, "lines", json!(lines));
    diff
}

/// What an action changed, or the controls that are still there.
fn changes(before: &Screen, after: &Screen) -> Value {
    let diff = diff(&before.nodes, &after.nodes, false);
    let additions = diff.pointer("/summary/additions").and_then(Value::as_u64);
    let mut settle = json!({"diff": diff});
    if additions == Some(0) {
        let tail: Vec<Value> = after
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.interactive && after.visible(node))
            .take(MAX_DIFF_LINES)
            .map(|(i, node)| json!({"ref": ref_name(i), "role": node.role, "label": node.label}))
            .collect();
        set(&mut settle, "tail", json!(tail));
    }
    settle
}
