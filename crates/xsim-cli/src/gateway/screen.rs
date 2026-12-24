//! The accessibility view of one screen: its elements, their refs, and how selectors pick them.

use serde::Deserialize;
use serde_json::{Value, json};

use super::agent::AgentError;

const SELECTED_TRAIT: u64 = 1 << 3;
const EDITABLE_ROLES: [&str; 4] = ["textfield", "securetextfield", "searchfield", "textview"];
/// How far an unnamed element may have moved and still count as the same one.
const SAME_PLACE_PT: f64 = 8.0;
const MAX_LISTED_MATCHES: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub(super) struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub(super) fn center(self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    fn contains(self, (x, y): (f64, f64)) -> bool {
        (self.x..=self.x + self.width).contains(&x) && (self.y..=self.y + self.height).contains(&y)
    }

    fn overlaps(self, other: Self) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }
}

/// One element, as the simulator's display server describes it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(super) struct Node {
    pub role: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub identifier: Option<String>,
    pub enabled: bool,
    pub interactive: bool,
    /// Part of an alert or action sheet.
    #[serde(default)]
    pub alert: bool,
    #[serde(default)]
    trait_bits: u64,
    #[serde(rename = "bounds_pt")]
    pub rect: Rect,
}

impl Node {
    fn identifier(&self) -> &str {
        self.identifier.as_deref().unwrap_or_default()
    }

    /// What a person would read: the label, else the value, else the identifier.
    pub(super) fn text(&self) -> &str {
        let value = self.value.as_deref().unwrap_or_default();
        [self.label.as_str(), value, self.identifier()]
            .into_iter()
            .find(|text| !text.is_empty())
            .unwrap_or_default()
    }

    /// The text behind a locator of `find`.
    pub(super) fn located_text(&self, locator: &str) -> &str {
        match locator {
            "label" => &self.label,
            "value" => self.value.as_deref().unwrap_or_default(),
            _ => self.text(),
        }
    }

    pub(super) fn editable(&self) -> bool {
        EDITABLE_ROLES.contains(&&*fold_role(&self.role))
    }

    fn selected(&self) -> bool {
        self.trait_bits & SELECTED_TRAIT != 0
    }

    /// `None` when the element is not a control that can be on or off.
    fn checked(&self) -> Option<bool> {
        if !matches!(&*fold_role(&self.role), "switch" | "toggle" | "checkbox") {
            return None;
        }
        match self.value.as_deref()? {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        }
    }

    fn same_element(&self, other: &Self) -> bool {
        self.role == other.role && self.label == other.label && self.identifier == other.identifier
    }

    fn is_named(&self) -> bool {
        !self.label.is_empty() || !self.identifier().is_empty()
    }

    fn distance(&self, other: &Self) -> f64 {
        let ((ax, ay), (bx, by)) = (self.rect.center(), other.rect.center());
        (ax - bx).hypot(ay - by)
    }
}

/// One accessibility snapshot.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct Screen {
    #[serde(default)]
    pub bundle_id: Option<String>,
    #[serde(default)]
    pub locked: bool,
    scale: f64,
    #[serde(rename = "screen_width_px")]
    width_px: f64,
    #[serde(rename = "screen_height_px")]
    height_px: f64,
    pub nodes: Vec<Node>,
}

impl Screen {
    pub(super) fn parse(json: &[u8]) -> Result<Self, String> {
        let screen: Self = serde_json::from_slice(json)
            .map_err(|e| format!("unreadable accessibility snapshot: {e}"))?;
        if screen.scale > 0.0 {
            Ok(screen)
        } else {
            Err("unreadable accessibility snapshot: no display scale".to_owned())
        }
    }

