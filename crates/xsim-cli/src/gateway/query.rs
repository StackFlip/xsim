//! Commands that read the screen: `get`, `is`, `find` and `wait`.

use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::agent::{Agent, AgentError, AgentResult, Command, set};
use super::screen::{Node, Screen, Selector, fold, only, ref_name};
use super::touch::{MAX_WAIT, millis};

const DEFAULT_WAIT: Duration = Duration::from_secs(10);
const DEFAULT_QUIET: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(200);
const LOCATORS: [&str; 5] = ["text", "label", "value", "role", "id"];
const FIND_ACTIONS: [&str; 7] = ["click", "fill", "type", "get", "exists", "wait", "list"];

/// What `wait` looks for.
enum Condition {
    Text(String),
    Present(Selector),
    Absent(Selector),
    Ref(String),
}

impl Agent<'_> {
    fn node_for<'s>(
        &self,
        target: &str,
        screen: &'s Screen,
    ) -> Result<(usize, &'s Node), AgentError> {
        if target.starts_with('@') {
            self.node_of_ref(target, screen)
        } else {
            screen.select_one(&Selector::parse(target)?)
        }
    }

    pub(super) fn get(&mut self, command: &Command) -> AgentResult {
        let [what, target] = command.positionals.as_slice() else {
            return Err(AgentError::invalid("get takes text or attrs, and a target"));
        };
        let screen = self.screen()?;
        let (index, node) = self.node_for(target, &screen)?;
        let mut reply = match what.as_str() {
            "text" => json!({"text": node.text()}),
            "attrs" => json!({"node": screen.node_json(index, node)}),
            _ => return Err(AgentError::invalid("get takes text or attrs, and a target")),
        };
        if target.starts_with('@') {
            set(&mut reply, "ref", json!(target.trim_start_matches('@')));
        } else {
            set(&mut reply, "selector", json!(target));
        }
        Ok(reply)
    }

    pub(super) fn is(&self, command: &Command) -> AgentResult {
        let [predicate, target, expected @ ..] = command.positionals.as_slice() else {
            return Err(AgentError::invalid("is takes a predicate and a selector"));
        };
        let screen = self.screen()?;
        let selector = Selector::parse(target)?;
        let matches = screen.select(&selector);
        let state = |flag: &str| {
            let (_, node) = only(&matches)?;
            Ok::<_, AgentError>(screen.has(node, &Selector::parse(flag)?))
        };
        let pass = match predicate.as_str() {
            "exists" => !matches.is_empty(),
            "absent" => matches.is_empty(),
            "hidden" => matches.iter().all(|(_, node)| !screen.visible(node)),
            "visible" => matches.iter().any(|(_, node)| screen.visible(node)),
            "editable" | "selected" | "checked" | "enabled" | "hittable" => state(predicate)?,
            "text" => {
                let (_, node) = only(&matches)?;
                fold(node.text()) == fold(&expected.join(" "))
            }
            _ => {
                return Err(AgentError::invalid(format!(
                    "xsim cannot check \"{predicate}\""
                )));
            }
        };
        if !pass {
            return Err(AgentError::from(format!("{target} is not {predicate}"))
                .because("predicate_failed"));
        }
        Ok(json!({"predicate": predicate, "pass": true, "selector": target}))
    }

    pub(super) fn find(&mut self, command: &Command) -> AgentResult {
        let (locator, args) = match command.positionals.as_slice() {
            [first, rest @ ..]
                if LOCATORS.contains(&first.as_str())
                    && rest
                        .first()
                        .is_some_and(|next| !FIND_ACTIONS.contains(&next.as_str())) =>
            {
                (first.as_str(), rest)
            }
            all => ("any", all),
        };
        let [query, action @ ..] = args else {
            return Err(AgentError::invalid("find needs something to look for"));
        };
        let (action, value) = action
            .split_first()
            .map_or(("click", &[][..]), |(action, value)| {
                (action.as_str(), value)
            });
        if !FIND_ACTIONS.contains(&action) {
            return Err(AgentError::invalid(format!("find cannot \"{action}\"")));
        }
        let start = Instant::now();
        let mut screen = self.screen()?;
        if action == "wait" {
            let limit = command.millis("timeoutMs").unwrap_or(DEFAULT_WAIT);
            while search(&screen, locator, query).is_empty()
                && start.elapsed() < limit.min(MAX_WAIT)
            {
                thread::sleep(POLL_INTERVAL);
                screen = self.screen()?;
            }
        }
        let matches = search(&screen, locator, query);
        let mut reply = json!({"locator": locator, "query": query});
        if action == "list" {
            set(&mut reply, "matches", matches
                .iter()
                .map(|(i, node)| json!({"ref": ref_name(*i), "node": screen.node_json(*i, node)}))
                .collect());
            set(&mut reply, "refsGeneration", json!(self.publish(&screen)));
            return Ok(reply);
        }
        let picked = if command.flag("findFirst") {
            matches.first().copied()
        } else if command.flag("findLast") {
            matches.last().copied()
        } else {
            None
        };
        let (index, node) = picked.map_or_else(|| only(&matches), Ok)?;
        set(&mut reply, "ref", json!(ref_name(index)));
        self.act_on_found(command, action, value, node, &mut reply)?;
        if matches!(action, "get" | "exists" | "wait") {
            set(&mut reply, "found", json!(true));
            set(&mut reply, "waitedMs", json!(millis(start.elapsed())));
            set(&mut reply, "refsGeneration", json!(self.publish(&screen)));
        }
        Ok(reply)
    }

    fn act_on_found(
        &self,
        command: &Command,
        action: &str,
        value: &[String],
        node: &Node,
        reply: &mut Value,
    ) -> Result<(), AgentError> {
        let point = node.rect.center();
        match action {
            "click" => self.tap_target(command, point)?,
            "fill" | "type" if value.is_empty() => {
                return Err(AgentError::invalid(format!("find {action} needs text")));
            }
            "fill" => self.replace_text(point, &value.join(" "))?,
            "type" => {
                self.tap_target(command, point)?;
                self.enter_text(&value.join(" "))?;
            }
            "get" => set(reply, "text", json!(node.text())),
            _ => return Ok(()),
        }
        set(reply, "x", json!(point.0));
        set(reply, "y", json!(point.1));
        Ok(())
    }

    pub(super) fn wait(&self, command: &Command) -> AgentResult {
        // The client repeats a trailing timeout as an option.
        let timeout = command.millis("timeoutMs");
        let args = match command.positionals.as_slice() {
            [args @ .., last] if timeout.is_some() && last.parse::<u64>().is_ok() => args,
            args => args,
        };
        let limit = timeout.unwrap_or(DEFAULT_WAIT).min(MAX_WAIT);
        let joined = |words: &[String]| words.join(" ");
        let condition = match args {
            [] => {
                return Err(AgentError::invalid(
                    "wait needs a time or something to wait for",
                ));
            }
            [word, quiet @ ..] if word == "stable" => {
                let quiet = quiet.first().and_then(|ms| ms.parse().ok());
                let quiet = quiet.map_or(DEFAULT_QUIET, Duration::from_millis);
                return self.wait_until_stable(quiet, limit);
            }
            [word, text @ ..] if word == "text" && !text.is_empty() => {
                Condition::Text(joined(text))
            }
            [word, rest @ ..] if word == "absent" && !rest.is_empty() => {
                Condition::Absent(Selector::parse(&joined(rest))?)
            }
            [one] if one.starts_with('@') => Condition::Ref(one.clone()),
            [one] if one.parse::<u64>().is_ok() => {
                let pause = one
                    .parse()
                    .map_or(limit, Duration::from_millis)
                    .min(MAX_WAIT);
                thread::sleep(pause);
                return Ok(json!({"waitedMs": millis(pause)}));
            }
            rest => Condition::Present(Selector::parse(&joined(rest))?),
        };
        self.wait_for(&condition, limit)
    }

    fn wait_until_stable(&self, quiet: Duration, limit: Duration) -> AgentResult {
        let rest = self.rest(quiet, limit)?;
        if rest.settled {
            return Ok(
                json!({"waitedMs": millis(rest.waited), "captures": rest.captures,
                "nodeCount": rest.screen.nodes.len()}),
            );
        }
        Err(AgentError::from("the screen kept changing".to_owned()).because("not_stable"))
    }

    fn wait_for(&self, condition: &Condition, limit: Duration) -> AgentResult {
        let start = Instant::now();
        let mut captures = 0;
        loop {
            let screen = self.screen()?;
            captures += 1;
            if self.holds(condition, &screen) {
                return Ok(json!({"waitedMs": millis(start.elapsed()), "captures": captures}));
            }
            if start.elapsed() >= limit {
                let (message, reason) = if matches!(condition, Condition::Absent(_)) {
                    ("the element is still on the screen", "wait_target_present")
                } else {
                    ("nothing on the screen matches", "wait_target_absent")
                };
                let message = format!("After {} ms {message}", millis(limit));
                return Err(AgentError::from(message).because(reason));
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    fn holds(&self, condition: &Condition, screen: &Screen) -> bool {
        match condition {
            Condition::Text(text) => {
                let wanted = fold(text);
                // Text that the agent typed itself is no sign of progress.
                screen
                    .nodes
                    .iter()
                    .filter(|node| !node.editable())
                    .any(|node| fold(node.text()).contains(&wanted))
            }
            Condition::Present(selector) => !screen.select(selector).is_empty(),
            Condition::Absent(selector) => screen.select(selector).is_empty(),
            Condition::Ref(name) => self.node_of_ref(name, screen).is_ok(),
        }
    }
}

/// Elements equal to `query`, or that contain it when none is equal.
fn search<'s>(screen: &'s Screen, locator: &str, query: &str) -> Vec<(usize, &'s Node)> {
    let exact_locators = match locator {
        "any" => vec!["label", "id", "value"],
        one => vec![one],
    };
    let exact = exact_locators
        .into_iter()
        .filter_map(|locator| Selector::by(locator, query))
        .map(|selector| screen.select(&selector))
        .find(|matches| !matches.is_empty());
    let wanted = fold(query);
    match exact {
        Some(matches) => matches,
        None if wanted.is_empty() || matches!(locator, "role" | "id") => Vec::new(),
        None => screen
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| fold(node.located_text(locator)).contains(&wanted))
            .collect(),
    }
}
