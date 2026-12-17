//! Pure-Rust baseline `JFIF`/`SOF0` `JPEG` encoder fallback (`#[forbid(unsafe_code)]`).

use std::sync::LazyLock;

use crate::frame_store::{FrameView, RawFrame};
use crate::ingest::XSIM_FRAME_RGBA;

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const Q_LUM: [u8; 64] = [
    8, 6, 5, 8, 12, 20, 26, 31, 6, 6, 7, 10, 13, 29, 30, 28, 7, 7, 8, 12, 20, 29, 35, 28, 7, 9, 11,
    15, 26, 44, 40, 31, 9, 11, 19, 28, 34, 55, 52, 39, 12, 18, 28, 32, 41, 52, 57, 46, 25, 32, 39,
    44, 52, 61, 60, 51, 36, 46, 48, 49, 56, 50, 52, 50,
];

const Q_CHR: [u8; 64] = [
    9, 9, 12, 24, 50, 50, 50, 50, 9, 11, 13, 33, 50, 50, 50, 50, 12, 13, 28, 50, 50, 50, 50, 50,
    24, 33, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50,
    50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50, 50,
];

const STD_DC_LUM_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const STD_DC_LUM_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const STD_DC_CHR_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const STD_DC_CHR_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];

const STD_AC_LUM_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 125];
const STD_AC_LUM_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

const STD_AC_CHR_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 119];
const STD_AC_CHR_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

struct HuffTable {
    codes: [(u16, u8); 256],
}

impl HuffTable {
    fn from_spec(bits: &[u8; 16], vals: &[u8]) -> Self {
        let mut codes = [(0_u16, 0_u8); 256];
        let mut code = 0_u32;
        let mut val_idx = 0_usize;
        for (len_idx, &count) in bits.iter().enumerate() {
            let bit_len = u8::try_from(len_idx.saturating_add(1)).unwrap_or(16);
            for _ in 0..count {
                if let Some(&sym) = vals.get(val_idx)
                    && let Some(slot) = codes.get_mut(usize::from(sym))
                {
                    *slot = (u16::try_from(code).unwrap_or(0), bit_len);
                }
                val_idx = val_idx.saturating_add(1);
                code = code.saturating_add(1);
            }
            code <<= 1;
        }
        Self { codes }
    }
}

struct StdHuffTables {
    dc_lum: HuffTable,
    dc_chr: HuffTable,
    ac_lum: HuffTable,
    ac_chr: HuffTable,
}

static STD_HUFF: LazyLock<StdHuffTables> = LazyLock::new(|| StdHuffTables {
    dc_lum: HuffTable::from_spec(&STD_DC_LUM_BITS, &STD_DC_LUM_VALS),
    dc_chr: HuffTable::from_spec(&STD_DC_CHR_BITS, &STD_DC_CHR_VALS),
    ac_lum: HuffTable::from_spec(&STD_AC_LUM_BITS, &STD_AC_LUM_VALS),
    ac_chr: HuffTable::from_spec(&STD_AC_CHR_BITS, &STD_AC_CHR_VALS),
});

struct BitWriter<'a> {
    buf: &'a mut Vec<u8>,
    acc: u32,
    bits: u8,
}

impl<'a> BitWriter<'a> {
    fn new(buf: &'a mut Vec<u8>) -> Self {
        Self {
            buf,
            acc: 0,
            bits: 0,
        }
    }

    fn write_bits(&mut self, value: u16, count: u8) {
        self.acc = (self.acc << count) | u32::from(value);
        self.bits = self.bits.saturating_add(count);
        while self.bits >= 8 {
            self.bits -= 8;
            let byte = u8::try_from((self.acc >> self.bits) & 0xff).unwrap_or(0);
            self.buf.push(byte);
            if byte == 0xff {
                self.buf.push(0x00);
            }
        }
    }

    fn flush(&mut self) {
        if self.bits > 0 {
            let pad = 8 - self.bits;
            let pad_mask = (1_u16 << pad) - 1;
            self.write_bits(pad_mask, pad);
        }
    }
}

/// Encode a `RawFrame` (`BGRA` or `RGBA`) into a baseline `YCbCr 4:4:4` `JPEG` in pure Rust.
///
/// # Errors
/// Returns an error if dimensions exceed `u16::MAX` or pixel bounds fail validation.
pub fn encode_baseline_jpeg(frame: &RawFrame, tight_pixels: &[u8]) -> Result<Vec<u8>, String> {
    encode_baseline_jpeg_view(frame.as_view(), tight_pixels)
}

/// Borrowed-view variant of [`encode_baseline_jpeg`].
///
/// # Errors
/// Returns an error if dimensions exceed `u16::MAX` or pixel bounds fail validation.
pub fn encode_baseline_jpeg_view(
    frame: FrameView<'_>,
    tight_pixels: &[u8],
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(tight_pixels.len() / 4 + 1024);
    encode_baseline_jpeg_into_view(frame, tight_pixels, &mut out)?;
    Ok(out)
}

