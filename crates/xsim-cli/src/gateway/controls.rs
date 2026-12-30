//! Keep gesture ownership per connection and the displayed controls per lease.
#[cfg(test)]
mod tests {
    #[test]
    fn status_icon_stays_at_same_raw_location_and_tools_follow_viewer() {
        for turn in 0..4 {
            let mut m = Menu {
                screen: (360, 780, turn),
                ..Menu::default()
            };
            let mut f = Finger::default();
            for phase in ["begin", "end"] {
                gesture(&mut f, &mut m, phase, 254.0, 23.0);
            }
            assert!(m.open);
        }
        let mut m = Menu {
            open: true,
            ..Menu::default()
        };
        let mut f = Finger::default();
        for phase in ["begin", "end"] {
            gesture(&mut f, &mut m, phase, 248.0, 258.0);
        }
        assert_eq!(m.tools.page, "tools");
        for phase in ["begin", "end"] {
            gesture(&mut f, &mut m, phase, 84.0, 322.0);
        }
        assert_eq!(m.tools.page, "url");
        for key in [4, 5, 42] {
            for phase in ["down", "up"] {
                let mut p = vec![6];
                p.extend(json!({"type":phase,"usage":key}).to_string().bytes());
                assert!(f.route(&mut m, &p).is_none());
            }
        }
        assert_eq!(m.tools.value, "a");
    }
    fn gesture(finger: &mut Finger, menu: &mut Menu, phase: &str, x: f64, y: f64) {
        assert_eq!(
            finger.route(menu, &touch(phase, x / 360.0, y / 780.0)),
            None
        );
    }

    #[test]
    fn starts_small_and_tolerates_tap_jitter() {
        let mut m = Menu::default();
        let mut f = Finger::default();
        assert!(!m.open);
        assert_eq!(m.center(), (254.0, 23.0));
        gesture(&mut f, &mut m, "begin", 240.0, 29.0);
        gesture(&mut f, &mut m, "move", 242.0, 29.0);
        gesture(&mut f, &mut m, "end", 243.0, 30.0);
        assert!(m.open);
    }

    #[test]
    fn drag_follows_the_finger_docks_and_never_opens_or_touches_the_app() {
        let mut m = Menu::default();
        let mut f = Finger::default();
        gesture(&mut f, &mut m, "begin", 259.0, 23.0);
        gesture(&mut f, &mut m, "move", 185.0, 390.0);
        let (x, y) = m.center();
        assert!((x - 180.0).hypot(y - 390.0) < 1e-6);
        gesture(&mut f, &mut m, "end", 60.0, 390.0);
        assert_eq!(m.center(), (21.0, 390.0));
        assert!(!m.open);
        for phase in ["begin", "end"] {
            gesture(&mut f, &mut m, phase, 21.0, 390.0);
        }
        assert!(m.open);
        for phase in ["begin", "end"] {
            gesture(&mut f, &mut m, phase, 28.0, 60.0);
        }
        assert_eq!(m.center(), (21.0, 390.0));
        assert!(!m.open);
        m.screen.2 = 1;
        assert_eq!(m.center(), (21.0, 390.0));
        for phase in ["begin", "end"] {
            gesture(&mut f, &mut m, phase, 21.0, 390.0);
        }
        assert!(m.open);
    }

    #[test]
    fn disconnected_drag_restores_dock_and_swipes_across_button_stay_in_app() {
        let mut m = Menu::default();
        let mut f = Finger::default();
        gesture(&mut f, &mut m, "begin", 254.0, 23.0);
        gesture(&mut f, &mut m, "move", 181.0, 380.0);
        f.cancel(&mut m);
        assert_eq!(m.center(), (254.0, 23.0));
        for (phase, y) in [("begin", 260.0), ("move", 30.0), ("end", 23.0)] {
            let packet = touch(phase, 254.0 / 360.0, y / 780.0);
            assert_eq!(f.route(&mut m, &packet), Some(packet));
        }
        assert!(!m.open);
    }
    #[test]
    fn nine_tiles_match_their_button_or_orientation() {
        for (dy, names) in [
            (-68.0, ["landscape_left", "portrait", "landscape_right"]),
            (16.0, ["app_switcher", "home", "lock"]),
            (100.0, ["volume_down", "toggle_keyboard", "volume_up"]),
        ] {
            for (dx, name) in [-96.0, 0.0, 96.0].into_iter().zip(names) {
                let mut menu = Menu {
                    open: true,
                    ..Menu::default()
                };
                let mut finger = Finger::default();
                let (x, y) = (0.5 + dx / 360.0, 0.5 + dy / 780.0);
                assert_eq!(finger.route(&mut menu, &touch("begin", x, y)), None);
                let (tag, obj) = if dy < 0.0 {
                    (7, json!({"orientation":name}))
                } else {
                    (4, json!({"button":name}))
                };
                let mut expected = vec![tag];
                expected.extend(obj.to_string().bytes());
                assert_eq!(finger.route(&mut menu, &touch("end", x, y)), Some(expected));
                assert!(!menu.open);
            }
        }
    }
    use super::*;

