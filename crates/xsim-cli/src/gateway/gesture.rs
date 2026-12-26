//! `gesture`: movements of one or two fingers.
//!
//! The kinds, their arguments and their standard durations are those of the client.

use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use xsim_serve::{InputEvent, MAX_COORD_BASIS_POINTS};

use super::agent::{Agent, AgentError, AgentResult, Command, set};
use super::screen::Rect;
use super::touch::{Point, on_screen, repeat};

/// Touch screens of iPhones report about this often.
const STEP_MS: u64 = 16;
const MAX_GESTURE_MS: u64 = 10_000;
const FLING_MS: u64 = 100;
const FLING_DISTANCE: f64 = 180.0;
const MOVE_MS: u64 = 500;
const PINCH_MS: u64 = 300;
const TAP_MS: u64 = 50;
const DRAG_HOLD_MS: u64 = 800;
/// Fingers closer than this are not reliably seen as two.
const MIN_SPAN: f64 = 48.0;
/// Largest distance between two fingers, as a share of the shorter side of the screen.
const PINCH_SPAN: f64 = 0.4;
const TURN_SPAN: f64 = 0.25;
const UPRIGHT: f64 = -90.0;

/// Where a finger is at one moment, counted from the first touch.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Sample {
    at_ms: u64,
    point: Point,
}

/// The path of each finger. All start and end together.
#[derive(Debug, Clone, PartialEq)]
enum Motion {
    One(Vec<Sample>),
    Two([Vec<Sample>; 2]),
}

/// Two fingers on opposite sides of a point that move, spread and turn together.
struct Pair {
    center: Point,
    delta: Point,
    scale: f64,
    degrees: f64,
    span: f64,
    start_degrees: f64,
    ms: u64,
}

impl Agent<'_> {
    pub(super) fn finger_gesture(&mut self, command: &Command) -> AgentResult {
        let input = &command.input;
        let kind = input
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| AgentError::invalid("gesture needs a kind, such as pinch"))?;
        let before = self.before_change(command)?;
        let bounds = self.screen()?.bounds();
        let motion = match kind {
            "drag" => {
                let end = |name: &str| self.element(input, name)?.ok_or_else(|| missing(name));
                drag(end("source")?, end("destination")?, input)?
            }
            "pinch" => {
                let center = self.element(input, "element")?;
                plan(kind, input, center, bounds)?
            }
            _ => plan(kind, input, None, bounds)?,
        };
        motion.check(bounds)?;
        if kind == "tap" {
            repeat(command, "pauseMs", |_| self.play(&motion, bounds))?;
        } else {
            self.play(&motion, bounds)?;
        }
        let mut reply = json!({"kind": kind, "message": format!("Gesture done: {kind}")});
        if let (Some(from), Some(to)) = (motion.first().first(), motion.first().last()) {
            set(&mut reply, "from", point_json(from.point));
            set(&mut reply, "to", point_json(to.point));
        }
        Ok(self.changed(command, before, reply))
    }

    /// The middle of the element that `name` holds a ref or selector of.
    fn element(&self, input: &Map<String, Value>, name: &str) -> Result<Option<Point>, AgentError> {
        let Some(text) = input.get(name).and_then(Value::as_str) else {
            return Ok(None);
        };
        let args = [text.to_owned()];
        Ok(Some(self.target(&args)?.0.point))
    }

    fn play(&self, motion: &Motion, bounds: Rect) -> Result<(), AgentError> {
        let start = Instant::now();
        let end = motion.end_ms();
        let send = |phase: Phase, at_ms: u64| {
            motion
                .events(phase, at_ms, bounds)
                .into_iter()
                .try_for_each(|event| {
                    let packet = event.encode().map_err(|e| e.to_string())?;
                    self.post("/input", &packet).map(drop)
                })
        };
        let moved = send(Phase::Down, 0).and_then(|()| {
            motion.times().into_iter().try_for_each(|at_ms| {
                thread::sleep(Duration::from_millis(at_ms).saturating_sub(start.elapsed()));
                send(Phase::Move, at_ms)
            })
        });
        // A finger that stays down would disturb everything after this.
        let lifted = send(Phase::Up, end);
        moved.and(lifted)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Down,
    Move,
    Up,
}

