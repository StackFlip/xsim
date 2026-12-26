//! Runtime `dlopen` bindings (`libloading`) for in-process `H.264`, `Opus`, and `JPEG` encoders.

pub mod jpeg;
pub mod nvenc;
pub mod openh264;
pub mod opus;
pub mod shm_mmap;
pub mod vaapi;

use std::fmt;

use crate::frame_store::{FrameView, RawFrame};
use crate::ingest::{XSIM_FRAME_BGRA, XSIM_FRAME_RGBA};

/// Resolve a function pointer without retaining the library borrow.
///
/// # Safety
/// The caller must verify that the named symbol is a valid value of T,
/// including its exact ABI, parameters and return type. Keep the library
/// loaded until all copies of the pointer and dependent objects are unused.
unsafe fn load_sym<T: Copy>(lib: &libloading::Library, name: &[u8]) -> Result<T, String> {
    const {
        assert!(size_of::<T>() == size_of::<*mut std::ffi::c_void>());
    }
    // SAFETY: The caller guarantees symbol type validity and library lifetime.
    let symbol = unsafe { lib.get::<T>(name) }.map_err(|e| {
        format!(
            "missing codec symbol {}: {e}",
            String::from_utf8_lossy(name)
        )
    })?;
    Ok(*symbol)
}

/// Default `H.264` target frame rate when no display refresh is configured.
pub const DEFAULT_H264_FPS: u32 = 120;

/// Default `/stream.xsf0` and `/ws?video=h264` frame rate, independent of display refresh.
pub const DEFAULT_STREAM_H264_FPS: u32 = 60;

/// User/runtime codec selection preference for in-process `H.264` streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CodecPreference {
    #[default]
    Auto,
    Nvenc,
    Vaapi,
    Openh264,
}

impl CodecPreference {
    /// Parse `XSIM_H264_CODEC` / `--codec` value.
    ///
    /// # Errors
    /// Returns an error if the requested codec preference string is unknown.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "nvenc" => Ok(Self::Nvenc),
            "vaapi" | "va-api" => Ok(Self::Vaapi),
            "openh264" => Ok(Self::Openh264),
            other => Err(format!(
                "unsupported h264 codec `{other}` (expected auto|nvenc|vaapi|openh264)"
            )),
        }
    }
}

/// Active in-process `H.264` backend selected for a stream encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264BackendKind {
    Nvenc,
    Vaapi,
    Openh264,
}

impl H264BackendKind {
    /// Canonical lowercase backend identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Vaapi => "vaapi",
            Self::Openh264 => "openh264",
        }
    }
}

impl fmt::Display for H264BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Active in-process `H.264` encoder session producing Annex B `NAL` units.
pub enum InProcessH264Session {
    Nvenc(nvenc::NvencH264Encoder),
    Vaapi(vaapi::VaapiH264Encoder),
    Openh264(openh264::OpenH264Encoder),
}

impl fmt::Debug for InProcessH264Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InProcessH264Session({})", self.kind().as_str())
    }
}

impl InProcessH264Session {
    /// Open an in-process `H.264` encoder for `width x height` respecting `pref`.
    ///
    /// # Errors
    /// Returns the truthful list of backend initialization failures when no codec loads.
    pub fn open(width: u32, height: u32, pref: CodecPreference) -> Result<Self, String> {
        Self::open_with_fps(width, height, pref, DEFAULT_H264_FPS)
    }

