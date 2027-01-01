//! The rounded corners of an iPhone's screen, for `simctl io --mask`.
use crate::a11y_ocr::decode_png_rgba;

/// What `--mask` does with the parts of the picture that the corners of the screen hide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mask {
    #[default]
    Ignored,
    Alpha,
    Black,
}

impl Mask {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "ignored" => Self::Ignored,
            "alpha" => Self::Alpha,
            "black" => Self::Black,
            _ => return None,
        })
    }
}

/// Pixels of the shorter and the longer side, and the corner radius in pixels. The radii are the ones
/// in `runtime/device_types.py`. Every other screen here has square corners.
const ROUNDED: [((u32, u32), f64); 10] = [
    ((828, 1792), 83.0),
    // The iPhone 12 mini and 13 mini draw as many pixels and have a slightly larger radius, 132.
    ((1125, 2436), 117.0),
    ((1170, 2532), 142.0),
    ((1179, 2556), 165.0),
    ((1206, 2622), 186.0),
    ((1242, 2688), 117.0),
    ((1260, 2736), 186.0),
    ((1284, 2778), 160.0),
    ((1290, 2796), 165.0),
    ((1320, 2868), 186.0),
];

/// Apple's corners bend gradually. This is the published outline of one with radius 1, from the edge at the top
/// to the edge on the left: three Bezier curves, each beginning where the one before ends.
const OUTLINE: [(f64, f64); 10] = [
    (1.528_664_83, 0.0),
    (1.088_492_96, 0.0),
    (0.868_406_94, 0.0),
    (0.631_493_79, 0.074_911_39),
    (0.372_823_83, 0.169_059_56),
    (0.169_059_56, 0.372_823_83),
    (0.074_911_39, 0.631_493_79),
    (0.0, 0.868_406_94),
    (0.0, 1.088_492_96),
    (0.0, 1.528_664_83),
];
const STEPS: u32 = 64;
/// No corner reaches further than this many pixels.
const MAX_REACH: u32 = 512;
/// Each row of pixels is measured this many times.
const LINES: u32 = 8;

/// How much of each pixel in the top left corner belongs to the screen, 255 for all of it.
struct Corner {
    size: usize,
    shares: Vec<u8>,
}

impl Corner {
    fn new(radius: f64) -> Self {
        let outline = outline(radius);
        let reach = radius * OUTLINE[0].0;
        let reach = (0..MAX_REACH).find(|size| f64::from(*size) >= reach);
        let reach = reach.unwrap_or(MAX_REACH);
        let mut shares = Vec::new();
        for y in 0..reach {
            let edges: Vec<f64> = (0..LINES)
                .map(|line| {
                    edge_at(
                        &outline,
                        f64::from(y) + (f64::from(line) + 0.5) / f64::from(LINES),
                    )
                })
                .collect();
            for x in 0..reach {
                let inside = |edge: &f64| (f64::from(x) + 1.0 - edge).clamp(0.0, 1.0);
                let share = edges.iter().map(inside).sum::<f64>() / f64::from(LINES);
                shares.push(to_byte(share * 255.0));
            }
        }
        Self {
            size: usize::try_from(reach).unwrap_or_default(),
            shares,
        }
    }

    /// The share of a pixel that is this far from the nearest edges at the side and at the top or bottom.
    fn share(&self, x: usize, y: usize) -> u8 {
        if x >= self.size || y >= self.size {
            return u8::MAX;
        }
        self.shares
            .get(y * self.size + x)
            .copied()
            .unwrap_or(u8::MAX)
    }
}

fn to_byte(value: f64) -> u8 {
    (0..=u8::MAX)
        .rev()
        .find(|byte| f64::from(*byte) <= value + 0.5)
        .unwrap_or_default()
}

/// Points on the outline, from the top edge to the left edge.
fn outline(radius: f64) -> Vec<(f64, f64)> {
    let mut points = Vec::new();
    for curve in OUTLINE.windows(4).step_by(3) {
        for step in 0..=STEPS {
            let t = f64::from(step) / f64::from(STEPS);
            let s = 1.0 - t;
            let weights = [s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t];
            let (mut x, mut y) = (0.0, 0.0);
            for (weight, point) in weights.iter().zip(curve) {
                x += radius * weight * point.0;
                y += radius * weight * point.1;
            }
            points.push((x, y));
        }
    }
    points
}