/// Encode a tightly packed `FrameView` into caller-provided `out` (reusing its capacity).
///
/// # Errors
/// Returns an error if dimensions exceed `u16::MAX` or pixel bounds fail validation.
pub fn encode_baseline_jpeg_into_view(
    frame: FrameView<'_>,
    tight_pixels: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let width = usize::try_from(frame.width).map_err(|_| "jpeg width overflow".to_owned())?;
    let stride = width
        .checked_mul(4)
        .ok_or_else(|| "jpeg stride overflow".to_owned())?;
    encode_jpeg_with_stride(frame, tight_pixels, stride, out)
}

/// Encode a potentially stride-padded `FrameView` directly into `out` without a staging copy.
///
/// # Errors
/// Returns an error if dimensions exceed `u16::MAX` or pixel bounds fail validation.
pub(crate) fn encode_baseline_jpeg_strided_into(
    frame: FrameView<'_>,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let stride =
        usize::try_from(frame.bytes_per_row).map_err(|_| "jpeg stride overflow".to_owned())?;
    encode_jpeg_with_stride(frame, frame.pixels, stride, out)
}

fn encode_jpeg_with_stride(
    frame: FrameView<'_>,
    pixels: &[u8],
    bytes_per_row: usize,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let w = u16::try_from(frame.width)
        .map_err(|_| format!("jpeg width {} exceeds u16::MAX", frame.width))?;
    let h = u16::try_from(frame.height)
        .map_err(|_| format!("jpeg height {} exceeds u16::MAX", frame.height))?;
    let width = usize::from(w);
    let height = usize::from(h);
    let row_bytes = width * 4;
    if height > 0 && width > 0 {
        let needed = (height - 1)
            .checked_mul(bytes_per_row)
            .and_then(|n| n.checked_add(row_bytes))
            .ok_or_else(|| "jpeg pixel length overflow".to_owned())?;
        if bytes_per_row < row_bytes || pixels.len() < needed {
            return Err("jpeg pixel buffer truncated".to_owned());
        }
    }
    let is_rgba = frame.pixel_format == XSIM_FRAME_RGBA;
    let tables = &*STD_HUFF;
    out.clear();
    out.reserve(width.saturating_mul(height).saturating_add(1024));
    write_jpeg_headers(out, w, h);
    let mut bw = BitWriter::new(out);
    let mut prev_dc = [0_i32; 3];
    for block_row in 0..frame.height.div_ceil(8) {
        for block_col in 0..frame.width.div_ceil(8) {
            let (yb, cbb, crb) = extract_ycbcr_block(
                pixels,
                width,
                height,
                bytes_per_row,
                block_col as usize * 8,
                block_row as usize * 8,
                is_rgba,
            );
            prev_dc[0] = encode_block(
                &mut bw,
                &yb,
                &Q_LUM,
                prev_dc[0],
                &tables.dc_lum,
                &tables.ac_lum,
            );
            prev_dc[1] = encode_block(
                &mut bw,
                &cbb,
                &Q_CHR,
                prev_dc[1],
                &tables.dc_chr,
                &tables.ac_chr,
            );
            prev_dc[2] = encode_block(
                &mut bw,
                &crb,
                &Q_CHR,
                prev_dc[2],
                &tables.dc_chr,
                &tables.ac_chr,
            );
        }
    }
    bw.flush();
    out.extend_from_slice(&[0xff, 0xd9]);
    Ok(())
}