    fn touch(phase: &str, x: f64, y: f64) -> Vec<u8> {
        let mut packet = vec![3];
        packet.extend(json!({"type":phase,"x":x,"y":y}).to_string().bytes());
        packet
    }

    #[test]
    fn captures_entire_gesture_and_never_sends_menu_taps_to_ios() {
        let mut menu = Menu {
            open: true,
            ..Menu::default()
        };
        let mut finger = Finger::default();
        menu.screen = (360, 780, 0);
        assert_eq!(finger.route(&mut menu, &touch("begin", 0.5, 0.5)), None);
        assert_eq!(finger.route(&mut menu, &touch("move", 0.0, 0.0)), None);
        assert_eq!(finger.route(&mut menu, &touch("end", 0.0, 0.0)), None);
        assert!(menu.open);
        for phase in ["begin", "end"] {
            assert_eq!(finger.route(&mut menu, &touch(phase, 0.1, 0.1)), None);
        }
        assert!(!menu.open);
        for (phase, x) in [("begin", 0.1), ("move", 0.94), ("end", 0.94)] {
            let packet = touch(phase, x, 0.5);
            assert_eq!(finger.route(&mut menu, &packet), Some(packet));
        }
        assert!(!menu.open);
        for phase in ["begin", "end"] {
            assert_eq!(finger.route(&mut menu, &touch(phase, 0.705, 0.03)), None);
        }
        assert!(menu.open);
    }