/// Where the screen begins on the line `y`.
fn edge_at(outline: &[(f64, f64)], y: f64) -> f64 {
    for pair in outline.windows(2) {
        if let [(x0, y0), (x1, y1)] = pair
            && *y1 >= y
            && y1 > y0
        {
            return x0 + (x1 - x0) * ((y - y0) / (y1 - y0)).clamp(0.0, 1.0);
        }
    }
    0.0
}

fn corner(width: u32, height: u32) -> Option<Corner> {
    let size = (width.min(height), width.max(height));
    let (_, radius) = ROUNDED.iter().find(|(known, _)| *known == size)?;
    Some(Corner::new(*radius))
}

/// Change every pixel in the four corners of an RGBA picture, given how much of it belongs to the screen.
fn for_corners(pixels: &mut [u8], width: u32, height: u32, change: impl Fn(&mut [u8; 4], u8)) {
    let (Some(corner), Ok(width), Ok(height)) = (
        corner(width, height),
        usize::try_from(width),
        usize::try_from(height),
    ) else {
        return;
    };
    for (y, row) in pixels.chunks_exact_mut(width * 4).enumerate() {
        let from_edge = y.min(height.saturating_sub(y + 1));
        if from_edge >= corner.size {
            continue;
        }
        for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let share = corner.share(x.min(width - 1 - x), from_edge);
            if share < u8::MAX {
                change(pixel, share);
            }
        }
    }
}

/// Apply `mask` to a PNG picture of the screen.
pub(crate) fn apply(png: Vec<u8>, mask: Mask) -> Result<Vec<u8>, String> {
    if mask == Mask::Ignored {
        return Ok(png);
    }
    let mut image = decode_png_rgba(&png)?;
    for_corners(
        &mut image.pixels,
        image.width,
        image.height,
        |pixel, share| {
            let [red, green, blue, alpha] = pixel;
            if mask == Mask::Alpha && share > 0 {
                *alpha = share;
                return;
            }
            for channel in [red, green, blue] {
                *channel = scaled(*channel, share);
            }
            if mask == Mask::Alpha {
                *alpha = 0;
            }
        },
    );
    encode(&image.pixels, image.width, image.height)
}

/// A picture that is black where the corners hide the screen and transparent elsewhere, to lay over a video.
/// `None` for a screen with square corners.
pub(crate) fn overlay(width: u32, height: u32) -> Result<Option<Vec<u8>>, String> {
    let side = |side: u32| usize::try_from(side).unwrap_or_default();
    if corner(width, height).is_none() {
        return Ok(None);
    }
    let mut pixels = vec![0; side(width) * side(height) * 4];
    for_corners(&mut pixels, width, height, |pixel, share| {
        pixel[3] = u8::MAX - share;
    });
    encode(&pixels, width, height).map(Some)
}

fn scaled(channel: u8, share: u8) -> u8 {
    let product = u16::from(channel) * u16::from(share);
    u8::try_from((product + 127) / 255).unwrap_or(u8::MAX)
}

