//! PNG, in-process JPEG, and zero-subprocess in-process `NVENC`/`VA-API`/`OpenH264` `AVCC` `H.264` encoders (`#[forbid(unsafe_code)]`).

use std::borrow::Cow;
use std::path::Path;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::codec_ffi::jpeg::encode_strided_into;
use crate::codec_ffi::validate_raw_frame;
use crate::codec_ffi::{CodecPreference, DEFAULT_H264_FPS, H264BackendKind, InProcessH264Session};
use crate::frame_store::{DisplayOrientation, FrameView, RawFrame};
use crate::ingest::{XSIM_FRAME_BGRA, XSIM_FRAME_RGBA};
use crate::jpeg::encode_baseline_jpeg_strided_into;

const DEFAULT_JPEG_QUALITY: i32 = 82;

/// Extract tight 4-bytes-per-pixel `RGBA` pixels from a raw `BGRA` or `RGBA` framebuffer.
///
/// # Errors
/// Returns an error when dimensions, pixel format, stride, or buffer size are invalid.
pub fn tight_rgba_rows(frame: &RawFrame) -> Result<Vec<u8>, String> {
    tight_rgba_rows_view(frame.as_view())
}

/// Borrowed-view variant of [`tight_rgba_rows`].
///
/// # Errors
/// Same as [`tight_rgba_rows`].
pub fn tight_rgba_rows_view(frame: FrameView<'_>) -> Result<Vec<u8>, String> {
    convert_pixel_rows(frame, true)
}

/// Extract tight 4-bytes-per-pixel `BGRA` pixels from a raw `BGRA` or `RGBA` framebuffer.
///
/// # Errors
/// Returns an error when dimensions, pixel format, stride, or buffer size are invalid.
pub fn tight_bgra_rows(frame: &RawFrame) -> Result<Vec<u8>, String> {
    tight_bgra_rows_view(frame.as_view())
}

/// Borrowed-view variant of [`tight_bgra_rows`].
///
/// # Errors
/// Same as [`tight_bgra_rows`].
pub fn tight_bgra_rows_view(frame: FrameView<'_>) -> Result<Vec<u8>, String> {
    convert_pixel_rows(frame, false)
}

/// Extract tight 4-bytes-per-pixel rows keeping the frame's native `BGRA` or `RGBA` channel order.
///
/// # Errors
/// Returns an error when dimensions, pixel format, stride, or buffer size are invalid.
pub fn tight_native_rows(frame: &RawFrame) -> Result<Vec<u8>, String> {
    tight_native_rows_view(frame.as_view())
}

/// Borrowed-view variant of [`tight_native_rows`].
///
/// # Errors
/// Same as [`tight_native_rows`].
pub fn tight_native_rows_view(frame: FrameView<'_>) -> Result<Vec<u8>, String> {
    convert_pixel_rows(frame, frame.pixel_format == XSIM_FRAME_RGBA)
}

fn convert_pixel_rows(frame: FrameView<'_>, target_rgba: bool) -> Result<Vec<u8>, String> {
    validate_raw_frame(frame)?;
    let row_bytes = usize::try_from(frame.width).map_err(|_| "width overflow")? * 4;
    let height = usize::try_from(frame.height).map_err(|_| "height overflow")?;
    let stride = usize::try_from(frame.bytes_per_row).map_err(|_| "stride overflow")?;
    let swizzle = (frame.pixel_format == XSIM_FRAME_RGBA) != target_rgba;
    let total = row_bytes * height;
    let mut out = Vec::with_capacity(total);
    for y in 0..height {
        let src_start = y.saturating_mul(stride);
        let Some(row) = frame
            .pixels
            .get(src_start..src_start.saturating_add(row_bytes))
        else {
            return Err("row slice out of bounds".to_owned());
        };
        if swizzle {
            for &[c0, c1, c2, c3] in row.as_chunks::<4>().0 {
                out.extend_from_slice(&[c2, c1, c0, c3]);
            }
        } else {
            out.extend_from_slice(row);
        }
    }
    Ok(out)
}