    /// Open an in-process `H.264` encoder targeting `fps` frames per second.
    ///
    /// # Errors
    /// Returns the truthful list of backend initialization failures when no codec loads.
    pub fn open_with_fps(
        width: u32,
        height: u32,
        pref: CodecPreference,
        fps: u32,
    ) -> Result<Self, String> {
        let mut errs = Vec::new();
        let order: &[H264BackendKind] = match pref {
            CodecPreference::Auto => &[
                H264BackendKind::Nvenc,
                H264BackendKind::Vaapi,
                H264BackendKind::Openh264,
            ],
            CodecPreference::Nvenc => &[H264BackendKind::Nvenc],
            CodecPreference::Vaapi => &[H264BackendKind::Vaapi],
            CodecPreference::Openh264 => &[H264BackendKind::Openh264],
        };
        for &backend in order {
            match open_single_backend(backend, width, height, fps) {
                Ok(session) => return Ok(session),
                Err(err) => errs.push(format!("{}: {err}", backend.as_str())),
            }
        }
        Err(format!(
            "no in-process h264 encoder available: {}",
            errs.join("; ")
        ))
    }

    /// Return the active encoder backend kind.
    #[must_use]
    pub const fn kind(&self) -> H264BackendKind {
        match self {
            Self::Nvenc(_) => H264BackendKind::Nvenc,
            Self::Vaapi(_) => H264BackendKind::Vaapi,
            Self::Openh264(_) => H264BackendKind::Openh264,
        }
    }

    /// Encode one raw `BGRA`/`RGBA` framebuffer into Annex B `H.264` bytes.
    ///
    /// # Errors
    /// Returns an error if stride validation or native codec execution fails.
    pub fn encode_annexb(&mut self, frame: &RawFrame, force_idr: bool) -> Result<Vec<u8>, String> {
        self.encode_annexb_view(frame.as_view(), force_idr)
    }

    /// Borrowed-view variant of [`Self::encode_annexb`].
    ///
    /// # Errors
    /// Returns an error if stride validation or native codec execution fails.
    pub fn encode_annexb_view(
        &mut self,
        frame: FrameView<'_>,
        force_idr: bool,
    ) -> Result<Vec<u8>, String> {
        match self {
            Self::Nvenc(enc) => enc.encode_frame_view(frame, force_idr),
            Self::Vaapi(enc) => enc.encode_frame_view(frame, force_idr),
            Self::Openh264(enc) => enc.encode_frame_view(frame, force_idr),
        }
    }
}