    #[test]
    fn rotated_viewers_hit_the_same_controls() {
        for (turn, x, y) in [
            (0, 0.5, 1.0 / 2.0 + 14.0 / 780.0),
            (1, 0.5 + 14.0 / 360.0, 0.5),
            (3, 0.5 - 14.0 / 360.0, 0.5),
        ] {
            let mut menu = Menu {
                open: true,
                screen: (360, 780, turn),
                ..Menu::default()
            };
            let mut finger = Finger::default();
            assert_eq!(finger.route(&mut menu, &touch("begin", x, y)), None);
            let mut home = vec![4];
            home.extend(br#"{"button":"home"}"#);
            assert_eq!(finger.route(&mut menu, &touch("end", x, y)), Some(home));
            assert!(!menu.open);
        }
    }
}

use super::lease::Lease;
use super::stream::{Phase, Touch};
use serde_json::{Value, json};
use std::sync::MutexGuard;

type Point = (f64, f64);
#[derive(Debug)]
enum Dock {
    Status,
    Left(f64),
    Right(f64),
    Top(f64),
    Bottom(f64),
}
#[derive(Debug)]
pub(super) struct Menu {
    pub tools: super::toolbox::Tools,
    dock: Dock,
    dragging: Option<Point>,
    open: bool,
    screen: (u32, u32, u8),
    revision: u64,
    viewers: usize,
    signal: std::sync::Arc<std::sync::Condvar>,
}
impl Default for Menu {
    fn default() -> Self {
        Self {
            tools: super::toolbox::Tools::default(),
            dock: Dock::Status,
            dragging: None,
            open: false,
            screen: (360, 780, 0),
            revision: 0,
            viewers: 0,
            signal: std::sync::Arc::default(),
        }
    }
}

pub(super) fn menu(lease: &Lease) -> MutexGuard<'_, Menu> {
    lease
        .menu
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn wait_for_redraw(lease: &Lease, version: u64, delay: std::time::Duration) {
    if delay.is_zero() {
        return;
    }
    let m = menu(lease);
    if m.revision != version {
        return;
    }
    let signal = std::sync::Arc::clone(&m.signal);
    drop(
        signal
            .wait_timeout_while(m, delay, |s| s.revision == version)
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
}
impl Menu {
    fn changed(&mut self) {
        self.revision += 1;
        self.signal.notify_all();
    }

    pub(super) fn update(&mut self, screen: &[u8]) {
        let Some((_, data)) = screen.split_first() else {
            return;
        };
        let Ok(v) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        let dim = |name: &str| {
            v.get(name)?
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
        };
        let (Some(w), Some(h)) = (dim("width"), dim("height")) else {
            return;
        };
        let turn = if w > h {
            0
        } else {
            match v.get("orientation").and_then(Value::as_str) {
                Some("landscape_left") => 1,
                Some("portrait_upside_down") => 2,
                Some("landscape_right") => 3,
                _ => 0,
            }
        };
        if self.screen != (w, h, turn) {
            self.screen = (w, h, turn);
            self.dragging = None;
            self.changed();
        }
    }
    fn size(&self) -> Point {
        let (w, h, t) = self.screen;
        let scale = 360.0 / f64::from(w.min(h));
        let (w, h) = (f64::from(w) * scale, f64::from(h) * scale);
        if self.open && t % 2 == 1 {
            (h, w)
        } else {
            (w, h)
        }
    }

    fn center(&self) -> Point {
        let (w, h) = self.size();
        self.dragging.unwrap_or_else(|| match self.dock {
            Dock::Status => (w - 106.0, 23.0),
            Dock::Left(p) => (21.0, (p * h).clamp(49.0, h - 42.0)),
            Dock::Right(p) => (w - 21.0, (p * h).clamp(49.0, h - 42.0)),
            Dock::Top(p) => ((p * w).clamp(100.0, w - 100.0), 23.0),
            Dock::Bottom(p) => ((p * w).clamp(24.0, w - 24.0), h - 24.0),
        })
    }

    fn set_pos(&mut self, (x, y): Point, end: bool) {
        let (w, h) = self.size();
        let (x, y) = (x.clamp(11.0, w - 11.0), y.clamp(11.0, h - 11.0));
        if end {
            self.dock = if x.min(w - x) < y.min(h - y) {
                if x < w / 2.0 {
                    Dock::Left(y / h)
                } else {
                    Dock::Right(y / h)
                }
            } else if y < h / 2.0 {
                Dock::Top(x / w)
            } else {
                Dock::Bottom(x / w)
            };
            self.dragging = None;
        } else {
            self.dragging = Some((x, y));
        }
        self.changed();
    }

    pub fn draw(&self) -> Drawing {
        let (w, h) = self.size();
        let (x, y) = self.center();
        Drawing {
            opened: self.open,
            turn: self.screen.2,
            drag: self.dragging.is_some(),
            x: x / w,
            y: y / h,
            tools: self.tools.clone(),
        }
    }

    pub fn visible(&self) -> bool {
        self.viewers != 0
    }
    pub fn version(&self) -> u64 {
        self.revision
    }
    pub fn finish(&mut self, name: &str, ok: bool) {
        self.changed();
        if ok {
            if name != "capture" {
                self.tools.change("");
                self.open = false;
                return;
            }
            self.tools.change("tools");
            self.tools.notice.push_str("Saved in ~/Pictures/xsim");
        } else {
            match name {
                "url" => "Check the URL and scheme",
                "location" => "Use latitude, longitude",
                "launch" => "Check the bundle ID",
                "relaunch" | "terminate-now" | "push" | "revoke" | "grant" | "reset" => {
                    "Check the foreground app"
                }
                _ => "Action unavailable",
            }
            .clone_into(&mut self.tools.notice);
        }
    }
    fn point(&self, x: f64, y: f64) -> Point {
        let (w, h) = self.size();
        let (x, y) = match if self.open { self.screen.2 } else { 0 } {
            1 => (1.0 - y, x),
            2 => (1.0 - x, 1.0 - y),
            3 => (y, 1.0 - x),
            _ => (x, y),
        };
        (x * w, y * h)
    }

    fn hit(&self, (x, y): Point) -> Option<&'static str> {
        if !self.open {
            let (cx, cy) = self.center();
            return (self.dragging.is_none() && (x - cx).abs() <= 20.0 && (y - cy).abs() <= 20.0)
                .then_some("open");
        }
        let (w, h) = self.size();
        let (dx, dy) = (x - w / 2.0, y - h / 2.0);
        if dx.abs() > 156.0 || dy.abs() > 156.0 || (dx >= 110.0 && dy < -110.0) {
            return Some("close");
        }
        if dy < -110.0 && (34.0..=104.0).contains(&dx) {
            return Some(if self.tools.page.is_empty() {
                "tools"
            } else {
                "back"
            });
        }
        if self.tools.editing() {
            return Self::keyboard_hit(dx, dy);
        }
        let buttons = self.tools.buttons();
        for (center, row) in [-68.0, 16.0, 100.0]
            .into_iter()
            .zip(buttons.as_chunks::<3>().0)
        {
            if (dy - center).abs() > 40.0 {
                continue;
            }
            for (cx, action) in [-96.0, 0.0, 96.0].into_iter().zip(row) {
                if (dx - cx).abs() <= 46.0 {
                    return Some(*action);
                }
            }
        }
        Some("gap")
    }
}

#[derive(Default)]
pub(super) struct Finger {
    target: Option<(&'static str, u64)>,
    app: bool,
    start: Point,
    origin: Point,
}
impl Finger {
    pub(super) fn cancel(&mut self, menu: &mut Menu) {
        if self.target == Some(("open", menu.revision)) && menu.dragging.take().is_some() {
            menu.changed();
        }
        self.target = None;
    }
    fn slide(&mut self, menu: &mut Menu, point: Point, end: bool) -> bool {
        let (dx, dy) = (point.0 - self.start.0, point.1 - self.start.1);
        if menu.dragging.is_none() && dx.hypot(dy) < 5.0 {
            return false;
        }
        menu.set_pos((self.origin.0 + dx, self.origin.1 + dy), end);
        self.target = (!end).then_some(("open", menu.revision));
        true
    }
    pub(super) fn route(&mut self, menu: &mut Menu, packet: &[u8]) -> Option<Vec<u8>> {
        if matches!(packet.first(), Some(6 | 8)) && menu.open && menu.tools.editing() {
            menu.tools.keyboard(packet);
            menu.changed();
            return None;
        }
        let (&3, body) = packet.split_first()? else {
            return Some(packet.to_vec());
        };
        let Touch { phase, x, y } = serde_json::from_slice(body).ok()?;
        let point = menu.point(x, y);
        if phase == Phase::Begin {
            self.cancel(menu);
        }
        let hit = menu.hit(point);
        if phase == Phase::Begin {
            self.start = point;
            self.origin = menu.center();
            if menu.dragging.is_some() {
                self.app = false;
                return None;
            }
            self.target = hit.map(|name| (name, menu.revision));
            self.app = hit.is_none();
        }
        if self.app {
            self.app = phase != Phase::End;
            return Some(packet.to_vec());
        }
        let (name, revision) = self.target?;
        if menu.revision != revision {
            self.target = None;
            return None;
        }
        if name == "open" && self.slide(menu, point, phase == Phase::End) {
            return None;
        }
        if name != "open" && hit != Some(name) {
            self.target = None;
            return None;
        }
        if phase != Phase::End {
            return None;
        }
        self.target = None;
        if name == "gap" {
            return None;
        }
        if name == "tools" || (!menu.tools.page.is_empty() && name != "close") {
            menu.tools.act(name);
            menu.changed();
            return None;
        }
        menu.tools.change("");
        menu.open = name == "open";
        menu.changed();
        let (tag, body) = match name {
            "open" | "close" => return None,
            "landscape_left" | "landscape_right" | "portrait" => (7, json!({"orientation":name})),
            _ => (4, json!({"button":name})),
        };
        let mut out = vec![tag];
        out.extend(body.to_string().bytes());
        Some(out)
    }
}

/// Take a snapshot under the menu lock, then rasterize without blocking input.
pub(super) struct Drawing {
    pub opened: bool,
    pub turn: u8,
    pub drag: bool,
    pub x: f64,
    pub y: f64,
    pub tools: super::toolbox::Tools,
}

/// Input must never intercept taps for an invisible overlay on the ordinary relay.
pub(super) struct Viewer<'a>(&'a Lease);

impl<'a> Viewer<'a> {
    pub(super) fn start(lease: &'a Lease) -> Self {
        menu(lease).viewers += 1;
        Self(lease)
    }
}
impl Drop for Viewer<'_> {
    fn drop(&mut self) {
        let mut m = menu(self.0);
        m.viewers -= 1;
        if !m.visible() {
            m.open = false;
            m.dragging = None;
            m.tools.change("");
            m.changed();
        }
    }
}