/// Encode a raw framebuffer as a valid `PNG` image.
///
/// # Errors
/// Returns an error on invalid pixel geometry or `png` encoding failure.
pub fn encode_bgra_to_png(frame: &RawFrame) -> Result<Vec<u8>, String> {
    encode_bgra_to_png_oriented(frame, DisplayOrientation::Portrait)
}

/// Encode a screenshot in the same orientation as the viewer.
///
/// # Errors
/// Returns an error on invalid frame geometry, pixel format, or PNG encoding failure.
pub fn encode_bgra_to_png_oriented(
    frame: &RawFrame,
    orientation: DisplayOrientation,
) -> Result<Vec<u8>, String> {
    encode_oriented_png(frame.as_view(), orientation)
}

pub(crate) fn encode_oriented_png(
    view: FrameView<'_>,
    orientation: DisplayOrientation,
) -> Result<Vec<u8>, String> {
    let rgba = oriented_rgba(view, orientation)?;
    let (width, height) = match orientation {
        DisplayOrientation::LandscapeRight | DisplayOrientation::LandscapeLeft => {
            (view.height, view.width)
        }
        _ => (view.width, view.height),
    };
    encode_rgba_png(width, height, &rgba)
}

fn oriented_rgba(
    frame: FrameView<'_>,
    orientation: DisplayOrientation,
) -> Result<Cow<'_, [u8]>, String> {
    if orientation == DisplayOrientation::Portrait {
        return tight_rows(frame, true);
    }
    validate_raw_frame(frame)?;
    let w = usize::try_from(frame.width).map_err(|_| "width overflow")?;
    let h = usize::try_from(frame.height).map_err(|_| "height overflow")?;
    let stride = usize::try_from(frame.bytes_per_row).map_err(|_| "stride overflow")?;
    let mut rgba = vec![0; w * h * 4];
    let (dst, _) = rgba.as_chunks_mut::<4>();
    for (y, row) in frame.pixels.chunks_exact(stride).take(h).enumerate() {
        for (x, &pixel) in row.as_chunks::<4>().0.iter().take(w).enumerate() {
            let offset = match orientation {
                DisplayOrientation::LandscapeRight => x * h + h - 1 - y,
                DisplayOrientation::LandscapeLeft => (w - 1 - x) * h + y,
                DisplayOrientation::PortraitUpsideDown => w * h - 1 - (y * w + x),
                DisplayOrientation::Portrait => y * w + x,
            };
            let [blue, green, red, alpha] = pixel;
            *dst.get_mut(offset).ok_or("invalid rotated pixel")? =
                if frame.pixel_format == XSIM_FRAME_BGRA {
                    [red, green, blue, alpha]
                } else {
                    pixel
                };
        }
    }
    Ok(Cow::Owned(rgba))
}

fn tight_rows(frame: FrameView<'_>, rgba: bool) -> Result<Cow<'_, [u8]>, String> {
    if frame.width.checked_mul(4) == Some(frame.bytes_per_row)
        && (frame.pixel_format == XSIM_FRAME_RGBA) == rgba
    {
        validate_raw_frame(frame)?;
        let len = usize::try_from(frame.bytes_per_row).map_err(|_| "stride overflow")?
            * usize::try_from(frame.height).map_err(|_| "height overflow")?;
        return Ok(Cow::Borrowed(
            frame.pixels.get(..len).ok_or("truncated pixels")?,
        ));
    }
    convert_pixel_rows(frame, rgba).map(Cow::Owned)
}

fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        // Without a row filter, fast compression gives up on photos and gradients and stores the
        // raw pixels. Filtering first is also faster, because less is left to write.
        encoder.set_filter(png::Filter::Paeth);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("png header write failed: {e}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| format!("png image data write failed: {e}"))?;
    }
    Ok(out)
}