fn write_jpeg_headers(out: &mut Vec<u8>, w: u16, h: u16) {
    out.extend_from_slice(&[0xff, 0xd8]); // SOI
    out.extend_from_slice(&[
        0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00,
        0x01, 0x00, 0x00,
    ]);
    write_dqt(out, 0, &Q_LUM);
    write_dqt(out, 1, &Q_CHR);
    out.extend_from_slice(&[0xff, 0xc0, 0x00, 17, 8]); // SOF0
    out.extend_from_slice(&h.to_be_bytes());
    out.extend_from_slice(&w.to_be_bytes());
    out.extend_from_slice(&[3, 1, 0x11, 0, 2, 0x11, 1, 3, 0x11, 1]);
    write_dht(out, 0x00, &STD_DC_LUM_BITS, &STD_DC_LUM_VALS);
    write_dht(out, 0x10, &STD_AC_LUM_BITS, &STD_AC_LUM_VALS);
    write_dht(out, 0x01, &STD_DC_CHR_BITS, &STD_DC_CHR_VALS);
    write_dht(out, 0x11, &STD_AC_CHR_BITS, &STD_AC_CHR_VALS);
    out.extend_from_slice(&[0xff, 0xda, 0x00, 12, 3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);
}

fn write_dqt(out: &mut Vec<u8>, id: u8, table: &[u8; 64]) {
    out.extend_from_slice(&[0xff, 0xdb, 0x00, 67, id]);
    out.extend_from_slice(table);
}

fn write_dht(out: &mut Vec<u8>, class_id: u8, bits: &[u8; 16], vals: &[u8]) {
    let len = u16::try_from(2 + 1 + 16 + vals.len()).unwrap_or(0);
    out.extend_from_slice(&[0xff, 0xc4]);
    out.extend_from_slice(&len.to_be_bytes());
    out.push(class_id);
    out.extend_from_slice(bits);
    out.extend_from_slice(vals);
}

fn extract_ycbcr_block(
    pixels: &[u8],
    width: usize,
    height: usize,
    bytes_per_row: usize,
    x0: usize,
    y0: usize,
    is_rgba: bool,
) -> ([f32; 64], [f32; 64], [f32; 64]) {
    let mut yb = [0_f32; 64];
    let mut cbb = [0_f32; 64];
    let mut crb = [0_f32; 64];
    for dy in 0..8 {
        let sy = (y0 + dy).min(height.saturating_sub(1));
        let row_base = sy.saturating_mul(bytes_per_row);
        for dx in 0..8 {
            let sx = (x0 + dx).min(width.saturating_sub(1));
            let off = row_base.saturating_add(sx.saturating_mul(4));
            let px = pixels.get(off..off.saturating_add(4)).unwrap_or(&[0; 4]);
            let r0 = f32::from(px.first().copied().unwrap_or(0));
            let g0 = f32::from(px.get(1).copied().unwrap_or(0));
            let b0 = f32::from(px.get(2).copied().unwrap_or(0));
            let (red, green, blue) = if is_rgba { (r0, g0, b0) } else { (b0, g0, r0) };
            let idx = dy * 8 + dx;
            if let Some(slot) = yb.get_mut(idx) {
                *slot = (0.299 * red + 0.587 * green + 0.114 * blue) - 128.0;
            }
            if let Some(slot) = cbb.get_mut(idx) {
                *slot = -0.168_736 * red - 0.331_264 * green + 0.5 * blue;
            }
            if let Some(slot) = crb.get_mut(idx) {
                *slot = 0.5 * red - 0.418_688 * green - 0.081_312 * blue;
            }
        }
    }
    (yb, cbb, crb)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "DCT quantization deliberately rounds float coefficients to i32"
)]
fn encode_block(
    bw: &mut BitWriter<'_>,
    block: &[f32; 64],
    qtable: &[u8; 64],
    prev_dc: i32,
    dc_tbl: &HuffTable,
    ac_tbl: &HuffTable,
) -> i32 {
    let coeffs = fdct_8x8(block);
    let mut zz = [0_i32; 64];
    for (zi, &natural_idx) in ZIGZAG.iter().enumerate() {
        let val = coeffs.get(natural_idx).copied().unwrap_or(0.0);
        let q = f32::from(qtable.get(zi).copied().unwrap_or(1));
        if let Some(slot) = zz.get_mut(zi) {
            *slot = (val / q).round() as i32;
        }
    }

    let dc = zz[0];
    let diff = dc.saturating_sub(prev_dc);
    let (dc_cat, dc_bits) = encode_vli(diff);
    let (dc_code, dc_len) = dc_tbl
        .codes
        .get(usize::from(dc_cat))
        .copied()
        .unwrap_or((0, 0));
    bw.write_bits(dc_code, dc_len);
    if dc_cat > 0 {
        bw.write_bits(dc_bits, dc_cat);
    }

    write_ac_coefficients(bw, &zz, ac_tbl);
    dc
}

fn write_ac_coefficients(bw: &mut BitWriter<'_>, zz: &[i32; 64], ac_tbl: &HuffTable) {
    let mut last_nonzero = 63_usize;
    while last_nonzero > 0 && zz.get(last_nonzero).copied().unwrap_or(0) == 0 {
        last_nonzero -= 1;
    }
    if last_nonzero == 0 {
        let (eob_code, eob_len) = ac_tbl.codes[0];
        bw.write_bits(eob_code, eob_len);
        return;
    }

    let mut run = 0_u8;
    for &val in zz.get(1..=last_nonzero).unwrap_or(&[]) {
        if val == 0 {
            run = run.saturating_add(1);
            if run == 16 {
                let (zrl_code, zrl_len) = ac_tbl.codes[0xf0];
                bw.write_bits(zrl_code, zrl_len);
                run = 0;
            }
            continue;
        }
        let (cat, bits) = encode_vli(val);
        let sym = usize::from((run << 4) | cat);
        let (code, len) = ac_tbl.codes.get(sym).copied().unwrap_or((0, 0));
        bw.write_bits(code, len);
        bw.write_bits(bits, cat);
        run = 0;
    }
    if last_nonzero < 63 {
        let (eob_code, eob_len) = ac_tbl.codes[0];
        bw.write_bits(eob_code, eob_len);
    }
}