    /// The whole display in points.
    pub(super) fn bounds(&self) -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            width: self.width_px / self.scale,
            height: self.height_px / self.scale,
        }
    }

    pub(super) fn visible(&self, node: &Node) -> bool {
        node.rect.overlaps(self.bounds())
    }

    fn hittable(&self, node: &Node) -> bool {
        node.enabled && self.bounds().contains(node.rect.center())
    }

    /// Ref 1 is the app itself. The elements follow it in reading order.
    pub(super) fn node_json(&self, index: usize, node: &Node) -> Value {
        json!({
            "index": index + 1, "ref": ref_name(index), "depth": 1, "parentIndex": 0,
            "type": node.role, "label": node.label, "value": node.value,
            "identifier": node.identifier, "rect": rect_json(node.rect),
            "enabled": node.enabled, "selected": node.selected(),
            "hittable": self.hittable(node),
        })
    }

    pub(super) fn to_json(&self, interactive_only: bool) -> Value {
        let app = json!({
            "index": 0, "ref": "e1", "depth": 0, "type": "application",
            "label": self.bundle_id, "rect": rect_json(self.bounds()),
            "enabled": true, "hittable": false,
        });
        let elements = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| !interactive_only || (node.interactive && self.visible(node)))
            .map(|(index, node)| self.node_json(index, node));
        Value::Array(std::iter::once(app).chain(elements).collect())
    }

    /// The element of an earlier screen as it is now, wherever it moved to.
    pub(super) fn find_again(&self, old: &Node) -> Option<(usize, &Node)> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.same_element(old))
            .min_by(|(_, a), (_, b)| a.distance(old).total_cmp(&b.distance(old)))
            .filter(|(_, node)| old.is_named() || node.distance(old) <= SAME_PLACE_PT)
    }

    /// Every match of the first alternative that matches anything.
    pub(super) fn select(&self, selector: &Selector) -> Vec<(usize, &Node)> {
        selector
            .0
            .iter()
            .map(|terms| {
                self.nodes
                    .iter()
                    .enumerate()
                    .filter(|(_, node)| terms.iter().all(|term| self.matches(node, term)))
                    .collect::<Vec<_>>()
            })
            .find(|matches| !matches.is_empty())
            .unwrap_or_default()
    }

    fn matches(&self, node: &Node, term: &Term) -> bool {
        match term {
            Term::Text(field, wanted) => {
                let actual = match field {
                    TextField::Id => node.identifier(),
                    TextField::Label => &node.label,
                    TextField::Value => node.value.as_deref().unwrap_or_default(),
                    TextField::Text => node.text(),
                    TextField::Role => return fold_role(&node.role) == *wanted,
                };
                fold(actual) == *wanted
            }
            Term::Flag(flag, wanted) => {
                let actual = match flag {
                    Flag::Visible => self.visible(node),
                    Flag::Hidden => !self.visible(node),
                    Flag::Editable => node.editable(),
                    Flag::Selected => node.selected(),
                    Flag::Enabled => node.enabled,
                    Flag::Hittable => self.hittable(node),
                    Flag::Checked => return node.checked() == Some(*wanted),
                };
                actual == *wanted
            }
        }
    }

    /// Whether one element fits a selector.
    pub(super) fn has(&self, node: &Node, selector: &Selector) -> bool {
        let fits = |terms: &Vec<Term>| terms.iter().all(|term| self.matches(node, term));
        selector.0.iter().any(fits)
    }

    /// The one element an action should reach.
    pub(super) fn select_one(&self, selector: &Selector) -> Result<(usize, &Node), AgentError> {
        only(&self.select(selector))
    }
}