/// Encode one raw framebuffer to `JPEG` in-process (`libjpeg.so.8` or pure-Rust baseline fallback).
///
/// `_ffmpeg_bin` is retained only for signature parity and is never spawned.
///
/// # Errors
/// Returns an error if pixel conversion fails.
pub fn encode_bgra_to_jpeg(frame: &RawFrame, ffmpeg_bin: &Path) -> Result<Vec<u8>, String> {
    encode_bgra_to_jpeg_view(frame.as_view(), ffmpeg_bin)
}

/// Borrowed-view variant of [`encode_bgra_to_jpeg`].
///
/// # Errors
/// Returns an error if pixel conversion fails.
pub fn encode_bgra_to_jpeg_view(
    frame: FrameView<'_>,
    ffmpeg_bin: &Path,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    encode_bgra_to_jpeg_into_view(frame, ffmpeg_bin, &mut out)?;
    Ok(out)
}

/// Encode `BGRA` or `RGBA` pixels to `JPEG`, reusing `out`'s existing capacity cleanly.
///
/// # Errors
/// Returns an error if pixel validation or encoding fails.
pub fn encode_bgra_to_jpeg_into_view(
    frame: FrameView<'_>,
    _ffmpeg_bin: &Path,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    if encode_strided_into(frame, DEFAULT_JPEG_QUALITY, out).is_ok() {
        return Ok(());
    }
    encode_bgra_to_jpeg_pure_into_view(frame, out)
}

/// Encode one raw framebuffer using strictly the pure-Rust baseline `JPEG` encoder.
///
/// # Errors
/// Returns an error on invalid geometry or dimensions exceeding `u16::MAX`.
pub fn encode_bgra_to_jpeg_pure(frame: &RawFrame) -> Result<Vec<u8>, String> {
    encode_bgra_to_jpeg_pure_view(frame.as_view())
}

/// Borrowed-view variant of [`encode_bgra_to_jpeg_pure`].
///
/// # Errors
/// Same as [`encode_bgra_to_jpeg_pure`].
pub fn encode_bgra_to_jpeg_pure_view(frame: FrameView<'_>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    encode_bgra_to_jpeg_pure_into_view(frame, &mut out)?;
    Ok(out)
}

/// Pure-Rust baseline `JPEG` encoder writing directly into caller-owned `out`.
///
/// # Errors
/// Same as [`encode_bgra_to_jpeg_pure`].
pub fn encode_bgra_to_jpeg_pure_into_view(
    frame: FrameView<'_>,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    validate_raw_frame(frame)?;
    encode_baseline_jpeg_strided_into(frame, out)
}

/// Frame-interval throttle capping a stream at `fps` emitted frames per second.
///
/// A 120 Hz display streamed at 60 fps emits every other frame. Keyframe (`IDR`) requests bypass
/// the throttle at the call site and are recorded with [`Self::mark_emitted`] like any frame.
#[derive(Debug, Clone, Copy)]
pub struct FramePacer {
    interval: Duration,
    next_emit: Instant,
    budget_at: Option<Instant>,
}

impl FramePacer {
    /// Create a pacer for `fps` (clamped to at least `1`); the first frame is never delayed.
    #[must_use]
    pub fn new(fps: u32, now: Instant) -> Self {
        Self {
            interval: Duration::from_secs(1) / fps.max(1),
            next_emit: now,
            budget_at: None,
        }
    }

    pub(crate) const fn interval(&self) -> Duration {
        self.interval
    }

    /// Allow short bursts for IDRs, then pace new input at the software
    /// encoder's target bitrate. Never discard an already encoded reference.
    pub(crate) fn charge_payload(&mut self, now: Instant, bytes: usize, bits_per_second: u64) {
        const BURST: Duration = Duration::from_millis(250);
        let earliest = now.checked_sub(BURST).unwrap_or(now);
        // Forced IDRs bypass pacing. Don't accumulate unbounded debt from them.
        let base = self.budget_at.unwrap_or(earliest).clamp(earliest, now);
        let bits = (bytes as u64).saturating_mul(8);
        let cost = Duration::from_nanos(bits.saturating_mul(1_000_000_000) / bits_per_second);
        let due = base + cost;
        self.budget_at = Some(due);
        self.next_emit = self.next_emit.max(due);
    }