impl Menu {
    fn keyboard_hit(dx: f64, dy: f64) -> Option<&'static str> {
        if (-48.0..96.0).contains(&dy) && (-145.0..145.0).contains(&dx) {
            const KEYS: [&str; 40] = [
                "key0", "key1", "key2", "key3", "key4", "key5", "key6", "key7", "key8", "key9",
                "key10", "key11", "key12", "key13", "key14", "key15", "key16", "key17", "key18",
                "key19", "key20", "key21", "key22", "key23", "key24", "key25", "key26", "key27",
                "key28", "key29", "key30", "key31", "key32", "key33", "key34", "key35", "key36",
                "key37", "key38", "key39",
            ];
            for (index, key) in KEYS.iter().enumerate() {
                let x = f64::from(u32::try_from(index % 10).ok()?) * 29.0 - 145.0;
                let y = f64::from(u32::try_from(index / 10).ok()?) * 36.0 - 48.0;
                if (x..x + 29.0).contains(&dx) && (y..y + 36.0).contains(&dy) {
                    return Some(key);
                }
            }
        }
        if (97.0..144.0).contains(&dy) {
            return Some(if dx < -96.0 {
                "shift"
            } else if dx < -46.0 {
                "symbols"
            } else if dx < 6.0 {
                "space"
            } else if dx < 58.0 {
                "delete"
            } else {
                "submit"
            });
        }
        Some("gap")
    }
}
