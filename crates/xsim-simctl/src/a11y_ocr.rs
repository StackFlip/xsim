#![forbid(unsafe_code)]
//! Pure-Rust PNG decoder, WCAG 2.1 pixel contrast estimator, and bitmap OCR engine.

use std::io::Cursor;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

/// Pixel-space bounding box (`x, y` top-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundsPx {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl BoundsPx {
    /// Center pixel coordinates `(cx, cy)`.
    #[must_use]
    pub const fn center(self) -> (u32, u32) {
        (
            self.x.saturating_add(self.width / 2),
            self.y.saturating_add(self.height / 2),
        )
    }
}

/// Decoded RGBA8 screenshot frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Extracted OCR text region in pixel coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrRegion {
    pub text: String,
    pub bounds_px: BoundsPx,
    pub confidence_pct: u8,
}

#[derive(Debug, Clone, Copy)]
struct GlyphMask {
    ch: char,
    rows: [u8; 7],
}

const GLYPHS: &[GlyphMask] = &[
    GlyphMask {
        ch: '0',
        rows: [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
    },
    GlyphMask {
        ch: '1',
        rows: [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
    },
    GlyphMask {
        ch: '2',
        rows: [0x0e, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1f],
    },
    GlyphMask {
        ch: '3',
        rows: [0x1f, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0e],
    },
    GlyphMask {
        ch: '4',
        rows: [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
    },
    GlyphMask {
        ch: '5',
        rows: [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
    },
    GlyphMask {
        ch: '6',
        rows: [0x06, 0x08, 0x10, 0x1e, 0x11, 0x11, 0x0e],
    },
    GlyphMask {
        ch: '7',
        rows: [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
    },
    GlyphMask {
        ch: '8',
        rows: [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
    },
    GlyphMask {
        ch: '9',
        rows: [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x0c],
    },
    GlyphMask {
        ch: 'A',
        rows: [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
    },
    GlyphMask {
        ch: 'B',
        rows: [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e],
    },
    GlyphMask {
        ch: 'C',
        rows: [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
    },
    GlyphMask {
        ch: 'D',
        rows: [0x1c, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1c],
    },
    GlyphMask {
        ch: 'E',
        rows: [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
    },
    GlyphMask {
        ch: 'F',
        rows: [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10],
    },
    GlyphMask {
        ch: 'G',
        rows: [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
    },
    GlyphMask {
        ch: 'H',
        rows: [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
    },
    GlyphMask {
        ch: 'I',
        rows: [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
    },
    GlyphMask {
        ch: 'J',
        rows: [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0c],
    },
    GlyphMask {
        ch: 'K',
        rows: [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
    },
    GlyphMask {
        ch: 'L',
        rows: [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
    },
    GlyphMask {
        ch: 'M',
        rows: [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
    },
    GlyphMask {
        ch: 'N',
        rows: [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
    },
    GlyphMask {
        ch: 'O',
        rows: [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
    },
    GlyphMask {
        ch: 'P',
        rows: [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
    },
    GlyphMask {
        ch: 'Q',
        rows: [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d],
    },
    GlyphMask {
        ch: 'R',
        rows: [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
    },
    GlyphMask {
        ch: 'S',
        rows: [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
    },
    GlyphMask {
        ch: 'T',
        rows: [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
    },
    GlyphMask {
        ch: 'U',
        rows: [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
    },
    GlyphMask {
        ch: 'V',
        rows: [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04],
    },
    GlyphMask {
        ch: 'W',
        rows: [0x11, 0x11, 0x11, 0x15, 0x15, 0x1b, 0x11],
    },
    GlyphMask {
        ch: 'X',
        rows: [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11],
    },
    GlyphMask {
        ch: 'Y',
        rows: [0x11, 0x11, 0x0a, 0x04, 0x04, 0x04, 0x04],
    },
    GlyphMask {
        ch: 'Z',
        rows: [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
    },
    GlyphMask {
        ch: 'a',
        rows: [0x00, 0x00, 0x0e, 0x01, 0x0f, 0x11, 0x0f],
    },
    GlyphMask {
        ch: 'b',
        rows: [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x1e],
    },
    GlyphMask {
        ch: 'c',
        rows: [0x00, 0x00, 0x0e, 0x10, 0x10, 0x11, 0x0e],
    },
    GlyphMask {
        ch: 'd',
        rows: [0x01, 0x01, 0x0d, 0x13, 0x11, 0x11, 0x0f],
    },
    GlyphMask {
        ch: 'e',
        rows: [0x00, 0x00, 0x0e, 0x11, 0x1f, 0x10, 0x0e],
    },
    GlyphMask {
        ch: 'f',
        rows: [0x06, 0x09, 0x08, 0x1c, 0x08, 0x08, 0x08],
    },
    GlyphMask {
        ch: 'g',
        rows: [0x00, 0x0f, 0x11, 0x11, 0x0f, 0x01, 0x0e],
    },
    GlyphMask {
        ch: 'h',
        rows: [0x10, 0x10, 0x16, 0x19, 0x11, 0x11, 0x11],
    },
    GlyphMask {
        ch: 'i',
        rows: [0x04, 0x00, 0x0c, 0x04, 0x04, 0x04, 0x0e],
    },
    GlyphMask {
        ch: 'j',
        rows: [0x02, 0x00, 0x06, 0x02, 0x02, 0x12, 0x0c],
    },
    GlyphMask {
        ch: 'k',
        rows: [0x10, 0x10, 0x12, 0x14, 0x18, 0x14, 0x12],
    },
    GlyphMask {
        ch: 'l',
        rows: [0x0c, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
    },
    GlyphMask {
        ch: 'm',
        rows: [0x00, 0x00, 0x1a, 0x15, 0x15, 0x11, 0x11],
    },
    GlyphMask {
        ch: 'n',
        rows: [0x00, 0x00, 0x16, 0x19, 0x11, 0x11, 0x11],
    },
    GlyphMask {
        ch: 'o',
        rows: [0x00, 0x00, 0x0e, 0x11, 0x11, 0x11, 0x0e],
    },
    GlyphMask {
        ch: 'p',
        rows: [0x00, 0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10],
    },
    GlyphMask {
        ch: 'q',
        rows: [0x00, 0x0d, 0x13, 0x13, 0x0f, 0x01, 0x01],
    },
    GlyphMask {
        ch: 'r',
        rows: [0x00, 0x00, 0x16, 0x19, 0x10, 0x10, 0x10],
    },
    GlyphMask {
        ch: 's',
        rows: [0x00, 0x00, 0x0e, 0x10, 0x0e, 0x01, 0x1e],
    },
    GlyphMask {
        ch: 't',
        rows: [0x08, 0x08, 0x1c, 0x08, 0x08, 0x09, 0x06],
    },
    GlyphMask {
        ch: 'u',
        rows: [0x00, 0x00, 0x11, 0x11, 0x11, 0x13, 0x0d],
    },
    GlyphMask {
        ch: 'v',
        rows: [0x00, 0x00, 0x11, 0x11, 0x11, 0x0a, 0x04],
    },
    GlyphMask {
        ch: 'w',
        rows: [0x00, 0x00, 0x11, 0x11, 0x15, 0x15, 0x0a],
    },
    GlyphMask {
        ch: 'x',
        rows: [0x00, 0x00, 0x11, 0x0a, 0x04, 0x0a, 0x11],
    },
    GlyphMask {
        ch: 'y',
        rows: [0x00, 0x11, 0x11, 0x11, 0x0f, 0x01, 0x0e],
    },
    GlyphMask {
        ch: 'z',
        rows: [0x00, 0x00, 0x1f, 0x02, 0x04, 0x08, 0x1f],
    },
    GlyphMask {
        ch: '.',
        rows: [0x00, 0x00, 0x00, 0x00, 0x00, 0x0c, 0x0c],
    },
    GlyphMask {
        ch: ':',
        rows: [0x00, 0x0c, 0x0c, 0x00, 0x0c, 0x0c, 0x00],
    },
    GlyphMask {
        ch: '/',
        rows: [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
    },
    GlyphMask {
        ch: '-',
        rows: [0x00, 0x00, 0x00, 0x1f, 0x00, 0x00, 0x00],
    },
    GlyphMask {
        ch: '+',
        rows: [0x00, 0x04, 0x04, 0x1f, 0x04, 0x04, 0x00],
    },
    GlyphMask {
        ch: '!',
        rows: [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
    },
    GlyphMask {
        ch: '?',
        rows: [0x0e, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
    },
    GlyphMask {
        ch: '%',
        rows: [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
    },
];

/// Lookup a `5x7` ASCII glyph mask used for bitmap OCR matching and synthetic rendering.
#[must_use]
pub fn glyph_bitmap_5x7(ch: char) -> Option<[u8; 7]> {
    GLYPHS.iter().find(|g| g.ch == ch).map(|g| g.rows)
}

const MAX_OCR_PNG_DIM: u32 = 8192;
const MAX_OCR_PNG_BYTES: usize = 128 * 1024 * 1024;

pub(crate) fn check_ocr_dimensions(width: u32, height: u32) -> Result<(), String> {
    if !(1..=MAX_OCR_PNG_DIM).contains(&width) || !(1..=MAX_OCR_PNG_DIM).contains(&height) {
        return Err(format!("invalid OCR PNG dimensions: {width}x{height}"));
    }
    // Grayscale and RGB frames also need room for the expanded RGBA pixels.
    if u64::from(width) * u64::from(height) * 4 > MAX_OCR_PNG_BYTES as u64 {
        return Err("OCR PNG exceeds RGBA byte limit".to_owned());
    }
    Ok(())
}

/// Decode a PNG payload into tight `RGBA8` pixels using pure-Rust `png`.
///
/// # Errors
/// Returns an error string when PNG decoding fails or output geometry overflows.
pub fn decode_png_rgba(png_bytes: &[u8]) -> Result<RgbaImage, String> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_ignore_text_chunk(true);
    let header = decoder
        .read_header_info()
        .map_err(|err| format!("decode PNG header: {err}"))?;
    check_ocr_dimensions(header.width, header.height)?;
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("decode PNG header: {err}"))?;
    if reader.info().animation_control.is_some() {
        return Err("expected a single PNG screenshot".into());
    }
    let buf_len = reader
        .output_buffer_size()
        .filter(|&len| len <= MAX_OCR_PNG_BYTES)
        .ok_or_else(|| "OCR PNG exceeds frame byte limit".to_owned())?;
    let mut raw = vec![0_u8; buf_len];
    let info = reader
        .next_frame(&mut raw)
        .map_err(|err| format!("decode PNG frame: {err}"))?;
    reader
        .finish()
        .map_err(|err| format!("decode PNG trailer: {err}"))?;
    check_ocr_dimensions(info.width, info.height)?;
    if info.buffer_size() > raw.len() {
        return Err("truncated PNG frame output".to_owned());
    }
    raw.truncate(info.buffer_size());
    let pixels = convert_to_rgba8(raw, info.color_type, info.width, info.height)?;
    Ok(RgbaImage {
        width: info.width,
        height: info.height,
        pixels,
    })
}

fn convert_to_rgba8(
    bytes: Vec<u8>,
    color_type: png::ColorType,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    let pixel_count = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .ok_or_else(|| "PNG dimension overflow".to_owned())?;
    let mut out = Vec::new();
    if color_type != png::ColorType::Rgba {
        out.reserve_exact(pixel_count.saturating_mul(4));
    }
    match color_type {
        png::ColorType::Rgba => out = bytes,
        png::ColorType::Rgb => {
            for px in bytes.as_chunks::<3>().0.iter().take(pixel_count) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in bytes.as_chunks::<2>().0.iter().take(pixel_count) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &lum in bytes.iter().take(pixel_count) {
                out.extend_from_slice(&[lum, lum, lum, 255]);
            }
        }
        png::ColorType::Indexed => {
            return Err("unexpected unexpanded indexed PNG buffer".to_owned());
        }
    }
    if out.len() != pixel_count.saturating_mul(4) {
        return Err("incomplete decoded RGBA buffer".to_owned());
    }
    Ok(out)
}

/// Convert an sRGB byte channel (`0..=255`) into linear light intensity per WCAG 2.1.
#[must_use]
pub fn srgb_channel_linear(channel: u8) -> f64 {
    let norm = f64::from(channel) / 255.0;
    if norm <= 0.04045 {
        norm / 12.92
    } else {
        ((norm + 0.055) / 1.055).powf(2.4)
    }
}

/// Compute ITU-R BT.709 relative luminance (`0.0..=1.0`) per WCAG 2.1.
#[must_use]
pub fn relative_luminance(r: u8, g: u8, b: u8) -> f64 {
    static LINEAR: LazyLock<[f64; 256]> = LazyLock::new(|| {
        let mut table = [0.0; 256];
        for (slot, byte) in table.iter_mut().zip(0..=u8::MAX) {
            *slot = srgb_channel_linear(byte);
        }
        table
    });
    let table = &*LINEAR;
    let linear = |channel: u8| table.get(usize::from(channel)).copied().unwrap_or_default();
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

/// Compute WCAG 2.1 contrast ratio (`1.0..=21.0`) from two relative luminances.
#[must_use]
pub fn contrast_ratio_from_luminance(l1: f64, l2: f64) -> f64 {
    let hi = l1.max(l2);
    let lo = l1.min(l2);
    (hi + 0.05) / (lo + 0.05)
}

fn pixel_rgb(img: &RgbaImage, px: u32, py: u32) -> Option<(u8, u8, u8)> {
    if px >= img.width || py >= img.height {
        return None;
    }
    let idx = (usize::try_from(py).ok()? * usize::try_from(img.width).ok()?
        + usize::try_from(px).ok()?)
        * 4;
    let red = *img.pixels.get(idx)?;
    let green = *img.pixels.get(idx + 1)?;
    let blue = *img.pixels.get(idx + 2)?;
    Some((red, green, blue))
}

/// Estimate foreground-vs-background WCAG 2.1 contrast ratio inside a pixel bounding box.
#[must_use]
pub fn estimate_region_contrast(img: &RgbaImage, bounds: BoundsPx) -> Option<f64> {
    if bounds.width < 2 || bounds.height < 2 || bounds.x >= img.width || bounds.y >= img.height {
        return None;
    }
    let x1 = bounds.x.saturating_add(bounds.width).min(img.width);
    let y1 = bounds.y.saturating_add(bounds.height).min(img.height);
    let mut border_lums = Vec::new();
    let mut sample = |x, y| {
        if let Some((r, g, b)) = pixel_rgb(img, x, y) {
            border_lums.push(relative_luminance(r, g, b));
        }
    };
    for y in bounds.y..y1 {
        if y == bounds.y || y + 1 == y1 {
            for x in bounds.x..x1 {
                sample(x, y);
            }
        } else {
            sample(bounds.x, y);
            if x1 - bounds.x > 1 {
                sample(x1 - 1, y);
            }
        }
    }
    let bg_lum = median_f64(&mut border_lums)?;
    let mut best_fg = bg_lum;
    let mut best_delta = 0.0_f64;
    // Visit in raster order to keep the first foreground pixel on ties.
    for y in bounds.y..y1 {
        for x in bounds.x..x1 {
            if let Some((r, g, b)) = pixel_rgb(img, x, y) {
                let lum = relative_luminance(r, g, b);
                let delta = (lum - bg_lum).abs();
                if delta > best_delta {
                    best_delta = delta;
                    best_fg = lum;
                }
            }
        }
    }
    Some(contrast_ratio_from_luminance(best_fg, bg_lum))
}

fn median_f64(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let (_, median, _) = values.select_nth_unstable_by(values.len() / 2, f64::total_cmp);
    Some(*median)
}

/// Extract horizontal and column-segmented OCR text regions across an RGBA image.
#[must_use]
pub fn extract_ocr_regions(img: &RgbaImage) -> Vec<OcrRegion> {
    let bounds = BoundsPx {
        x: 0,
        y: 0,
        width: img.width,
        height: img.height,
    };
    extract_ocr_regions_in_bounds(img, bounds)
}

/// Extract OCR text regions restricted to `bounds`.
#[must_use]
pub fn extract_ocr_regions_in_bounds(img: &RgbaImage, bounds: BoundsPx) -> Vec<OcrRegion> {
    let x1 = bounds.x.saturating_add(bounds.width).min(img.width);
    let y1 = bounds.y.saturating_add(bounds.height).min(img.height);
    if bounds.x >= x1 || bounds.y >= y1 {
        return Vec::new();
    }
    let roi_w = usize::try_from(x1 - bounds.x).unwrap_or(0);
    let roi_h = usize::try_from(y1 - bounds.y).unwrap_or(0);
    let mask = binarize_region_mask(img, bounds.x, bounds.y, roi_w, roi_h);
    let bands = find_row_bands(&mask, roi_w, roi_h);
    let mut regions = Vec::new();
    for (row0, row1) in bands {
        if let Some(region) = recognize_band(&mask, roi_w, bounds.x, bounds.y, row0, row1) {
            regions.push(region);
        }
    }
    regions
}

/// Recognize text inside `bounds` joined as a single trimmed string (empty if none detected).
#[must_use]
pub fn recognize_region_text(img: &RgbaImage, bounds: BoundsPx) -> String {
    extract_ocr_regions_in_bounds(img, bounds)
        .into_iter()
        .map(|r| r.text)
        .collect::<Vec<_>>()
        .join(" ")
}

fn binarize_region_mask(img: &RgbaImage, x0: u32, y0: u32, width: usize, height: usize) -> Vec<u8> {
    let mut lum = vec![0_u8; width.saturating_mul(height)];
    let mut hist = [0_u32; 256];
    for ry in 0..height {
        for rx in 0..width {
            let px = x0 + u32::try_from(rx).unwrap_or(0);
            let py = y0 + u32::try_from(ry).unwrap_or(0);
            let (r, g, b) = pixel_rgb(img, px, py).unwrap_or((0, 0, 0));
            let y8 = u8::try_from(
                ((77 * u32::from(r) + 150 * u32::from(g) + 29 * u32::from(b)) >> 8).min(255),
            )
            .unwrap_or(0);
            if let Some(slot) = lum.get_mut(ry * width + rx) {
                *slot = y8;
            }
            if let Some(cnt) = hist.get_mut(usize::from(y8)) {
                *cnt = cnt.saturating_add(1);
            }
        }
    }
    let bg = hist
        .iter()
        .enumerate()
        .max_by_key(|&(_, count)| count)
        .map_or(255_u8, |(idx, _)| u8::try_from(idx).unwrap_or(255));
    // Each luminance bin contributes to exactly one distance from the background.
    let mut distances = [0_u32; 256];
    for (value, count) in (0..=u8::MAX).zip(hist) {
        if let Some(slot) = distances.get_mut(usize::from(value.abs_diff(bg))) {
            *slot = slot.saturating_add(count);
        }
    }
    let thresh = otsu_diff_threshold(&distances, lum.len()).max(28);
    for value in &mut lum {
        *value = u8::from(value.abs_diff(bg) >= thresh);
    }
    lum
}

fn otsu_diff_threshold(hist: &[u32; 256], count: usize) -> u8 {
    let total = u32::try_from(count).unwrap_or(u32::MAX).max(1);
    let total_sum: f64 = hist
        .iter()
        .enumerate()
        .map(|(v, &c)| f64::from(u32::try_from(v).unwrap_or(0)) * f64::from(c))
        .sum();
    let mut sum_bg = 0.0_f64;
    let mut bg_weight = 0_u32;
    let mut best_var = -1.0_f64;
    let mut best_t = 40_u8;
    for (t, &cnt) in hist.iter().enumerate() {
        bg_weight = bg_weight.saturating_add(cnt);
        if bg_weight == 0 {
            continue;
        }
        let fg_weight = total.saturating_sub(bg_weight);
        if fg_weight == 0 {
            break;
        }
        sum_bg += f64::from(u32::try_from(t).unwrap_or(0)) * f64::from(cnt);
        let bg_mean = sum_bg / f64::from(bg_weight);
        let fg_mean = (total_sum - sum_bg) / f64::from(fg_weight);
        let var =
            f64::from(bg_weight) * f64::from(fg_weight) * (bg_mean - fg_mean) * (bg_mean - fg_mean);
        if var > best_var {
            best_var = var;
            best_t = u8::try_from(t).unwrap_or(40);
        }
    }
    best_t
}

fn find_row_bands(mask: &[u8], width: usize, height: usize) -> Vec<(usize, usize)> {
    let mut active_rows = Vec::with_capacity(height);
    for y in 0..height {
        let row = mask.get(y * width..(y + 1) * width).unwrap_or(&[]);
        active_rows.push(row.contains(&1));
    }
    let mut bands = Vec::new();
    let mut start: Option<usize> = None;
    let mut gap = 0_usize;
    for (y, &has_ink) in active_rows.iter().enumerate() {
        if has_ink {
            if start.is_none() {
                start = Some(y);
            }
            gap = 0;
        } else if let Some(s) = start {
            gap += 1;
            if gap > 2 {
                let end = y.saturating_sub(gap);
                if end.saturating_sub(s) >= 2 {
                    bands.push((s, end));
                }
                start = None;
                gap = 0;
            }
        }
    }
    if let Some(s) = start {
        let end = height.saturating_sub(gap + 1);
        if end.saturating_sub(s) >= 2 {
            bands.push((s, end));
        }
    }
    bands
}

fn recognize_band(
    mask: &[u8],
    stride: usize,
    base_x: u32,
    base_y: u32,
    row0: usize,
    row1: usize,
) -> Option<OcrRegion> {
    let col_boxes = find_glyph_columns(mask, stride, row0, row1);
    if col_boxes.is_empty() {
        return None;
    }
    let widths: Vec<usize> = col_boxes
        .iter()
        .map(|&(c0, c1, _, _)| c1 - c0 + 1)
        .collect();
    let median_w = median_usize(&widths).max(2);
    let band_h = row1 - row0 + 1;
    let mut text = String::new();
    let mut conf_sum = 0_u32;
    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0_usize;
    let mut max_y = 0_usize;
    let mut prev_c1: Option<usize> = None;
    for (c0, c1, gy0, gy1) in col_boxes {
        if let Some(prev) = prev_c1
            && c0.saturating_sub(prev + 1) >= (median_w * 3).div_ceil(4).max(2)
        {
            text.push(' ');
        }
        let gbox = GlyphBox {
            col_start: c0,
            col_end: c1,
            row_top: gy0,
            row_bot: gy1,
        };
        let (ch, conf) = classify_glyph_box(mask, stride, gbox, row0, band_h);
        text.push(ch);
        conf_sum = conf_sum.saturating_add(u32::from(conf));
        min_x = min_x.min(c0);
        min_y = min_y.min(gy0);
        max_x = max_x.max(c1);
        max_y = max_y.max(gy1);
        prev_c1 = Some(c1);
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let avg_conf =
        u8::try_from(conf_sum / u32::try_from(widths.len()).unwrap_or(1).max(1)).unwrap_or(0);
    Some(OcrRegion {
        text: trimmed.to_owned(),
        bounds_px: BoundsPx {
            x: base_x.saturating_add(u32::try_from(min_x).unwrap_or(0)),
            y: base_y.saturating_add(u32::try_from(min_y).unwrap_or(0)),
            width: u32::try_from(max_x.saturating_sub(min_x) + 1).unwrap_or(0),
            height: u32::try_from(max_y.saturating_sub(min_y) + 1).unwrap_or(0),
        },
        confidence_pct: avg_conf,
    })
}

fn find_glyph_columns(
    mask: &[u8],
    stride: usize,
    row0: usize,
    row1: usize,
) -> Vec<(usize, usize, usize, usize)> {
    let mut cols = Vec::new();
    let mut cur_start: Option<usize> = None;
    for x in 0..stride {
        let mut active = false;
        for y in row0..=row1 {
            if mask.get(y * stride + x).copied() == Some(1) {
                active = true;
                break;
            }
        }
        if active && cur_start.is_none() {
            cur_start = Some(x);
        } else if !active
            && let Some(c0) = cur_start.take()
            && let Some((gy0, gy1)) = vertical_tight_bounds(mask, stride, c0, x - 1, row0, row1)
        {
            cols.push((c0, x - 1, gy0, gy1));
        }
    }
    if let Some(c0) = cur_start
        && let Some((gy0, gy1)) =
            vertical_tight_bounds(mask, stride, c0, stride.saturating_sub(1), row0, row1)
    {
        cols.push((c0, stride.saturating_sub(1), gy0, gy1));
    }
    cols
}

fn vertical_tight_bounds(
    mask: &[u8],
    stride: usize,
    c0: usize,
    c1: usize,
    row0: usize,
    row1: usize,
) -> Option<(usize, usize)> {
    let mut top = None;
    let mut bot = 0_usize;
    for y in row0..=row1 {
        let has_ink = (c0..=c1).any(|x| mask.get(y * stride + x).copied() == Some(1));
        if has_ink {
            if top.is_none() {
                top = Some(y);
            }
            bot = y;
        }
    }
    top.map(|t| (t, bot))
}

#[derive(Debug, Clone, Copy)]
struct GlyphBox {
    col_start: usize,
    col_end: usize,
    row_top: usize,
    row_bot: usize,
}

fn classify_glyph_box(
    mask: &[u8],
    stride: usize,
    gbox: GlyphBox,
    band_top: usize,
    band_h: usize,
) -> (char, u8) {
    let bw = gbox.col_end - gbox.col_start + 1;
    let bh = gbox.row_bot - gbox.row_top + 1;
    if bh * 3 <= band_h && bw >= bh * 2 {
        return ('-', 92);
    }
    if bh * 3 <= band_h * 2 && gbox.row_top.saturating_sub(band_top) >= band_h / 2 && bw <= bh * 2 {
        return ('.', 90);
    }
    if bw * 4 <= bh && is_solid_vertical_bar(mask, stride, gbox) {
        return ('I', 85);
    }
    let grid = resample_to_5x7(mask, stride, gbox);
    let obs_aspect =
        (u32::try_from(bw).unwrap_or(1) * 1000) / u32::try_from(bh).unwrap_or(1).max(1);
    let rel_top_milli =
        u32::try_from((gbox.row_top.saturating_sub(band_top) * 1000) / band_h.max(1)).unwrap_or(0);
    let mut best_char = '?';
    let mut best_score = i32::MIN;
    for g in GLYPHS {
        let score = score_glyph(grid, obs_aspect, rel_top_milli, band_h, bh, g);
        if score > best_score {
            best_score = score;
            best_char = g.ch;
        }
    }
    let conf = u8::try_from((best_score.clamp(0, 70) * 100) / 70).unwrap_or(0);
    (best_char, conf)
}

fn is_solid_vertical_bar(mask: &[u8], stride: usize, gbox: GlyphBox) -> bool {
    let total = (gbox.row_bot - gbox.row_top + 1) * (gbox.col_end - gbox.col_start + 1);
    let mut filled = 0_usize;
    for y in gbox.row_top..=gbox.row_bot {
        for x in gbox.col_start..=gbox.col_end {
            if mask.get(y * stride + x).copied() == Some(1) {
                filled += 1;
            }
        }
    }
    filled * 10 >= total * 8
}

fn resample_to_5x7(mask: &[u8], stride: usize, gbox: GlyphBox) -> [u8; 7] {
    let bw = gbox.col_end - gbox.col_start + 1;
    let bh = gbox.row_bot - gbox.row_top + 1;
    let mut out = [0_u8; 7];
    for (row_idx, out_row) in out.iter_mut().enumerate() {
        let mut bits = 0_u8;
        let row_lo = (row_idx * bh) / 7;
        let row_hi = (((row_idx + 1) * bh) / 7).max(row_lo + 1).min(bh);
        for col_idx in 0..5_usize {
            let col_lo = (col_idx * bw) / 5;
            let col_hi = (((col_idx + 1) * bw) / 5).max(col_lo + 1).min(bw);
            let (hits, area) = count_cell_hits(
                mask,
                stride,
                gbox.row_top,
                gbox.col_start,
                row_lo..row_hi,
                col_lo..col_hi,
            );
            if hits * 2 >= area {
                bits |= 1_u8 << (4 - col_idx);
            }
        }
        *out_row = bits;
    }
    out
}

fn count_cell_hits(
    mask: &[u8],
    stride: usize,
    gy0: usize,
    c0: usize,
    rows: std::ops::Range<usize>,
    cols: std::ops::Range<usize>,
) -> (usize, usize) {
    let mut hits = 0_usize;
    let mut area = 0_usize;
    for sy in rows {
        for sx in cols.clone() {
            area += 1;
            if mask.get((gy0 + sy) * stride + (c0 + sx)).copied() == Some(1) {
                hits += 1;
            }
        }
    }
    (hits, area)
}

fn score_glyph(
    grid: [u8; 7],
    obs_aspect_milli: u32,
    obs_rel_top_milli: u32,
    band_h: usize,
    box_h: usize,
    tmpl: &GlyphMask,
) -> i32 {
    let (norm_tmpl, tmpl_aspect_milli, tmpl_rel_top_milli) = normalize_template_5x7(tmpl.rows);
    let mut matches = 0_i32;
    let mut mismatches = 0_i32;
    for row in 0..7 {
        let a = grid.get(row).copied().unwrap_or(0);
        let b = norm_tmpl.get(row).copied().unwrap_or(0);
        let same_bits = (!(a ^ b)) & 0x1f;
        let diff_bits = (a ^ b) & 0x1f;
        matches += i32::try_from(same_bits.count_ones()).unwrap_or(0);
        mismatches += i32::try_from(diff_bits.count_ones()).unwrap_or(0);
    }
    let aspect_diff = obs_aspect_milli.abs_diff(tmpl_aspect_milli);
    let aspect_pen = i32::try_from(aspect_diff / 180).unwrap_or(0).min(12);
    let top_diff = obs_rel_top_milli.abs_diff(tmpl_rel_top_milli);
    let top_pen = i32::try_from(top_diff / 140).unwrap_or(0).min(6);
    let height_bonus = if box_h * 4 >= band_h * 3 {
        i32::from(tmpl.ch.is_ascii_uppercase() || tmpl.ch.is_ascii_digit())
    } else {
        i32::from(tmpl.ch.is_ascii_lowercase())
    };
    (matches * 2) - mismatches - aspect_pen - top_pen + height_bonus
}

fn normalize_template_5x7(rows: [u8; 7]) -> ([u8; 7], u32, u32) {
    let Some((r0, r1, c0, c1)) = template_tight_bounds(rows) else {
        return (rows, 714, 0);
    };
    let tw = c1 - c0 + 1;
    let th = r1 - r0 + 1;
    let mut out = [0_u8; 7];
    for (row_idx, out_row) in out.iter_mut().enumerate() {
        let sy = r0 + (row_idx * th) / 7;
        let src_row = rows.get(sy).copied().unwrap_or(0);
        let mut bits = 0_u8;
        for col_idx in 0..5_usize {
            let sx = c0 + (col_idx * tw) / 5;
            if (src_row & (1_u8 << (4 - sx))) != 0 {
                bits |= 1_u8 << (4 - col_idx);
            }
        }
        *out_row = bits;
    }
    let aspect = (u32::try_from(tw).unwrap_or(1) * 1000) / u32::try_from(th).unwrap_or(1).max(1);
    let rel_top = u32::try_from((r0 * 1000) / 7).unwrap_or(0);
    (out, aspect, rel_top)
}

fn template_tight_bounds(rows: [u8; 7]) -> Option<(usize, usize, usize, usize)> {
    let mut r_min = None;
    let mut r_max = 0_usize;
    let mut c_min = 5_usize;
    let mut c_max = 0_usize;
    for (ry, &bits) in rows.iter().enumerate() {
        if bits == 0 {
            continue;
        }
        if r_min.is_none() {
            r_min = Some(ry);
        }
        r_max = ry;
        for cx in 0..5_usize {
            if (bits & (1_u8 << (4 - cx))) != 0 {
                c_min = c_min.min(cx);
                c_max = c_max.max(cx);
            }
        }
    }
    r_min.map(|r0| (r0, r_max, c_min, c_max))
}

fn median_usize(values: &[usize]) -> usize {
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    sorted.get(sorted.len() / 2).copied().unwrap_or(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgba_decode_keeps_the_allocation_and_checks_size() -> Result<(), String> {
        let rgba = vec![1, 2, 3, 4];
        let original = rgba.as_ptr();
        let decoded = convert_to_rgba8(rgba, png::ColorType::Rgba, 1, 1)?;
        assert_eq!(decoded.as_ptr(), original);
        assert!(convert_to_rgba8(vec![0; 3], png::ColorType::Rgba, 1, 1).is_err());
        Ok(())
    }

    #[test]
    fn clipped_regions_match_a_full_scan() {
        let pixels = (0..=u8::MAX).flat_map(|v| [v, v, v, 255]).collect();
        let img = RgbaImage {
            width: 16,
            height: 16,
            pixels,
        };
        for (x, y) in [(0, 0), (15, 0), (0, 15), (15, 15)] {
            let bounds = BoundsPx {
                x,
                y,
                width: 16,
                height: 16,
            };
            let mut border = Vec::new();
            let mut all = Vec::new();
            let coords = (y..16).flat_map(|py| (x..16).map(move |px| (px, py)));
            for (px, py) in coords {
                let (r, g, b) = pixel_rgb(&img, px, py).unwrap();
                let lum = 0.2126 * srgb_channel_linear(r)
                    + 0.7152 * srgb_channel_linear(g)
                    + 0.0722 * srgb_channel_linear(b);
                all.push(lum);
                if px == x || px == 15 || py == y || py == 15 {
                    border.push(lum);
                }
            }
            border.sort_by(f64::total_cmp);
            let bg = border.get(border.len() / 2).copied().unwrap_or_default();
            let fg = all.into_iter().fold(bg, |best, v| {
                if (v - bg).abs() > (best - bg).abs() {
                    v
                } else {
                    best
                }
            });
            assert_eq!(
                estimate_region_contrast(&img, bounds),
                Some(contrast_ratio_from_luminance(fg, bg))
            );
        }
    }

    #[test]
    fn mask_combines_distances_on_either_side_of_the_background() {
        let pixels = [128, 128, 128, 126, 130, 30, 226]
            .into_iter()
            .flat_map(|v| [v, v, v, 255])
            .collect();
        let img = RgbaImage {
            width: 7,
            height: 1,
            pixels,
        };
        assert_eq!(
            binarize_region_mask(&img, 0, 0, 7, 1),
            [0, 0, 0, 0, 0, 1, 1]
        );
    }
}