fn open_single_backend(
    backend: H264BackendKind,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<InProcessH264Session, String> {
    match backend {
        H264BackendKind::Nvenc => nvenc::NvencH264Encoder::try_new_with_fps(width, height, fps)
            .map(InProcessH264Session::Nvenc),
        H264BackendKind::Vaapi => {
            vaapi::VaapiH264Encoder::try_new(width, height).map(InProcessH264Session::Vaapi)
        }
        H264BackendKind::Openh264 => {
            openh264::OpenH264Encoder::try_new_with_fps(width, height, fps)
                .map(InProcessH264Session::Openh264)
        }
    }
}

/// Planar `I420` buffer emitted by [`frame_to_i420`].
#[derive(Debug, Default)]
pub struct I420Frame {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub u_plane: Vec<u8>,
    pub v_plane: Vec<u8>,
}

/// Convert `RawFrame` (`BGRA` or `RGBA`) to even-aligned planar `I420` (`Y`, `U`, `V`).
///
/// Dimensions smaller than `min_dim` or odd are clamped/edge-replicated cleanly.
///
/// # Errors
/// Returns an error if the pixel format or buffer stride/size fails validation.
pub fn frame_to_i420(frame: FrameView<'_>, min_dim: u32) -> Result<I420Frame, String> {
    let mut out = I420Frame::default();
    fill_i420(frame, min_dim, &mut out)?;
    Ok(out)
}

fn fill_i420(frame: FrameView<'_>, min_dim: u32, out: &mut I420Frame) -> Result<(), String> {
    validate_raw_frame(frame)?;
    let enc_w = even_up(frame.width.max(min_dim));
    let enc_h = even_up(frame.height.max(min_dim));
    let (width, height) = (
        usize::try_from(enc_w).unwrap_or(0),
        usize::try_from(enc_h).unwrap_or(0),
    );
    let cw = width / 2;
    let ch = height / 2;
    out.width = enc_w;
    out.height = enc_h;
    let I420Frame {
        y_plane,
        u_plane,
        v_plane,
        ..
    } = out;
    y_plane.resize(width.saturating_mul(height), 0);
    u_plane.resize(cw.saturating_mul(ch), 128);
    v_plane.resize(cw.saturating_mul(ch), 128);

    let mut chroma = u_plane.iter_mut().zip(v_plane);
    fill_rows(frame, width, y_plane, |u, v| {
        if let Some((dst_u, dst_v)) = chroma.next() {
            *dst_u = u;
            *dst_v = v;
        }
    })
}

/// Convert `RawFrame` (`BGRA` or `RGBA`) to semi-planar `NV12` (`Y` + interleaved `UV`).
///
/// # Errors
/// Returns an error if the pixel format or buffer stride/size fails validation.
pub fn frame_to_nv12(
    frame: FrameView<'_>,
    enc_w: u32,
    enc_h: u32,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut y = Vec::new();
    let mut uv = Vec::new();
    fill_nv12(frame, enc_w, enc_h, &mut y, &mut uv)?;
    Ok((y, uv))
}

fn fill_nv12(
    frame: FrameView<'_>,
    enc_w: u32,
    enc_h: u32,
    y_plane: &mut Vec<u8>,
    uv_plane: &mut Vec<u8>,
) -> Result<(), String> {
    validate_raw_frame(frame)?;
    let (width, height) = (
        usize::try_from(enc_w).unwrap_or(0),
        usize::try_from(enc_h).unwrap_or(0),
    );
    y_plane.resize(width.saturating_mul(height), 0);
    uv_plane.resize(width.saturating_mul(height / 2), 128);
    // An odd output width has only room for U in the final pair of each row.
    let mut chroma = uv_plane
        .chunks_mut(width.max(1))
        .flat_map(|row| row.chunks_mut(2));
    fill_rows(frame, width, y_plane, |u, v| match chroma.next() {
        Some([dst_u, dst_v]) => {
            *dst_u = u;
            *dst_v = v;
        }
        Some([dst_u]) => *dst_u = u,
        _ => {}
    })
}

/// Convert validated rows, excluding stride padding before replicating the edge.
/// Both layouts sample chroma at the top left of each 2x2 block.
fn fill_rows(
    frame: FrameView<'_>,
    width: usize,
    y_plane: &mut [u8],
    mut write_uv: impl FnMut(u8, u8),
) -> Result<(), String> {
    let stride = frame.bytes_per_row as usize;
    let src_w = frame.width as usize;
    let src_h = frame.height as usize;
    let rgb = |&[a, g, c, _]: &[u8; 4]| {
        let (r, b) = if frame.pixel_format == XSIM_FRAME_RGBA {
            (a, c)
        } else {
            (c, a)
        };
        (i32::from(r), i32::from(g), i32::from(b))
    };
    for (row, dst) in y_plane.chunks_exact_mut(width.max(1)).enumerate() {
        let start = row.min(src_h - 1) * stride;
        let bytes = frame
            .pixels
            .get(start..start + src_w * 4)
            .ok_or("missing pixel row")?;
        let (pixels, _) = bytes.as_chunks::<4>();
        let edge = pixels.last().ok_or("empty pixel row")?;
        for (slot, pixel) in dst.iter_mut().zip(pixels) {
            let (r, g, b) = rgb(pixel);
            *slot = rgb_to_y(r, g, b);
        }
        if let Some(padding) = dst.get_mut(src_w..) {
            let (r, g, b) = rgb(edge);
            padding.fill(rgb_to_y(r, g, b));
        }
        if row.is_multiple_of(2) {
            for pixel in pixels
                .iter()
                .step_by(2)
                .chain(std::iter::repeat(edge))
                .take(width.div_ceil(2))
            {
                let (r, g, b) = rgb(pixel);
                write_uv(rgb_to_u(r, g, b), rgb_to_v(r, g, b));
            }
        }
    }
    Ok(())
}

/// Validate raw framebuffer geometry and pixel format before FFI copy.
///
/// # Errors
/// Returns an error when dimensions, format, stride, or slice length are invalid.
pub fn validate_raw_frame(frame: FrameView<'_>) -> Result<(), String> {
    if frame.width == 0 || frame.height == 0 {
        return Err("frame dimensions must be non-zero".to_owned());
    }
    if frame.pixel_format != XSIM_FRAME_BGRA && frame.pixel_format != XSIM_FRAME_RGBA {
        return Err(format!(
            "unsupported pixel format 0x{:08x}",
            frame.pixel_format
        ));
    }
    let min_row = usize::try_from(frame.width)
        .ok()
        .and_then(|w| w.checked_mul(4))
        .ok_or_else(|| "row byte size overflow".to_owned())?;
    let stride =
        usize::try_from(frame.bytes_per_row).map_err(|_| "bytes_per_row overflow".to_owned())?;
    let height = usize::try_from(frame.height).map_err(|_| "height overflow".to_owned())?;
    if stride < min_row {
        return Err(format!("stride {stride} smaller than row {min_row}"));
    }
    let need = stride
        .checked_mul(height)
        .ok_or_else(|| "framebuffer byte size overflow".to_owned())?;
    if frame.pixels.len() < need {
        return Err(format!(
            "framebuffer truncated: got {} bytes, need {need}",
            frame.pixels.len()
        ));
    }
    Ok(())
}

const fn even_up(v: u32) -> u32 {
    if v.is_multiple_of(2) {
        v
    } else {
        v.saturating_add(1)
    }
}

fn rgb_to_y(r: i32, g: i32, b: i32) -> u8 {
    let val = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
    u8::try_from(val.clamp(0, 255)).unwrap_or(0)
}

fn rgb_to_u(r: i32, g: i32, b: i32) -> u8 {
    let val = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
    u8::try_from(val.clamp(0, 255)).unwrap_or(128)
}

fn rgb_to_v(r: i32, g: i32, b: i32) -> u8 {
    let val = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
    u8::try_from(val.clamp(0, 255)).unwrap_or(128)
}

/// Keep the TCP window available for in-flight data, but block the next
/// video write as soon as any unsent data is still queued locally.
pub(crate) fn limit_unsent_video(stream: &std::net::TcpStream) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let threshold = 1_u32;
    // SAFETY: The stream owns the live fd and Linux copies exactly one
    // u32 from this stack variable during the synchronous call.
    let result = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            (&raw const threshold).cast(),
            4,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_store::FrameTransport;
    use std::time::Instant;

    #[test]
    fn row_conversion_matches_scalar_sampling() {
        for (width, height) in (1..=19).flat_map(|w| (1..=19).map(move |h| (w, h))).chain([
            (31, 32),
            (64, 33),
            (127, 97),
            (257, 128),
        ]) {
            for pixel_format in [XSIM_FRAME_BGRA, XSIM_FRAME_RGBA] {
                for padding in [0, 3, 16] {
                    let bytes_per_row = width * 4 + padding;
                    let pixels: Vec<_> = (0..bytes_per_row * height)
                        .map(|i: u32| i.wrapping_mul(0x9e37_79b9).to_le_bytes()[3])
                        .collect();
                    let view = FrameView {
                        seq: 1,
                        width,
                        height,
                        bytes_per_row,
                        pixel_format,
                        transport: FrameTransport::Inline,
                        received_at: Instant::now(),
                        pixels: &pixels,
                    };
                    check_planes(view);
                }
            }
        }
    }

    fn check_planes(view: FrameView<'_>) {
        let (width, height) = (view.width, view.height);
        let planar = frame_to_i420(view, 16).unwrap();
        let (w, h) = (even_up(width.max(16)), even_up(height.max(16)));
        assert_eq!((planar.width, planar.height), (w, h));
        let (y, uv) = scalar_nv12(view, w, h);
        assert_eq!(planar.y_plane, y);
        assert!(planar.u_plane.iter().eq(uv.iter().step_by(2)));
        assert!(planar.v_plane.iter().eq(uv.iter().skip(1).step_by(2)));
        for (w, h) in [(w, h), (width, height), (width / 2, height / 2)] {
            assert_eq!(frame_to_nv12(view, w, h).unwrap(), scalar_nv12(view, w, h));
        }
    }

    fn scalar_nv12(view: FrameView<'_>, width: u32, height: u32) -> (Vec<u8>, Vec<u8>) {
        let mut y = Vec::new();
        let mut uv = vec![128; (width * (height / 2)) as usize];
        for row in 0..height {
            for col in 0..width {
                let offset = (row.min(view.height - 1) * view.bytes_per_row
                    + col.min(view.width - 1) * 4) as usize;
                let channel = |index: usize| i32::from(view.pixels[offset + index]);
                let (mut red, green, mut blue) = (channel(0), channel(1), channel(2));
                if view.pixel_format == XSIM_FRAME_BGRA {
                    std::mem::swap(&mut red, &mut blue);
                }
                y.push(rgb_to_y(red, green, blue));
                if row % 2 != 0 || col % 2 != 0 {
                    continue;
                }
                let offset_uv = (row / 2 * width + col) as usize;
                if let Some(u) = uv.get_mut(offset_uv) {
                    *u = rgb_to_u(red, green, blue);
                }
                if let Some(v) = uv.get_mut(offset_uv + 1) {
                    *v = rgb_to_v(red, green, blue);
                }
            }
        }
        (y, uv)
    }

    #[test]
    fn row_conversion_rejects_invalid_sources_before_allocating() {
        for (width, height, stride, format) in [
            (u32::MAX, u32::MAX, u32::MAX, XSIM_FRAME_BGRA),
            (1, u32::MAX, 4, XSIM_FRAME_RGBA),
            (2, 1, 4, XSIM_FRAME_RGBA),
            (1, 1, 4, 0),
            (0, 1, 0, XSIM_FRAME_BGRA),
        ] {
            let view = FrameView {
                seq: 1,
                width,
                height,
                bytes_per_row: stride,
                pixel_format: format,
                transport: FrameTransport::Inline,
                received_at: Instant::now(),
                pixels: &[0; 4],
            };
            assert!(frame_to_i420(view, 16).is_err());
            assert!(frame_to_nv12(view, width, height).is_err());
        }
    }

    #[test]
    fn reused_planes_overwrite_padded_edges_and_keep_their_allocations() {
        let mut view = FrameView {
            seq: 1,
            width: 3,
            height: 3,
            bytes_per_row: 16,
            pixel_format: XSIM_FRAME_BGRA,
            transport: FrameTransport::Inline,
            received_at: Instant::now(),
            pixels: &[0; 48],
        };
        let mut planar = frame_to_i420(view, 4).unwrap();
        let (mut y, mut uv) = frame_to_nv12(view, 4, 4).unwrap();
        let pointers = |planes: &I420Frame, y: &[u8], uv: &[u8]| {
            [
                planes.y_plane.as_ptr(),
                planes.u_plane.as_ptr(),
                planes.v_plane.as_ptr(),
                y.as_ptr(),
                uv.as_ptr(),
            ]
        };
        let before = pointers(&planar, &y, &uv);
        let red = [0, 0, 255, 255].repeat(12);
        view.pixels = &red;
        fill_i420(view, 4, &mut planar).unwrap();
        fill_nv12(view, 4, 4, &mut y, &mut uv).unwrap();
        assert_eq!(before, pointers(&planar, &y, &uv));
        assert_eq!(planar.y_plane, y);
        assert_eq!(y, [rgb_to_y(255, 0, 0); 16]);
        assert_eq!(planar.u_plane, [rgb_to_u(255, 0, 0); 4]);
        assert_eq!(planar.v_plane, [rgb_to_v(255, 0, 0); 4]);
        assert_eq!(uv, [rgb_to_u(255, 0, 0), rgb_to_v(255, 0, 0)].repeat(4));
    }
}