    /// Time remaining until the next frame may be emitted (zero when due).
    #[must_use]
    pub fn remaining(&self, now: Instant) -> Duration {
        self.next_emit.saturating_duration_since(now)
    }

    /// Record an emitted frame at `now`, keeping the cadence without accumulating drift or burst debt.
    pub fn mark_emitted(&mut self, now: Instant) {
        let base = if now.saturating_duration_since(self.next_emit) > self.interval {
            now
        } else {
            self.next_emit
                .max(now.checked_sub(self.interval).unwrap_or(now))
        };
        self.next_emit = base + self.interval;
    }
}

/// Stateful in-process `H.264` encoder (`NVENC -> VA-API -> OpenH264`) emitting `AVCC` packets.
#[derive(Debug)]
pub struct H264StreamEncoder {
    preference: CodecPreference,
    target_fps: u32,
    session: Option<ActiveH264Session>,
}

#[derive(Debug)]
struct ActiveH264Session {
    width: u32,
    height: u32,
    codec: InProcessH264Session,
}

impl H264StreamEncoder {
    /// Create an in-process `H.264` encoder (`ffmpeg_bin` kept for API parity, never spawned).
    #[must_use]
    pub fn new(_ffmpeg_bin: PathBuf) -> Self {
        Self::with_preference(CodecPreference::Auto)
    }

    /// Create an in-process `H.264` encoder with an explicit backend cascade preference.
    #[must_use]
    pub const fn with_preference(preference: CodecPreference) -> Self {
        Self::with_preference_and_fps(preference, DEFAULT_H264_FPS)
    }

    /// Create an in-process `H.264` encoder targeting `target_fps` (matches display refresh).
    #[must_use]
    pub const fn with_preference_and_fps(preference: CodecPreference, target_fps: u32) -> Self {
        Self {
            preference,
            target_fps,
            session: None,
        }
    }

    /// Return the in-process backend selected for the current frame dimensions.
    #[must_use]
    pub fn active_backend(&self) -> Option<H264BackendKind> {
        self.session.as_ref().map(|s| s.codec.kind())
    }

    /// Alias for [`Self::active_backend`].
    #[must_use]
    pub fn backend_kind(&self) -> Option<H264BackendKind> {
        self.active_backend()
    }

    /// Encode one frame and return an `AVCC` 4-byte length-prefixed `H.264` payload.
    /// A skipped frame returns an empty vector.
    ///
    /// # Errors
    /// Returns an error if no in-process codec is available or native encoding fails.
    pub fn encode_frame(&mut self, frame: &RawFrame) -> Result<Vec<u8>, String> {
        self.encode_frame_with_idr_view(frame.as_view(), false)
    }

    /// Borrowed-view variant of [`Self::encode_frame`].
    ///
    /// # Errors
    /// Returns an error if no in-process codec is available or native encoding fails.
    pub fn encode_frame_view(&mut self, frame: FrameView<'_>) -> Result<Vec<u8>, String> {
        self.encode_frame_with_idr_view(frame, false)
    }

    /// Encode one frame with an optional keyframe (`IDR`) request.
    ///
    /// # Errors
    /// Returns an error if no in-process codec is available or native encoding fails.
    pub fn encode_frame_with_idr(
        &mut self,
        frame: &RawFrame,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        self.encode_frame_with_idr_view(frame.as_view(), force_idr)
    }

    /// Borrowed-view variant of [`Self::encode_frame_with_idr`].
    ///
    /// # Errors
    /// Returns an error if no in-process codec is available or native encoding fails.
    pub fn encode_frame_with_idr_view(
        &mut self,
        frame: FrameView<'_>,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        self.encode_into(frame, force_idr, &mut out)?;
        Ok(out)
    }

