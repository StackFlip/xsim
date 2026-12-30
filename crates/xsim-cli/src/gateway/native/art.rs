//! Vector artwork in the same 360-unit coordinate system as the gesture handler.
use super::super::toolbox::Tools;
use super::{Drawing, Patch, ShmSlotMeta, XSIM_FRAME_BGRA};
use ab_glyph::{Font, FontArc, OutlineCurve};
use std::{io, sync::OnceLock};
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

pub(in crate::gateway) fn font() -> Result<&'static FontArc, String> {
    static FONT: OnceLock<Option<FontArc>> = OnceLock::new();
    FONT.get_or_init(|| {
        [
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        ]
        .into_iter()
        .find_map(|p| FontArc::try_from_vec(std::fs::read(p).ok()?).ok())
    })
    .as_ref()
    .ok_or_else(|| "install DejaVu Sans to use --controls".to_owned())
}

type Ink = [u8; 4];
const WHITE: Ink = [245, 247, 252, 255];
const BLUE: Ink = [171, 214, 255, 255];
const DARK: Ink = [21, 24, 32, 255];
const NAV: Ink = [38, 63, 91, 255];
const TILE: Ink = [48, 52, 64, 255];
const GRAY: Ink = [187, 196, 209, 255];

struct Canvas<'a> {
    image: Pixmap,
    transform: Transform,
    face: Option<&'a FontArc>,
}

fn invalid() -> io::Error {
    io::Error::other("invalid control layer dimensions")
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Clamped normalized coordinates rounded to the closest in-frame pixel."
)]
fn origin(fraction: f64, length: u32, side: u32) -> u32 {
    (fraction * f64::from(length) - f64::from(side) / 2.)
        .round()
        .clamp(0., f64::from(length - side)) as u32
}

pub(super) fn render(
    meta: &ShmSlotMeta,
    drawing: &Drawing,
    face: Option<&FontArc>,
    strip: bool,
) -> io::Result<Patch> {
    let units = if drawing.opened {
        312
    } else if drawing.drag {
        22
    } else {
        15
    };
    let side = (meta.width.min(meta.height) * units + 180) / 360;
    if side == 0 || side > 4096 {
        return Err(invalid());
    }
    let extent = f32::from(u16::try_from(side).map_err(|_| invalid())?);
    let scale = extent / f32::from(u16::try_from(units).map_err(|_| invalid())?);
    let turn = if drawing.opened { drawing.turn } else { 0 };
    let rotation = match turn {
        1 => Transform::from_row(0., -1., 1., 0., 0., extent),
        2 => Transform::from_row(-1., 0., 0., -1., extent, extent),
        3 => Transform::from_row(0., 1., -1., 0., extent, 0.),
        _ => Transform::identity(),
    };
    let (x, y, width, height) = if strip {
        let px = |v: u32| (v * side + 156) / 312;
        let (left, top, right, bottom) = (px(16), px(56), px(296), px(90));
        match turn {
            1 => (top, side - right, bottom - top, right - left),
            2 => (side - right, side - bottom, right - left, bottom - top),
            3 => (side - bottom, left, bottom - top, right - left),
            _ => (left, top, right - left, bottom - top),
        }
    } else {
        (0, 0, side, side)
    };
    let pos = |v| u16::try_from(v).map(f32::from).map_err(|_| invalid());
    let transform = rotation
        .pre_scale(scale, scale)
        .post_translate(-pos(x)?, -pos(y)?);
    let mut canvas = Canvas {
        image: Pixmap::new(width, height).ok_or_else(invalid)?,
        transform,
        face,
    };
    if strip {
        canvas.rect([11., 48., 301., 98.], 12., TILE);
        canvas.input(&drawing.tools);
    } else if drawing.opened {
        canvas.panel(&drawing.tools);
    } else {
        canvas.launcher(pos(units)?, drawing.drag);
    }
    let (left, top) = if drawing.opened {
        ((meta.width - side) / 2 + x, (meta.height - side) / 2 + y)
    } else {
        (
            origin(drawing.x, meta.width, side),
            origin(drawing.y, meta.height, side),
        )
    };
    let pixels = straight_alpha(canvas.image);
    let index = |v| usize::try_from(v).map_err(|_| invalid());
    Ok(Patch::new(
        index(left)?,
        index(top)?,
        index(width)?,
        pixels,
        meta.pixel_format == XSIM_FRAME_BGRA,
    ))
}