fn encode(pixels: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_compression(png::Compression::Fast);
    let written = encoder.write_header().and_then(|mut writer| {
        writer.write_image_data(pixels)?;
        writer.finish()
    });
    written.map_err(|err| format!("write the masked picture: {err}"))?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: u32 = 1206;
    const HEIGHT: u32 = 2622;

    fn screen(width: u32, height: u32) -> Vec<u8> {
        let pixels = [200, 100, 50, 255].repeat(usize::try_from(width * height).unwrap());
        encode(&pixels, width, height).unwrap()
    }

    fn pixel(png: &[u8], x: u32, y: u32) -> [u8; 4] {
        let image = decode_png_rgba(png).unwrap();
        let at = usize::try_from((y * image.width + x) * 4).unwrap();
        *image.pixels.get(at..).unwrap().first_chunk().unwrap()
    }

    #[test]
    fn the_corners_of_the_screen_are_cut_on_all_four_sides() {
        let black = apply(screen(WIDTH, HEIGHT), Mask::Black).unwrap();
        let alpha = apply(screen(WIDTH, HEIGHT), Mask::Alpha).unwrap();
        for (x, y) in [
            (0, 0),
            (WIDTH - 1, 0),
            (0, HEIGHT - 1),
            (WIDTH - 1, HEIGHT - 1),
        ] {
            assert_eq!(pixel(&black, x, y), [0, 0, 0, 255]);
            assert_eq!(pixel(&alpha, x, y), [0; 4]);
        }
        for (x, y) in [
            (WIDTH / 2, 0),
            (0, HEIGHT / 2),
            (100, 100),
            (WIDTH - 101, HEIGHT - 101),
        ] {
            assert_eq!(pixel(&black, x, y), [200, 100, 50, 255]);
            assert_eq!(pixel(&alpha, x, y), [200, 100, 50, 255]);
        }
    }

    #[test]
    fn the_outline_has_the_radius_and_soft_edges() {
        let corner = Corner::new(186.0);
        // On the diagonal a circle with this radius begins at 186 * (1 - sqrt(1/2)) = 54.5.
        let first = (0..corner.size)
            .find(|at| corner.share(*at, *at) > 0)
            .unwrap();
        assert!((53..=56).contains(&first), "{first}");
        assert!(corner.shares.iter().any(|share| (1..255).contains(share)));
        for y in 0..corner.size {
            for x in 0..corner.size {
                let (share, mirrored) = (corner.share(x, y), corner.share(y, x));
                assert!(
                    share.abs_diff(mirrored) <= 24,
                    "{x} {y}: {share} {mirrored}"
                );
            }
        }
    }

    #[test]
    fn a_turned_screen_is_cut_and_a_square_one_is_not() {
        let turned = apply(screen(HEIGHT, WIDTH), Mask::Black).unwrap();
        assert_eq!(pixel(&turned, 0, 0), [0, 0, 0, 255]);
        let square = apply(screen(750, 1334), Mask::Alpha).unwrap();
        assert_eq!(pixel(&square, 0, 0), [200, 100, 50, 255]);
        assert_eq!(overlay(750, 1334), Ok(None));
        let same = screen(WIDTH, HEIGHT);
        assert_eq!(apply(same.clone(), Mask::Ignored), Ok(same));
    }

    #[test]
    fn the_overlay_of_a_video_hides_only_the_corners() {
        let overlay = overlay(WIDTH, HEIGHT).unwrap().unwrap();
        assert_eq!(pixel(&overlay, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&overlay, WIDTH / 2, HEIGHT / 2), [0; 4]);
    }

    #[test]
    fn the_radii_match_our_device_table() {
        let table = include_str!("../../../runtime/device_types.py");
        let mut seen = 0;
        for line in table
            .lines()
            .filter(|line| line.trim_start().starts_with("Phone(\""))
            // See the note in the table.
            .filter(|line| !line.contains(" mini\""))
        {
            let after_name = line.split("\", ").nth(3).unwrap();
            let fields: Vec<&str> = after_name.split([',', ')']).map(str::trim).collect();
            let number = |at: usize| fields.get(at).unwrap().parse::<u32>().unwrap();
            let radius = *fields.get(6).unwrap();
            let points = radius.split_once(" / ").map_or_else(
                || radius.parse::<f64>().unwrap(),
                |(a, b)| a.parse::<f64>().unwrap() / b.parse::<f64>().unwrap(),
            );
            let ours = ROUNDED
                .iter()
                .find(|(size, _)| *size == (number(0), number(1)));
            let ours = ours.map_or(0.0, |(_, radius)| *radius);
            assert!(
                (points * f64::from(number(2)) - ours).abs() < 0.001,
                "{line}"
            );
            seen += 1;
        }
        assert!(seen >= 29, "{seen}");
    }
}