    pub(crate) fn encode_into(
        &mut self,
        frame: FrameView<'_>,
        force_idr: bool,
        out: &mut Vec<u8>,
    ) -> Result<H264BackendKind, String> {
        let needs_restart = self
            .session
            .as_ref()
            .is_none_or(|s| s.width != frame.width || s.height != frame.height);
        let first_frame = needs_restart;
        if needs_restart {
            self.session = None;
            let codec = InProcessH264Session::open_with_fps(
                frame.width,
                frame.height,
                self.preference,
                self.target_fps,
            )?;
            self.session = Some(ActiveH264Session {
                width: frame.width,
                height: frame.height,
                codec,
            });
        }

        let Some(active) = self.session.as_mut() else {
            return Err("missing active in-process h264 encoder".to_owned());
        };
        let annexb = active
            .codec
            .encode_annexb_view(frame, force_idr || first_frame)?;
        if annexb.is_empty() && active.codec.kind() == H264BackendKind::Openh264 {
            out.clear();
        } else {
            annexb_to_avcc_into(&annexb, out)?;
        }
        Ok(active.codec.kind())
    }
}

/// Convert Annex B `H.264` byte stream (`00 00 01` / `00 00 00 01`) to 4-byte length-prefixed `AVCC` format.
///
/// # Errors
/// Returns an error if no NAL units are present or a NAL exceeds `u32::MAX` bytes.
pub fn annexb_to_avcc(annexb: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    annexb_to_avcc_into(annexb, &mut out)?;
    Ok(out)
}

fn annexb_to_avcc_into(annexb: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    out.clear();
    let (start, len) =
        find_start_code(annexb, 0).ok_or("h264 bitstream contained no Annex B start codes")?;
    let mut pos = start + len;
    out.reserve(annexb.len().saturating_add(16));
    while pos < annexb.len() {
        let (end, prefix) = find_start_code(annexb, pos).unwrap_or((annexb.len(), 0));
        let nal = annexb.get(pos..end).ok_or("invalid NAL bounds")?;
        if !nal.is_empty() {
            let length = u32::try_from(nal.len()).map_err(|_| "NAL unit length exceeds u32")?;
            out.extend_from_slice(&length.to_be_bytes());
            out.extend_from_slice(nal);
        }
        pos = end + prefix;
    }
    if out.is_empty() {
        return Err("h264 bitstream contained only empty NAL units".to_owned());
    }
    Ok(())
}