fn paint([red, green, blue, alpha]: Ink) -> Paint<'static> {
    let mut brush = Paint::default();
    brush.set_color_rgba8(red, green, blue, alpha);
    brush
}

fn glyph(face: &FontArc, id: ab_glyph::GlyphId) -> Option<tiny_skia::Path> {
    let mut p = PathBuilder::new();
    let mut last = None;
    for curve in face.outline(id)?.curves {
        let first = match curve {
            OutlineCurve::Line(a, _)
            | OutlineCurve::Quad(a, _, _)
            | OutlineCurve::Cubic(a, _, _, _) => a,
        };
        if last != Some(first) {
            p.move_to(first.x, first.y);
        }
        last = Some(match curve {
            OutlineCurve::Line(_, a) => {
                p.line_to(a.x, a.y);
                a
            }
            OutlineCurve::Quad(_, a, b) => {
                p.quad_to(a.x, a.y, b.x, b.y);
                b
            }
            OutlineCurve::Cubic(_, a, b, c) => {
                p.cubic_to(a.x, a.y, b.x, b.y, c.x, c.y);
                c
            }
        });
    }
    p.finish()
}

impl Canvas<'_> {
    fn text(&mut self, at: (f32, f32), s: &str, size: f32, color: Ink, width: f32, center: bool) {
        let Some(face) = self.face else { return };
        let scale = size / face.units_per_em().unwrap_or(1000.);
        let advance = |ch| face.h_advance_unscaled(face.glyph_id(ch)) * scale;
        let mut shown = s;
        let mut length = s.chars().map(advance).sum::<f32>();
        let clip = length > width;
        if clip {
            length += advance('…');
        }
        while length > width {
            let mut chars = shown.chars();
            let Some(drop) = chars.next() else { return };
            length -= advance(drop);
            shown = chars.as_str();
        }
        let mut x = if center { at.0 - length / 2. } else { at.0 };
        for ch in clip.then_some('…').into_iter().chain(shown.chars()) {
            if let Some(path) = glyph(face, face.glyph_id(ch)) {
                let tx = self
                    .transform
                    .pre_translate(x, at.1 + 0.34 * size)
                    .pre_scale(scale, -scale);
                self.image
                    .fill_path(&path, &paint(color), FillRule::Winding, tx, None);
            }
            x += advance(ch);
        }
    }

    fn rect(&mut self, [x, y, right, bottom]: [f32; 4], radius: f32, color: Ink) {
        let mut path = PathBuilder::new();
        path.move_to(x + radius, y);
        path.line_to(right - radius, y);
        path.quad_to(right, y, right, y + radius);
        path.line_to(right, bottom - radius);
        path.quad_to(right, bottom, right - radius, bottom);
        path.line_to(x + radius, bottom);
        path.quad_to(x, bottom, x, bottom - radius);
        path.line_to(x, y + radius);
        path.quad_to(x, y, x + radius, y);
        path.close();
        if let Some(p) = path.finish() {
            self.image
                .fill_path(&p, &paint(color), FillRule::Winding, self.transform, None);
        }
    }
    fn grid(&mut self, x: f32, y: f32, edge: f32) {
        for (dx, dy, col) in [
            (-0.66, -0.66, BLUE),
            (0.66, -0.66, WHITE),
            (-0.66, 0.66, WHITE),
            (0.66, 0.66, WHITE),
        ] {
            let (left, top) = (x + edge * (dx - 0.5), y + edge * (dy - 0.5));
            self.rect([left, top, left + edge, top + edge], edge / 4., col);
        }
    }
    fn launcher(&mut self, s: f32, drag: bool) {
        self.rect(
            [0.25, 0.25, s - 0.25, s - 0.25],
            s * 0.34,
            [22, 25, 34, if drag { 215 } else { 144 }],
        );
        self.grid(s / 2., s / 2., s * 0.22);
    }

    fn panel(&mut self, t: &Tools) {
        self.rect([0.4, 0.4, 311.6, 311.6], 29., DARK);
        let main = t.page.is_empty();
        if main {
            self.grid(26., 23., 6.);
            self.text((60., 23.), "xsim", 15., WHITE, 45., true);
            self.text((119., 23.), "Controls", 14., GRAY, 70., true);
        } else if t.notice.is_empty() {
            self.text((18., 23.), &title(t), 15., WHITE, 170., false);
        } else {
            self.text((18., 23.), &t.notice, 11., BLUE, 170., false);
        }
        self.rect([192., 9., 254., 38.], 14., NAV);
        self.text(
            (223., 23.),
            if main { "Tools  ›" } else { "‹  Back" },
            13.,
            BLUE,
            60.,
            true,
        );
        self.rect([263., 9., 292., 38.], 14., TILE);
        self.text((277.5, 23.), "×", 20., WHITE, 27., true);
        if t.editing() {
            self.keyboard(t);
            return;
        }
        for (row, y) in t.buttons().as_chunks::<3>().0.iter().zip([88., 172., 256.]) {
            for (&key, x) in row.iter().zip([60., 156., 252.]) {
                self.button(x, y, key, main);
            }
        }
        if matches!(t.page, "decision" | "confirm") {
            self.text(
                (156., 170.),
                "Applies to the foreground app",
                14.,
                BLUE,
                280.,
                true,
            );
        }
    }
    fn input(&mut self, t: &Tools) {
        let hint = match t.page {
            "url" => "https://…  or  myapp://…",
            "launch" => "Bundle ID",
            "push" => "Alert for the current app",
            "location" => "Latitude, longitude",
            _ => "Text for the simulator",
        };
        if t.value.is_empty() {
            self.text((21., 72.), hint, 14., GRAY, 268., false);
        } else {
            self.text(
                (21., 72.),
                &format!("{}│", t.value),
                14.,
                WHITE,
                268.,
                false,
            );
        }
    }

    fn keyboard(&mut self, t: &Tools) {
        self.rect([11., 48., 301., 98.], 12., TILE);
        self.input(t);
        for (row, y) in t.rows().into_iter().zip([108., 144., 180., 216.]) {
            for (ch, col) in row.chars().zip(0u8..10) {
                let x = 11. + 29. * f32::from(col);
                self.rect([x + 1., y + 1., x + 27., y + 33.], 6., [64, 70, 83, 255]);
                self.text((x + 14., y + 16.), &ch.to_string(), 16., WHITE, 25., true);
            }
        }
        let toggle = if t.symbols { "ABC" } else { "#+=" };
        let submit = if t.page == "url" { "Open" } else { "Apply" };
        for (l, r, name) in [
            (11., 60., "Shift"),
            (60., 110., toggle),
            (110., 162., "Space"),
            (162., 214., "Del"),
            (214., 301., submit),
        ] {
            self.rect(
                [l + 1., 255., r - 2., 299.],
                9.,
                if name == submit {
                    [23, 109, 202, 255]
                } else {
                    TILE
                },
            );
            self.text(
                (f32::midpoint(l, r), 276.),
                name,
                12.,
                WHITE,
                r - l - 3.,
                true,
            );
        }
    }
    fn button(&mut self, x: f32, y: f32, key: &str, main: bool) {
        if key == "gap" {
            return;
        }
        let bg = match key {
            "terminate-now" => [82, 48, 57, 255],
            "home" => NAV,
            _ => TILE,
        };
        self.rect([x - 45., y - 39., x + 45., y + 39.], 16., bg);
        let (icon, name) = label(key);
        if main {
            self.device_icon(x, y - 10., key);
            self.text((x, y + 18.), name, 12., WHITE, 87., true);
        } else if !icon.is_empty() {
            self.text((x, y - 11.), icon, 24., BLUE, 82., true);
            self.text((x, y + 17.), name, 10.5, WHITE, 86., true);
        } else {
            let words = if name.is_empty() {
                capitalize(key)
            } else {
                name.to_owned()
            };
            let mut top = match words.split_whitespace().count() {
                1 => y,
                2 => y - 8.,
                _ => y - 16.,
            };
            for word in words.split_whitespace() {
                self.text((x, top), word, 12., WHITE, 84., true);
                top += 16.;
            }
        }
    }
    fn device_icon(&mut self, x: f32, y: f32, key: &str) {
        let mut line = |points: &[(f32, f32)], color| {
            let Some((&(a, b), rest)) = points.split_first() else {
                return;
            };
            let mut path = PathBuilder::new();
            path.move_to(a, b);
            for &(u, v) in rest {
                path.line_to(u, v);
            }
            let stroke = Stroke {
                width: 2.,
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Stroke::default()
            };
            if let Some(p) = path.finish() {
                self.image.stroke_path(
                    &p,
                    &paint(color),
                    &stroke,
                    self.transform.pre_translate(x, y),
                    None,
                );
            }
        };
        match key {
            "portrait" => {
                line(
                    &[(-8., -14.), (8., -14.), (8., 14.), (-8., 14.), (-8., -14.)],
                    WHITE,
                );
                line(&[(-3., 10.), (3., 10.)], WHITE);
            }
            "landscape_left" | "landscape_right" => {
                let s = if key == "landscape_left" { -1. } else { 1. };
                line(
                    &[
                        (-13., -3.),
                        (13., -3.),
                        (13., 13.),
                        (-13., 13.),
                        (-13., -3.),
                    ],
                    WHITE,
                );
                line(&[(s * 9., 2.), (s * 9., 8.)], WHITE);
                line(&[(-s * 8., -7.), (-s * 6., -11.), (s * 8., -11.)], BLUE);
                line(&[(s * 4., -15.), (s * 8., -11.), (s * 4., -7.)], BLUE);
            }
            _ => Self::utility_icon(key, line),
        }
    }
    fn utility_icon(key: &str, mut line: impl FnMut(&[(f32, f32)], Ink)) {
        match key {
            "home" => line(
                &[
                    (-14., 0.),
                    (0., -13.),
                    (14., 0.),
                    (10., 0.),
                    (10., 11.),
                    (3., 11.),
                    (3., 3.),
                    (-3., 3.),
                    (-3., 11.),
                    (-10., 11.),
                    (-10., 0.),
                    (-14., 0.),
                ],
                BLUE,
            ),
            "lock" => {
                line(
                    &[
                        (-7., -3.),
                        (-7., -10.),
                        (-3., -14.),
                        (3., -14.),
                        (7., -10.),
                        (7., -3.),
                    ],
                    WHITE,
                );
                line(
                    &[
                        (-10., -3.),
                        (10., -3.),
                        (10., 13.),
                        (-10., 13.),
                        (-10., -3.),
                    ],
                    WHITE,
                );
                line(&[(0., 3.), (0., 7.)], WHITE);
            }
            "app_switcher" => {
                line(&[(-6., -9.), (-14., -9.), (-14., 11.), (-6., 11.)], WHITE);
                line(
                    &[
                        (-6., -13.),
                        (13., -13.),
                        (13., 11.),
                        (-6., 11.),
                        (-6., -13.),
                    ],
                    WHITE,
                );
            }
            _ => Self::input_icon(key, line),
        }
    }
    fn input_icon(key: &str, mut line: impl FnMut(&[(f32, f32)], Ink)) {
        if key == "toggle_keyboard" {
            line(
                &[
                    (-15., -10.),
                    (15., -10.),
                    (15., 10.),
                    (-15., 10.),
                    (-15., -10.),
                ],
                WHITE,
            );
            for a in [-10., -5., 0., 5., 10.] {
                for b in [-5., 0.] {
                    line(&[(a - 1., b), (a + 1., b)], WHITE);
                }
            }
            line(&[(-7., 5.), (7., 5.)], WHITE);
        } else {
            line(
                &[
                    (-14., -5.),
                    (-9., -5.),
                    (-2., -11.),
                    (-2., 11.),
                    (-9., 5.),
                    (-14., 5.),
                    (-14., -5.),
                ],
                WHITE,
            );
            line(&[(3., 0.), (14., 0.)], BLUE);
            if key == "volume_up" {
                line(&[(8.5, -5.5), (8.5, 5.5)], BLUE);
            }
        }
    }
}
fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |c| {
        format!(
            "{}{}",
            c.to_ascii_uppercase(),
            chars.as_str().replace('-', " ")
        )
    })
}
fn title(t: &Tools) -> String {
    match t.page {
        "tools" => "Device tools",
        "more" => "More tools",
        "size" => "Text size",
        "url" => "Open URL",
        "launch" => "Launch app",
        "push" => "Send notification",
        "location" => "Set location",
        "clipboard" => "Write clipboard",
        "contrast" => "Increase contrast",
        "permission" => "App permission",
        "biometric" => "Biometrics",
        "confirm" => "Close active app?",
        _ => return format!("{} access", capitalize(t.permission)),
    }
    .to_owned()
}
fn label(key: &str) -> (&'static str, &'static str) {
    match key {
        "landscape_left" => ("", "Rotate left"),
        "portrait" => ("", "Portrait"),
        "landscape_right" => ("", "Rotate right"),
        "app_switcher" => ("", "Switcher"),
        "home" => ("", "Home"),
        "lock" => ("", "Lock"),
        "volume_down" => ("", "Volume −"),
        "volume_up" => ("", "Volume +"),
        "toggle_keyboard" => ("", "Keyboard"),
        "url" => ("↗", "Open URL"),
        "launch" => ("▷", "Launch app"),
        "capture" => ("▣", "Screenshot"),
        "light" => ("☼", "Light mode"),
        "dark" => ("☾", "Dark mode"),
        "size" => ("Aa", "Text size"),
        "shake" => ("≈", "Shake"),
        "location" => ("◎", "Location"),
        "more" => ("•••", "More"),
        "clipboard" => ("▤", "Clipboard"),
        "push" => ("♪", "Send push"),
        "biometric" => ("◌", "Biometrics"),
        "contrast" => ("◐", "Contrast"),
        "relaunch" => ("↻", "Relaunch"),
        "permission" => ("✓", "Permissions"),
        "reset-location" => ("⊗", "Clear location"),
        "terminate" => ("×", "Close app"),
        "tools" => ("‹", "Device tools"),
        "location-access" => ("", "Location"),
        "terminate-now" => ("", "Terminate"),
        "back" => ("", "Cancel"),
        "extra-extra-large" => ("", "XX large"),
        "accessibility-medium" => ("", "AX medium"),
        "accessibility-large" => ("", "AX large"),
        "accessibility-extra-large" => ("", "AX extra large"),
        _ => ("", ""),
    }
}

fn straight_alpha(image: Pixmap) -> Vec<u8> {
    let mut pixels = image.take();
    for [red, green, blue, alpha] in pixels.as_chunks_mut::<4>().0 {
        if *alpha != 255 && *alpha != 0 {
            for channel in [red, green, blue] {
                *channel = u8::try_from(
                    (u16::from(*channel) * 255 + u16::from(*alpha) / 2) / u16::from(*alpha),
                )
                .unwrap_or(255);
            }
        }
    }
    pixels
}