impl Motion {
    fn first(&self) -> &[Sample] {
        match self {
            Self::One(path) | Self::Two([path, _]) => path,
        }
    }

    fn paths(&self) -> impl Iterator<Item = &Vec<Sample>> {
        match self {
            Self::One(path) => vec![path],
            Self::Two(paths) => paths.iter().collect(),
        }
        .into_iter()
    }

    fn end_ms(&self) -> u64 {
        self.first().last().map_or(0, |sample| sample.at_ms)
    }

    /// When to report a position after the first touch: regularly, and at every sample.
    fn times(&self) -> Vec<u64> {
        let end = self.end_ms();
        let regular = (1..).map(|step| step * STEP_MS).take_while(|at| *at < end);
        let samples = self.first().iter().map(|sample| sample.at_ms);
        let mut times: Vec<u64> = regular.chain(samples).filter(|at| *at > 0).collect();
        times.sort_unstable();
        times.dedup();
        times
    }

    fn check(&self, bounds: Rect) -> Result<(), AgentError> {
        if !(1..=MAX_GESTURE_MS).contains(&self.end_ms()) {
            return Err(AgentError::invalid(format!(
                "A gesture takes at most {MAX_GESTURE_MS} ms"
            )));
        }
        self.paths()
            .flatten()
            .try_for_each(|sample| on_screen(sample.point, bounds).map(drop))
    }

    fn events(&self, phase: Phase, at_ms: u64, bounds: Rect) -> Vec<InputEvent> {
        let place = |path: &[Sample]| {
            let (x, y) = position(path, at_ms);
            (share(x / bounds.width), share(y / bounds.height))
        };
        match self {
            Self::One(path) => {
                let (x_norm_bp, y_norm_bp) = place(path);
                vec![match phase {
                    Phase::Down => InputEvent::TouchDown {
                        x_norm_bp,
                        y_norm_bp,
                    },
                    Phase::Move => InputEvent::TouchMove {
                        x_norm_bp,
                        y_norm_bp,
                    },
                    Phase::Up => InputEvent::TouchUp {
                        x_norm_bp,
                        y_norm_bp,
                    },
                }]
            }
            Self::Two(paths) => (0_u8..)
                .zip(paths)
                .map(|(finger, path)| {
                    let (x_norm_bp, y_norm_bp) = place(path);
                    match phase {
                        Phase::Down => InputEvent::FingerTouchDown {
                            finger,
                            x_norm_bp,
                            y_norm_bp,
                        },
                        Phase::Move => InputEvent::FingerTouchMove {
                            finger,
                            x_norm_bp,
                            y_norm_bp,
                        },
                        Phase::Up => InputEvent::FingerTouchUp {
                            finger,
                            x_norm_bp,
                            y_norm_bp,
                        },
                    }
                })
                .collect(),
        }
    }
}

/// The position at `at_ms`, on a straight line between two samples.
#[expect(
    clippy::cast_precision_loss,
    reason = "gestures last at most 10,000 ms"
)]
fn position(path: &[Sample], at_ms: u64) -> Point {
    let after = path.iter().position(|sample| sample.at_ms >= at_ms);
    let next = after
        .and_then(|index| path.get(index))
        .or_else(|| path.last());
    let last = after
        .and_then(|index| path.get(index.checked_sub(1)?))
        .or(next);
    let (Some(last), Some(next)) = (last, next) else {
        return (0.0, 0.0);
    };
    let length = next.at_ms.saturating_sub(last.at_ms);
    if length == 0 || at_ms >= next.at_ms {
        return next.point;
    }
    let part = (at_ms - last.at_ms) as f64 / length as f64;
    let between = |a: f64, b: f64| a + (b - a) * part;
    (
        between(last.point.0, next.point.0),
        between(last.point.1, next.point.1),
    )
}