fn find_start_code(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut pos = from;
    while pos.saturating_add(3) <= bytes.len() {
        if bytes.get(pos..pos.saturating_add(4)) == Some(&[0, 0, 0, 1]) {
            return Some((pos, 4));
        }
        if bytes.get(pos..pos.saturating_add(3)) == Some(&[0, 0, 1]) {
            return Some((pos, 3));
        }
        pos = pos.saturating_add(1);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec_ffi::vaapi::probe_vaapi_status;
    use std::sync::Arc;

    fn sample_frame(w: u32, h: u32) -> RawFrame {
        let bpr = w * 4 + 16;
        let mut pixels = vec![0_u8; usize::try_from(bpr * h).unwrap()];
        for y in 0..h {
            for x in 0..w {
                let off = usize::try_from(y * bpr + x * 4).unwrap();
                pixels[off] = 200; // B
                pixels[off + 1] = 80; // G
                pixels[off + 2] = 30; // R
                pixels[off + 3] = 255; // A
            }
        }
        RawFrame {
            seq: 1,
            width: w,
            height: h,
            bytes_per_row: bpr,
            pixel_format: XSIM_FRAME_BGRA,
            transport: crate::frame_store::FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: Arc::from(pixels),
        }
    }

    #[test]
    fn software_bitrate_pacing_absorbs_bursts_then_limits_sustained_output() {
        let start = Instant::now() + Duration::from_secs(1);
        let mut pacer = FramePacer::new(60, start);
        // 100 kB/s allows a 25 kB burst. Two 20 kB frames cost 400 ms.
        pacer.charge_payload(start, 20_000, 800_000);
        assert!(pacer.remaining(start).is_zero());
        let next = start + Duration::from_millis(20);
        pacer.charge_payload(next, 20_000, 800_000);
        assert_eq!(pacer.remaining(next), Duration::from_millis(130));
        let idle = start + Duration::from_secs(5);
        pacer.charge_payload(idle, 30_000, 800_000);
        assert_eq!(pacer.remaining(idle), Duration::from_millis(50));
    }

    #[test]
    fn frame_pacer_caps_a_120hz_source_at_60_fps() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::new(60, t0);
        let mut emitted = 0_u32;
        for tick in 0..120_u32 {
            let now = t0 + Duration::from_micros(u64::from(tick) * 8_334);
            if pacer.remaining(now).is_zero() {
                pacer.mark_emitted(now);
                emitted += 1;
            }
        }
        assert!((58..=61).contains(&emitted), "emitted {emitted}");
        let now = t0 + Duration::from_secs(10);
        let mut late = FramePacer::new(30, t0);
        late.mark_emitted(now);
        assert!(late.remaining(now) <= Duration::from_millis(34));
        assert!(FramePacer::new(0, t0).remaining(t0).is_zero());
    }

    #[test]
    fn a_screenshot_of_a_gradient_is_small_and_exact() {
        let (width, height) = (256_u32, 256_u32);
        let rgba: Vec<u8> = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .flat_map(|(x, y)| [x, y, x ^ y, 255].map(|v| u8::try_from(v).unwrap()))
            .collect();
        let encoded = encode_rgba_png(width, height, &rgba).unwrap();
        assert!(encoded.len() * 3 < rgba.len(), "{} bytes", encoded.len());
        let mut reader = png::Decoder::new(std::io::Cursor::new(&encoded))
            .read_info()
            .unwrap();
        let mut decoded = vec![0; rgba.len()];
        reader.next_frame(&mut decoded).unwrap();
        assert!(decoded == rgba);
    }

    #[test]
    fn encodes_valid_png_jpeg_and_avcc_h264_without_ffmpeg_subprocess() {
        let frame = sample_frame(64, 64);
        let png_bytes = encode_bgra_to_png(&frame).unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(&png_bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0_u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (64, 64));
        assert_eq!(&buf[0..4], &[30, 80, 200, 255]);

        let jpeg = encode_bgra_to_jpeg(&frame, Path::new("/nonexistent-ffmpeg")).unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert!(jpeg.ends_with(&[0xff, 0xd9]));

        let pure_jpeg = encode_bgra_to_jpeg_pure(&frame).unwrap();
        assert!(pure_jpeg.starts_with(&[0xff, 0xd8]));
        assert!(pure_jpeg.ends_with(&[0xff, 0xd9]));

        let avcc_unit = annexb_to_avcc(&[0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x65, 0x88]).unwrap();
        assert_eq!(
            avcc_unit,
            vec![0, 0, 0, 2, 0x67, 0x42, 0, 0, 0, 2, 0x65, 0x88]
        );

        let mut h264 = H264StreamEncoder::new(PathBuf::from("/nonexistent-ffmpeg"));
        let f0 = h264.encode_frame(&frame).unwrap();
        assert!(f0.len() > 8);
        let f0_first_len =
            usize::try_from(u32::from_be_bytes(f0[0..4].try_into().unwrap())).unwrap();
        assert!(f0_first_len > 0 && 4 + f0_first_len <= f0.len());
    }

    #[test]
    fn openh264_and_nvenc_in_process_encode_multiple_frames_truthfully() {
        let _nvenc_test = crate::codec_ffi::nvenc::test_nvenc_guard();
        let mut sw = H264StreamEncoder::with_preference(CodecPreference::Openh264);
        assert_eq!(sw.active_backend(), None);
        let small = sample_frame(64, 64);
        let p0 = sw.encode_frame(&small).unwrap();
        assert_eq!(sw.active_backend(), Some(H264BackendKind::Openh264));
        assert_eq!(sw.backend_kind(), Some(H264BackendKind::Openh264));
        let p1 = sw.encode_frame(&small).unwrap();
        assert!(!p0.is_empty() && !p1.is_empty());

        let big = sample_frame(256, 256);
        let mut auto = H264StreamEncoder::with_preference(CodecPreference::Auto);
        let auto_pkt = auto.encode_frame(&big).unwrap();
        assert_ne!(auto_pkt, [] as [u8; 0]);
        assert!(auto.backend_kind().is_some());
        let auto_kind = auto.backend_kind();
        drop(auto);
        if crate::codec_ffi::nvenc::NvencH264Encoder::try_new(256, 256).is_ok() {
            assert_eq!(auto_kind, Some(H264BackendKind::Nvenc));
        }

        // VA-API probe either reports an active H.264 encode profile or a truthful error.
        let _va = probe_vaapi_status();
    }

    #[test]
    fn avcc_reuses_storage_and_skips_empty_nals() {
        let mut out = Vec::with_capacity(1024);
        let ptr = out.as_ptr();
        let mixed = [0, 0, 1, 0, 0, 0, 1, 0x65, 0x24, 0, 0, 1];
        for _ in 0..2 {
            annexb_to_avcc_into(&mixed, &mut out).unwrap();
            assert_eq!(out, [0, 0, 0, 2, 0x65, 0x24]);
            assert_eq!(out.as_ptr(), ptr);
        }
        for invalid in [b"".as_slice(), &[0, 0, 1], &[1, 2, 3]] {
            assert!(annexb_to_avcc_into(invalid, &mut out).is_err());
            assert_eq!(out, [] as [u8; 0]);
        }
    }

    #[test]
    fn padded_rows_rotate_and_swizzle_in_one_pass() {
        let mut frame = sample_frame(2, 3);
        frame.bytes_per_row = 9;
        frame.pixels = Arc::from([
            1, 9, 7, 8, 2, 9, 7, 8, 0, 3, 9, 7, 8, 4, 9, 7, 8, 0, 5, 9, 7, 8, 6, 9, 7, 8, 0,
        ]);
        for (angle, order) in [
            (DisplayOrientation::Portrait, [1, 2, 3, 4, 5, 6]),
            (DisplayOrientation::LandscapeRight, [5, 3, 1, 6, 4, 2]),
            (DisplayOrientation::PortraitUpsideDown, [6, 5, 4, 3, 2, 1]),
            (DisplayOrientation::LandscapeLeft, [2, 4, 6, 1, 3, 5]),
        ] {
            let bytes = oriented_rgba(frame.as_view(), angle).unwrap();
            assert_eq!(bytes.as_chunks::<4>().0, order.map(|blue| [7, 9, blue, 8]));
        }
        let tight = tight_native_rows(&frame).unwrap();
        frame.bytes_per_row = 8;
        frame.pixels = Arc::from(tight);
        assert!(matches!(
            tight_rows(frame.as_view(), false),
            Ok(Cow::Borrowed(_))
        ));
    }

    #[test]
    fn jpeg_scanlines_skip_padding_without_changing_output() {
        let mut padded = sample_frame(16, 16);
        for (n, row) in Arc::make_mut(&mut padded.pixels)
            .as_chunks_mut::<80>()
            .0
            .iter_mut()
            .enumerate()
        {
            row[..64].fill(u8::try_from(n * 12).unwrap());
            row[64..].fill(255);
        }
        let mut tight = padded.clone();
        tight.pixels = Arc::from(tight_native_rows(&padded).unwrap());
        tight.bytes_per_row = 64;
        let encode = |frame: &RawFrame| encode_bgra_to_jpeg(frame, Path::new("unused")).unwrap();
        assert_eq!(encode(&padded), encode(&tight));
    }
}