fn fdct_8x8(input: &[f32; 64]) -> [f32; 64] {
    let mut tmp = [0_f32; 64];
    for row in 0..8 {
        let base = row * 8;
        let s = input.get(base..base + 8).unwrap_or(&[0.0; 8]);
        let r = dct_1d(s);
        if let Some(dst) = tmp.get_mut(base..base + 8) {
            dst.copy_from_slice(&r);
        }
    }
    let mut out = [0_f32; 64];
    for col in 0..8 {
        let mut c = [0_f32; 8];
        for (row, dst) in c.iter_mut().enumerate() {
            *dst = tmp.get(row * 8 + col).copied().unwrap_or(0.0);
        }
        let r = dct_1d(&c);
        for (row, &val) in r.iter().enumerate() {
            if let Some(dst) = out.get_mut(row * 8 + col) {
                *dst = val;
            }
        }
    }
    out
}

fn dct_1d(v: &[f32]) -> [f32; 8] {
    let mut out = [0_f32; 8];
    let inv_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;
    let pi_over_16 = std::f32::consts::PI / 16.0;
    for (u, dst) in out.iter_mut().enumerate() {
        let cu = if u == 0 { inv_sqrt2 } else { 1.0 };
        let mut sum = 0.0_f32;
        for (x, &val) in v.iter().enumerate().take(8) {
            #[expect(
                clippy::cast_precision_loss,
                reason = "DCT indices x in 0..8 and u in 0..8 fit exactly in f32"
            )]
            let angle = (2.0 * (x as f32) + 1.0) * (u as f32) * pi_over_16;
            sum += val * angle.cos();
        }
        *dst = 0.5 * cu * sum;
    }
    out
}

fn encode_vli(val: i32) -> (u8, u16) {
    if val == 0 {
        return (0, 0);
    }
    let abs = val.unsigned_abs();
    let bits = u8::try_from(32_u32.saturating_sub(abs.leading_zeros())).unwrap_or(11);
    let encoded = if val > 0 {
        u16::try_from(abs).unwrap_or(0)
    } else {
        let mask = (1_u32 << bits).saturating_sub(1);
        u16::try_from((abs ^ mask) & mask).unwrap_or(0)
    };
    (bits, encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_store::FrameTransport;
    use crate::ingest::XSIM_FRAME_BGRA;
    use std::sync::Arc;
    use std::time::Instant;

    #[test]
    fn baseline_jpeg_emits_valid_jfif_sof0_markers() {
        let mut pixels = vec![0_u8; 32 * 24 * 4];
        for (i, px) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.copy_from_slice(&[u8::try_from((i * 7) % 256).unwrap_or(0), 120, 210, 255]);
        }
        let frame = RawFrame {
            seq: 1,
            width: 32,
            height: 24,
            bytes_per_row: 32 * 4,
            pixel_format: XSIM_FRAME_BGRA,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: Arc::from(pixels),
        };
        let jpeg = encode_baseline_jpeg(&frame, &frame.pixels).expect("encode baseline jpeg");
        assert!(jpeg.starts_with(&[0xff, 0xd8, 0xff, 0xe0]));
        assert!(jpeg.ends_with(&[0xff, 0xd9]));
        let sof0 = jpeg
            .windows(2)
            .position(|w| w == [0xff, 0xc0])
            .expect("SOF0");
        assert_eq!(u16::from_be_bytes([jpeg[sof0 + 5], jpeg[sof0 + 6]]), 24);
        assert_eq!(u16::from_be_bytes([jpeg[sof0 + 7], jpeg[sof0 + 8]]), 32);

        let mut reused = vec![0xAA; 16];
        encode_baseline_jpeg_into_view(frame.as_view(), &frame.pixels, &mut reused)
            .expect("reuse out");
        assert_eq!(reused, jpeg);

        let strided_row = 32 * 4 + 16;
        let mut padded = vec![0x55_u8; strided_row * 24];
        for row in 0..24 {
            let src = &frame.pixels[row * 128..(row + 1) * 128];
            padded[row * strided_row..row * strided_row + 128].copy_from_slice(src);
        }
        let strided_frame = RawFrame {
            bytes_per_row: u32::try_from(strided_row).unwrap(),
            pixels: Arc::from(padded),
            ..frame
        };
        encode_baseline_jpeg_strided_into(strided_frame.as_view(), &mut reused)
            .expect("strided reuse");
        assert_eq!(reused, jpeg);
    }
}