/// A share of the screen as the simulator's input protocol counts it.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is limited to the range of the protocol first"
)]
fn share(part: f64) -> u16 {
    (part.clamp(0.0, 1.0) * f64::from(MAX_COORD_BASIS_POINTS)).round() as u16
}

fn point_json((x, y): Point) -> Value {
    json!({"x": x, "y": y})
}

fn missing(name: &str) -> AgentError {
    AgentError::invalid(format!("This gesture needs {name}"))
}

fn number(input: &Map<String, Value>, name: &str) -> Result<f64, AgentError> {
    let value = input.get(name).and_then(Value::as_f64);
    value.ok_or_else(|| missing(name))
}

fn point(value: Option<&Value>) -> Option<Point> {
    let value = value?;
    Some((value.get("x")?.as_f64()?, value.get("y")?.as_f64()?))
}

fn ms(input: &Map<String, Value>, name: &str, standard: u64) -> Result<u64, AgentError> {
    match input.get(name) {
        None | Some(Value::Null) => Ok(standard),
        Some(value) => value
            .as_u64()
            .filter(|ms| *ms <= MAX_GESTURE_MS)
            .ok_or_else(|| {
                AgentError::invalid(format!("{name} is 0 to {MAX_GESTURE_MS} milliseconds"))
            }),
    }
}

/// Hold, move in a straight line, and hold again.
fn line(from: Point, to: Point, hold: u64, moving: u64, rest: u64) -> Motion {
    let mut path = vec![Sample {
        at_ms: 0,
        point: from,
    }];
    let moved = hold + moving;
    for (at_ms, point) in [(hold, from), (moved, to), (moved + rest, to)] {
        if path.last().is_some_and(|last| at_ms > last.at_ms) {
            path.push(Sample { at_ms, point });
        }
    }
    Motion::One(path)
}

fn drag(from: Point, to: Point, input: &Map<String, Value>) -> Result<Motion, AgentError> {
    Ok(line(
        from,
        to,
        ms(input, "sourceHoldMs", DRAG_HOLD_MS)?,
        ms(input, "moveMs", MOVE_MS)?.max(STEP_MS),
        ms(input, "destinationHoldMs", 0)?,
    ))
}

fn plan(
    kind: &str,
    input: &Map<String, Value>,
    center: Option<Point>,
    bounds: Rect,
) -> Result<Motion, AgentError> {
    let origin = || point(input.get("origin")).ok_or_else(|| missing("a start point"));
    let delta = || point(input.get("delta")).ok_or_else(|| missing("a distance"));
    let moving = |standard| Ok::<_, AgentError>(ms(input, "durationMs", standard)?.max(STEP_MS));
    let shorter = bounds.width.min(bounds.height);
    let pair = Pair {
        center: center
            .or_else(|| point(input.get("origin")))
            .unwrap_or_else(|| bounds.center()),
        delta: (0.0, 0.0),
        scale: 1.0,
        degrees: 0.0,
        span: shorter * TURN_SPAN,
        start_degrees: UPRIGHT,
        ms: PINCH_MS,
    };
    match kind {
        "pan" => match input.get("pointerCount").and_then(Value::as_u64) {
            None | Some(1) => {
                let (from, delta) = (origin()?, delta()?);
                let to = (from.0 + delta.0, from.1 + delta.1);
                Ok(line(from, to, ms(input, "holdMs", 0)?, moving(MOVE_MS)?, 0))
            }
            Some(2) => Pair {
                center: origin()?,
                delta: delta()?,
                ms: moving(MOVE_MS)?,
                ..pair
            }
            .motion(),
            Some(_) => Err(AgentError::invalid("pan takes one or two fingers")),
        },
        "fling" => fling(input, origin()?),
        "swipe" => swipe(input, bounds),
        "pinch" => Pair {
            scale: number(input, "scale")?,
            span: shorter * PINCH_SPAN,
            ..pair
        }
        .motion(),
        "rotate" => {
            let degrees = number(input, "degrees")?;
            Pair {
                degrees,
                ms: turn_ms(degrees),
                ..pair
            }
            .motion()
        }
        "transform" => {
            let degrees = number(input, "degrees")?;
            Pair {
                center: origin()?,
                delta: delta()?,
                scale: number(input, "scale")?,
                degrees,
                ms: moving(turn_ms(degrees))?,
                ..pair
            }
            .motion()
        }
        "tap" => tap(input),
        "path" => path(input),
        other => Err(AgentError::unsupported(&format!("gesture {other}"))),
    }
}