/// The element that all matches stand for.
///
/// A control is meant rather than plain text of the same name. Wrappers around the same spot
/// count as one element, and the innermost is used.
pub(super) fn only<'a>(matches: &[(usize, &'a Node)]) -> Result<(usize, &'a Node), AgentError> {
    let controls: Vec<_> = matches
        .iter()
        .copied()
        .filter(|(_, node)| node.interactive)
        .collect();
    let matches = if controls.is_empty() {
        matches
    } else {
        &controls
    };
    let area = |node: &Node| node.rect.width * node.rect.height;
    let innermost = matches
        .iter()
        .min_by(|(_, a), (_, b)| area(a).total_cmp(&area(b)))
        .copied()
        .ok_or_else(|| {
            AgentError::new(
                "ELEMENT_NOT_FOUND",
                "No element on the screen matches. Run snapshot -i to see what is there.",
            )
        })?;
    let spot = innermost.1.rect.center();
    if matches.iter().all(|(_, node)| node.rect.contains(spot)) {
        return Ok(innermost);
    }
    let listed: Vec<String> = matches
        .iter()
        .take(MAX_LISTED_MATCHES)
        .map(|(index, node)| format!("@{} [{}] \"{}\"", ref_name(*index), node.role, node.text()))
        .collect();
    Err(AgentError::new(
        "AMBIGUOUS_MATCH",
        format!("{} elements match: {}", matches.len(), listed.join(", ")),
    ))
}

pub(super) fn ref_name(index: usize) -> String {
    format!("e{}", index + 2)
}

/// Position in [`Screen::nodes`] of a ref such as `@e4` or `@e4-s2`, and its pinned snapshot.
pub(super) fn parse_ref(text: &str) -> Option<(usize, Option<u64>)> {
    let body = text.strip_prefix("@e")?;
    let (number, pin) = match body.split_once("-s") {
        Some((number, pin)) => (number, Some(pin.parse().ok()?)),
        None => (body, None),
    };
    Some((number.parse::<usize>().ok()?.checked_sub(2)?, pin))
}