fn fling(input: &Map<String, Value>, from: Point) -> Result<Motion, AgentError> {
    let distance = match input.get("distance") {
        None | Some(Value::Null) => FLING_DISTANCE,
        Some(value) => value
            .as_f64()
            .filter(|distance| *distance > 0.0)
            .ok_or_else(|| AgentError::invalid("The distance has to be positive"))?,
    };
    let to = match input.get("direction").and_then(Value::as_str) {
        Some("up") => (from.0, from.1 - distance),
        Some("down") => (from.0, from.1 + distance),
        Some("left") => (from.0 - distance, from.1),
        Some("right") => (from.0 + distance, from.1),
        _ => return Err(AgentError::invalid("fling takes up, down, left or right")),
    };
    Ok(line(from, to, 0, FLING_MS, 0))
}

fn swipe(input: &Map<String, Value>, bounds: Rect) -> Result<Motion, AgentError> {
    let (from, to) = match input.get("preset").and_then(Value::as_str) {
        Some("left") => (0.85, 0.15),
        Some("right") => (0.15, 0.85),
        // From the edge of the screen, as people go back a page.
        Some("left-edge") => (0.99, 0.15),
        Some("right-edge") => (0.01, 0.85),
        Some(preset) if preset.starts_with("split-view") => {
            return Err(AgentError::unsupported("Split View gestures"));
        }
        _ => {
            return Err(AgentError::invalid(
                "gesture swipe takes left, right, left-edge or right-edge",
            ));
        }
    };
    let at = |part: f64| (bounds.width * part, bounds.height / 2.0);
    Ok(line(at(from), at(to), 0, FLING_MS, 0))
}

fn tap(input: &Map<String, Value>) -> Result<Motion, AgentError> {
    let points = input.get("points").and_then(Value::as_array);
    let points: Vec<Point> = points
        .into_iter()
        .flatten()
        .filter_map(|value| point(Some(value)))
        .collect();
    let hold = ms(input, "holdMs", TAP_MS)?.max(STEP_MS);
    let still = |point: Point| [0, hold].map(|at_ms| Sample { at_ms, point }).to_vec();
    match points.as_slice() {
        [first, second] if first != second => Ok(Motion::Two([still(*first), still(*second)])),
        [_, _, _, ..] => Err(AgentError::unsupported("taps with more than two fingers")),
        _ => Err(AgentError::invalid(
            "gesture tap takes two different points",
        )),
    }
}

fn path(input: &Map<String, Value>) -> Result<Motion, AgentError> {
    let samples: Option<Vec<Sample>> =
        input
            .get("samples")
            .and_then(Value::as_array)
            .and_then(|samples| {
                samples
                    .iter()
                    .map(|sample| {
                        Some(Sample {
                            at_ms: sample.get("offsetMs")?.as_u64()?,
                            point: point(sample.get("point"))?,
                        })
                    })
                    .collect()
            });
    let samples = samples.unwrap_or_default();
    let rising = samples
        .windows(2)
        .all(|pair| matches!(pair, [a, b] if a.at_ms < b.at_ms));
    let ends = ms(input, "durationMs", MAX_GESTURE_MS + 1)?;
    let whole = samples.first().is_some_and(|sample| sample.at_ms == 0)
        && samples
            .last()
            .is_some_and(|sample| sample.at_ms == ends || ends > MAX_GESTURE_MS);
    if samples.len() < 2 || !rising || !whole {
        return Err(AgentError::invalid(
            "gesture path needs samples with a rising offsetMs from 0 to durationMs, each with a point",
        ));
    }
    Ok(Motion::One(samples))
}

/// Larger turns take longer, as with a hand.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is limited first"
)]
fn turn_ms(degrees: f64) -> u64 {
    ((degrees.abs() / 3.0).ceil() * 16.0).clamp(300.0, 2400.0) as u64
}

impl Pair {
    #[expect(
        clippy::cast_precision_loss,
        reason = "gestures last at most 10,000 ms"
    )]
    fn motion(&self) -> Result<Motion, AgentError> {
        if !(self.scale > 0.0 && self.scale.is_finite() && self.degrees.is_finite()) {
            return Err(AgentError::invalid("The scale has to be positive"));
        }
        // The wider of both ends has the full span, so that everything stays on the screen.
        let start = self.span / self.scale.max(1.0);
        if start.min(start * self.scale) < MIN_SPAN {
            return Err(AgentError::invalid(format!(
                "A scale of {} is too much for one gesture. Use several smaller ones.",
                self.scale
            )));
        }
        let finger = |side: f64| {
            let steps = (self.ms / STEP_MS).max(3);
            (0..=steps)
                .map(|step| {
                    let part = step as f64 / steps as f64;
                    let radius = side * start / 2.0 * (1.0 + (self.scale - 1.0) * part);
                    let angle = (self.start_degrees + self.degrees * part).to_radians();
                    Sample {
                        at_ms: self.ms * step / steps,
                        point: (
                            self.center.0 + self.delta.0 * part + radius * angle.cos(),
                            self.center.1 + self.delta.1 * part + radius * angle.sin(),
                        ),
                    }
                })
                .collect::<Vec<_>>()
        };
        Ok(Motion::Two([finger(1.0), finger(-1.0)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUNDS: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 400.0,
        height: 800.0,
    };

    fn planned(input: &Value) -> Result<Motion, AgentError> {
        let input = input.as_object().unwrap();
        let motion = plan(input["kind"].as_str().unwrap(), input, None, BOUNDS)?;
        motion.check(BOUNDS).map(|()| motion)
    }

    fn ends(motion: &Motion) -> Vec<(Point, Point, u64)> {
        let round = |(x, y): Point| (x.round(), y.round());
        motion
            .paths()
            .map(|path| {
                let (first, last) = (path.first().unwrap(), path.last().unwrap());
                (round(first.point), round(last.point), last.at_ms)
            })
            .collect()
    }

    #[test]
    fn every_kind_goes_where_it_is_told() {
        let origin = json!({"x": 200, "y": 400});
        for (input, expected) in [
            (
                json!({"kind": "pan", "origin": origin, "delta": {"x": 50, "y": -20}, "holdMs": 100}),
                vec![((200.0, 400.0), (250.0, 380.0), 600)],
            ),
            (
                json!({"kind": "fling", "origin": origin, "direction": "up"}),
                vec![((200.0, 400.0), (200.0, 220.0), 100)],
            ),
            (
                json!({"kind": "swipe", "preset": "right-edge"}),
                vec![((4.0, 400.0), (340.0, 400.0), 100)],
            ),
            (
                json!({"kind": "pinch", "scale": 2}),
                vec![
                    ((200.0, 360.0), (200.0, 320.0), 300),
                    ((200.0, 440.0), (200.0, 480.0), 300),
                ],
            ),
            (
                json!({"kind": "rotate", "degrees": 90, "origin": {"x": 100, "y": 100}}),
                vec![
                    ((100.0, 50.0), (150.0, 100.0), 480),
                    ((100.0, 150.0), (50.0, 100.0), 480),
                ],
            ),
            (
                json!({"kind": "transform", "origin": origin, "delta": {"x": 10, "y": 20},
                    "scale": 0.5, "degrees": 0, "durationMs": 400}),
                vec![
                    ((200.0, 350.0), (210.0, 395.0), 400),
                    ((200.0, 450.0), (210.0, 445.0), 400),
                ],
            ),
            (
                json!({"kind": "pan", "origin": origin, "delta": {"x": 0, "y": 100}, "pointerCount": 2}),
                vec![
                    ((200.0, 350.0), (200.0, 450.0), 500),
                    ((200.0, 450.0), (200.0, 550.0), 500),
                ],
            ),
            (
                json!({"kind": "tap", "points": [origin, {"x": 1, "y": 2}], "holdMs": 90}),
                vec![
                    ((200.0, 400.0), (200.0, 400.0), 90),
                    ((1.0, 2.0), (1.0, 2.0), 90),
                ],
            ),
        ] {
            assert_eq!(ends(&planned(&input).unwrap()), expected, "{input}");
        }
        let held = drag((1.0, 2.0), (11.0, 2.0), &Map::new()).unwrap();
        assert_eq!(position(held.first(), 800), (1.0, 2.0));
        assert_eq!(position(held.first(), 1050), (6.0, 2.0));
        assert_eq!(held.end_ms(), 1300);
    }

    #[test]
    fn a_turn_follows_the_circle_and_a_path_its_samples() {
        let turn = planned(&json!({"kind": "rotate", "degrees": 180})).unwrap();
        for path in turn.paths() {
            for sample in path {
                let radius = (sample.point.0 - 200.0).hypot(sample.point.1 - 400.0);
                assert!((radius - 50.0).abs() < 0.01);
            }
        }
        let sample = |at: u64, x: f64| json!({"offsetMs": at, "point": {"x": x, "y": 5}});
        let path = json!({"kind": "path", "durationMs": 40,
            "samples": [sample(0, 10.0), sample(20, 30.0), sample(40, 10.0)]});
        let path = planned(&path).unwrap();
        assert_eq!(path.times(), [16, 20, 32, 40]);
        assert_eq!(position(path.first(), 32).0.round(), 18.0);
    }

    #[test]
    fn impossible_gestures_are_refused_before_anything_is_touched() {
        let point = json!({"x": 200, "y": 400});
        for input in [
            json!({"kind": "pan", "origin": point}),
            json!({"kind": "pan", "origin": point, "delta": {"x": 500, "y": 0}}),
            json!({"kind": "pan", "origin": point, "delta": {"x": 5, "y": 0}, "pointerCount": 3}),
            json!({"kind": "pan", "origin": point, "delta": {"x": 5, "y": 0}, "holdMs": 9900}),
            json!({"kind": "pan", "origin": point, "delta": {"x": 5, "y": 0}, "durationMs": -1}),
            json!({"kind": "fling", "origin": point, "direction": "away"}),
            json!({"kind": "fling", "origin": point, "direction": "up", "distance": 0}),
            json!({"kind": "swipe", "preset": "split-view-left"}),
            json!({"kind": "swipe"}),
            json!({"kind": "pinch"}),
            json!({"kind": "pinch", "scale": 0}),
            json!({"kind": "pinch", "scale": 9}),
            json!({"kind": "pinch", "scale": 2, "origin": {"x": 200, "y": 20}}),
            json!({"kind": "tap", "points": [point]}),
            json!({"kind": "tap", "points": [point, point]}),
            json!({"kind": "tap", "points": [point, {"x": 1, "y": 1}, {"x": 2, "y": 2}]}),
            json!({"kind": "path", "durationMs": 9, "samples": [{"offsetMs": 0, "point": point}]}),
            json!({"kind": "path", "durationMs": 9, "samples": [{"offsetMs": 0, "point": point},
                {"offsetMs": 8, "point": point}]}),
            json!({"kind": "path", "durationMs": 9, "samples": [{"offsetMs": 9, "point": point},
                {"offsetMs": 0, "point": point}]}),
            json!({"kind": "wave"}),
        ] {
            assert!(planned(&input).is_err(), "{input}");
        }
    }
}