fn rect_json(rect: Rect) -> Value {
    json!({"x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height})
}

/// Compare text without case and with every run of whitespace as one space.
pub(super) fn fold(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Role words come as `TextField`, `text-field` or `text field`.
fn fold_role(role: &str) -> String {
    let role: String = role
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match role.as_str() {
        "statictext" | "element" => "text".to_owned(),
        _ => role,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextField {
    Id,
    Role,
    Text,
    Label,
    Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flag {
    Visible,
    Hidden,
    Editable,
    Selected,
    Checked,
    Enabled,
    Hittable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Term {
    Text(TextField, String),
    Flag(Flag, bool),
}

/// Alternatives in order of preference. Every term of an alternative has to match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Selector(Vec<Vec<Term>>);

impl Selector {
    /// Parse `role=button label="Sign in" || id=submit`.
    pub(super) fn parse(text: &str) -> Result<Self, AgentError> {
        let mut alternatives = vec![Vec::new()];
        for token in tokens(text)? {
            if token == "||" {
                alternatives.push(Vec::new());
            } else if let Some(terms) = alternatives.last_mut() {
                terms.push(parse_term(&token)?);
            }
        }
        if alternatives.iter().any(Vec::is_empty) {
            return Err(AgentError::invalid(format!("Incomplete selector: {text}")));
        }
        Ok(Self(alternatives))
    }

    /// Elements whose `locator` (`text`, `label`, `value`, `role` or `id`) equals `query`.
    pub(super) fn by(locator: &str, query: &str) -> Option<Self> {
        let field = text_field(locator)?;
        Some(Self(vec![vec![Term::Text(field, folded(field, query))]]))
    }
}

fn text_field(key: &str) -> Option<TextField> {
    Some(match key {
        "id" => TextField::Id,
        "role" => TextField::Role,
        "text" => TextField::Text,
        "label" => TextField::Label,
        "value" => TextField::Value,
        _ => return None,
    })
}

fn folded(field: TextField, value: &str) -> String {
    if field == TextField::Role {
        fold_role(value)
    } else {
        fold(value)
    }
}

fn parse_term(token: &str) -> Result<Term, AgentError> {
    let (key, value) = token
        .split_once('=')
        .map_or((token, None), |(key, value)| (key, Some(value)));
    let key = key.to_ascii_lowercase();
    if let Some(field) = text_field(&key) {
        return match value {
            Some(value) if !value.is_empty() => Ok(Term::Text(field, folded(field, value))),
            _ => Err(AgentError::invalid(format!(
                "Selector key {key} needs a value"
            ))),
        };
    }
    let flag = match key.as_str() {
        "visible" => Flag::Visible,
        "hidden" => Flag::Hidden,
        "editable" => Flag::Editable,
        "selected" => Flag::Selected,
        "checked" => Flag::Checked,
        "enabled" => Flag::Enabled,
        "hittable" => Flag::Hittable,
        _ => {
            return Err(AgentError::invalid(format!(
                "xsim does not know the selector key \"{key}\""
            )));
        }
    };
    match value {
        None | Some("true") => Ok(Term::Flag(flag, true)),
        Some("false") => Ok(Term::Flag(flag, false)),
        Some(_) => Err(AgentError::invalid(format!(
            "Selector key {key} is true or false"
        ))),
    }
}

/// Split at whitespace outside quotes, and drop the quotes.
fn tokens(text: &str) -> Result<Vec<String>, AgentError> {
    let mut found = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(_), '\\') => token.extend(chars.next()),
            (Some(open), _) if c == open => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, _) if c.is_whitespace() => {
                if !token.is_empty() {
                    found.push(std::mem::take(&mut token));
                }
            }
            _ => token.push(c),
        }
    }
    if quote.is_some() {
        return Err(AgentError::invalid(format!("Unclosed quote in: {text}")));
    }
    if !token.is_empty() {
        found.push(token);
    }
    Ok(found)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn node(role: &str, label: &str, rect: [f64; 4]) -> Value {
        let [x, y, width, height] = rect;
        json!({"ref_id": "@e1", "role": role, "label": label, "value": null, "identifier": null,
            "enabled": true, "interactive": role != "element", "trait_bits": 0,
            "bounds_pt": {"x": x, "y": y, "width": width, "height": height}})
    }

    pub(crate) fn screen_json(nodes: &[Value]) -> Vec<u8> {
        json!({"schema": "xsim-a11y-snapshot-v1", "bundle_id": "com.x", "locked": false,
            "scale": 3.0, "screen_width_px": 1206, "screen_height_px": 2622, "nodes": nodes})
        .to_string()
        .into_bytes()
    }

    fn screen(nodes: &[Value]) -> Screen {
        Screen::parse(&screen_json(nodes)).unwrap()
    }

    fn sample() -> Screen {
        let mut field = node("textfield", "Email", [20.0, 200.0, 300.0, 40.0]);
        field["identifier"] = json!("field-email");
        field["value"] = json!("a@b.c");
        let mut toggle = node("switch", "Wi-Fi", [300.0, 300.0, 50.0, 30.0]);
        toggle["value"] = json!("1");
        screen(&[
            node("element", "Sign  in", [20.0, 100.0, 100.0, 20.0]),
            field,
            toggle,
            node("button", "Sign In", [20.0, 400.0, 300.0, 50.0]),
            node("button", "Later", [20.0, 2000.0, 300.0, 50.0]),
        ])
    }

    fn picks(screen: &Screen, selector: &str) -> Vec<usize> {
        let selector = Selector::parse(selector).unwrap();
        screen.select(&selector).iter().map(|(i, _)| *i).collect()
    }

    #[test]
    fn selectors_combine_terms_and_fall_back_in_order() {
        let s = sample();
        assert_eq!(picks(&s, "label=\"sign in\""), [0, 3]);
        assert_eq!(picks(&s, "role=button label='SIGN IN'"), [3]);
        assert_eq!(picks(&s, "id=nope || id=\"field-email\""), [1]);
        assert_eq!(picks(&s, "role=text-field"), [1]);
        assert_eq!(picks(&s, "value=a@b.c editable"), [1]);
        assert_eq!(picks(&s, "checked"), [2]);
        assert_eq!(picks(&s, "checked=false"), [0_usize; 0]);
        assert_eq!(picks(&s, "role=button visible=false"), [4]);
        assert_eq!(picks(&s, "label=Sign"), [0_usize; 0]);
    }

    #[test]
    fn broken_selectors_are_refused() {
        for bad in [
            "",
            "||",
            "label=",
            "label",
            "label=\"x",
            "a || ",
            "button=Save",
            "focused",
            "visible=maybe",
            "Go",
        ] {
            let err = Selector::parse(bad).unwrap_err();
            assert_eq!(err.code, "INVALID_ARGS", "{bad}");
        }
        let escaped = Selector::parse(r#"label="Say \"hi\"""#).unwrap();
        assert_eq!(escaped, Selector::by("label", "say \"HI\"").unwrap());
    }

    #[test]
    fn nested_wrappers_are_one_target_but_separate_elements_are_ambiguous() {
        let nested = screen(&[
            node("cell", "Wi-Fi", [0.0, 100.0, 400.0, 44.0]),
            node("button", "Wi-Fi", [10.0, 105.0, 380.0, 34.0]),
        ]);
        let selector = Selector::parse("label=Wi-Fi").unwrap();
        assert_eq!(nested.select_one(&selector).unwrap().0, 1);

        let same_name = Selector::parse("label=\"Sign in\"").unwrap();
        let s = sample();
        assert_eq!(s.select_one(&same_name).unwrap().0, 3, "the button");
        let two = screen(&[
            node("button", "Sign in", [20.0, 100.0, 100.0, 20.0]),
            node("element", "Sign in", [20.0, 200.0, 100.0, 20.0]),
            node("link", "Sign In", [20.0, 400.0, 300.0, 50.0]),
        ]);
        let err = two.select_one(&same_name).unwrap_err();
        assert_eq!(err.code, "AMBIGUOUS_MATCH");
        assert!(err.message.contains("@e2") && err.message.contains("@e4"));
        assert!(!err.message.contains("@e3"));
        let err = s.select_one(&Selector::parse("id=x").unwrap()).unwrap_err();
        assert_eq!(err.code, "ELEMENT_NOT_FOUND");
    }

    #[test]
    fn refs_follow_a_named_element_but_not_an_unnamed_one_that_moved() {
        let old = screen(&[
            node("button", "Go", [0.0, 100.0, 100.0, 40.0]),
            node("button", "", [0.0, 200.0, 40.0, 40.0]),
        ]);
        let new = screen(&[
            node("button", "", [0.0, 260.0, 40.0, 40.0]),
            node("button", "Go", [0.0, 900.0, 100.0, 40.0]),
            node("button", "Go", [0.0, 160.0, 100.0, 40.0]),
        ]);
        assert_eq!(new.find_again(&old.nodes[0]).unwrap().0, 2);
        assert!(new.find_again(&old.nodes[1]).is_none());
        assert_eq!(old.find_again(&old.nodes[1]).unwrap().0, 1);
    }

    #[test]
    fn refs_name_the_position_in_the_snapshot() {
        assert_eq!(parse_ref("@e2"), Some((0, None)));
        assert_eq!(parse_ref("@e12-s4"), Some((10, Some(4))));
        for bad in ["@e", "@e0", "@e1", "e3", "@x3", "@e3-s", "@e-1", "@e3-sx"] {
            assert_eq!(parse_ref(bad), None, "{bad}");
        }
        let s = sample();
        let all = s.to_json(false);
        assert_eq!(all[1]["ref"], "e2");
        assert_eq!(all.as_array().unwrap().len(), 6);
        let interactive = s.to_json(true);
        let refs: Vec<_> = interactive
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["ref"].as_str().unwrap())
            .collect();
        assert_eq!(refs, ["e1", "e3", "e4", "e5"]);
    }

    #[test]
    fn a_snapshot_without_a_scale_is_refused() {
        let mut json: Value = serde_json::from_slice(&screen_json(&[])).unwrap();
        json["scale"] = json!(0);
        assert!(Screen::parse(json.to_string().as_bytes()).is_err());
        assert!(Screen::parse(b"{}").is_err());
    }
}
