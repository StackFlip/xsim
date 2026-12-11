//! Screen rotation math, viewport coordinate inversion, and BGRA pixel rotation.

use serde::{Deserialize, Serialize};

use crate::ShmFrameMeta;

const MAX_BP: u16 = 10_000;

/// Clockwise 90-degree orientation states supported by `xsim-viewer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Rotation {
    #[default]
    Portrait0,
    LandscapeRight90,
    PortraitUpsideDown180,
    LandscapeLeft270,
}

impl Rotation {
    /// Rotate 90 degrees clockwise.
    #[must_use]
    pub const fn rotate_cw(self) -> Self {
        match self {
            Self::Portrait0 => Self::LandscapeRight90,
            Self::LandscapeRight90 => Self::PortraitUpsideDown180,
            Self::PortraitUpsideDown180 => Self::LandscapeLeft270,
            Self::LandscapeLeft270 => Self::Portrait0,
        }
    }

    /// Rotate 90 degrees counter-clockwise.
    #[must_use]
    pub const fn rotate_ccw(self) -> Self {
        match self {
            Self::Portrait0 => Self::LandscapeLeft270,
            Self::LandscapeLeft270 => Self::PortraitUpsideDown180,
            Self::PortraitUpsideDown180 => Self::LandscapeRight90,
            Self::LandscapeRight90 => Self::Portrait0,
        }
    }

    /// Return `simctl ui <udid> orientation` string corresponding to this display rotation.
    #[must_use]
    pub const fn as_orientation_str(self) -> &'static str {
        match self {
            Self::Portrait0 => "portrait",
            Self::LandscapeRight90 => "landscape-right",
            Self::PortraitUpsideDown180 => "portrait-upside-down",
            Self::LandscapeLeft270 => "landscape-left",
        }
    }

    /// Return displayed `(width, height)` for a raw `(frame_w, frame_h)` framebuffer.
    #[must_use]
    pub const fn display_dims(self, frame_w: u32, frame_h: u32) -> (u32, u32) {
        match self {
            Self::Portrait0 | Self::PortraitUpsideDown180 => (frame_w, frame_h),
            Self::LandscapeRight90 | Self::LandscapeLeft270 => (frame_h, frame_w),
        }
    }

    /// Whether this rotation swaps X/Y axes and requires CPU pixel transposition.
    #[must_use]
    pub const fn swaps_axes(self) -> bool {
        matches!(self, Self::LandscapeRight90 | Self::LandscapeLeft270)
    }

    /// Transform displayed content basis-point coordinates `(u_bp, v_bp)` back into raw guest portrait coordinates.
    #[must_use]
    pub const fn transform_viewport_bp(self, u_bp: u16, v_bp: u16) -> (u16, u16) {
        let u = if u_bp > MAX_BP { MAX_BP } else { u_bp };
        let v = if v_bp > MAX_BP { MAX_BP } else { v_bp };
        match self {
            Self::Portrait0 => (u, v),
            Self::PortraitUpsideDown180 => (MAX_BP - u, MAX_BP - v),
            Self::LandscapeRight90 => (v, MAX_BP - u),
            Self::LandscapeLeft270 => (MAX_BP - v, u),
        }
    }
}

/// Rotate raw 4-bpp pixels into `dst` when `rot.swaps_axes()` is true, returning rotated [`ShmFrameMeta`].
///
/// For `Portrait0` and `PortraitUpsideDown180`, callers present without copying via Vulkan blit offsets.
#[must_use]
pub fn rotate_shm_pixels(
    meta: ShmFrameMeta,
    src: &[u8],
    rot: Rotation,
    dst: &mut Vec<u8>,
) -> Option<ShmFrameMeta> {
    if !rot.swaps_axes() || meta.width == 0 || meta.height == 0 {
        return None;
    }
    let w = usize::try_from(meta.width).ok()?;
    let h = usize::try_from(meta.height).ok()?;
    let src_bpr = usize::try_from(meta.bytes_per_row).ok()?;
    let need_src = src_bpr.checked_mul(h)?;
    if src_bpr < w.checked_mul(4)? || src.len() < need_src {
        return None;
    }
    let dst_w = h;
    let dst_h = w;
    let dst_bpr = dst_w.checked_mul(4)?;
    let total = dst_bpr.checked_mul(dst_h)?;
    dst.resize(total, 0);

    rotate_4bpp_grid(src, dst, w, h, src_bpr, dst_bpr, rot);

    let out_w = u32::try_from(dst_w).ok()?;
    let out_h = u32::try_from(dst_h).ok()?;
    let out_bpr = u32::try_from(dst_bpr).ok()?;
    Some(ShmFrameMeta {
        sequence: meta.sequence,
        slot: meta.slot,
        slot_count: meta.slot_count,
        slot_capacity: meta.slot_capacity,
        width: out_w,
        height: out_h,
        bytes_per_row: out_bpr,
        pixel_format: meta.pixel_format,
        payload_bytes: total,
        display_id: meta.display_id,
    })
}

fn rotate_4bpp_grid(
    src: &[u8],
    dst: &mut [u8],
    w: usize,
    h: usize,
    src_bpr: usize,
    dst_bpr: usize,
    rot: Rotation,
) {
    let cw = matches!(rot, Rotation::LandscapeRight90);
    for y in 0..h {
        let row_off = y * src_bpr;
        for x in 0..w {
            let s_off = row_off + x * 4;
            let (dx, dy) = if cw { (h - 1 - y, x) } else { (y, w - 1 - x) };
            let d_off = dy * dst_bpr + dx * 4;
            if let (Some(px), Some(out)) =
                (src.get(s_off..s_off + 4), dst.get_mut(d_off..d_off + 4))
            {
                out.copy_from_slice(px);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_rotations_and_inverts_viewport_coordinates() {
        let mut r = Rotation::Portrait0;
        r = r.rotate_cw();
        assert_eq!(r, Rotation::LandscapeRight90);
        r = r.rotate_cw();
        assert_eq!(r, Rotation::PortraitUpsideDown180);
        r = r.rotate_cw();
        assert_eq!(r, Rotation::LandscapeLeft270);
        r = r.rotate_cw();
        assert_eq!(r, Rotation::Portrait0);
        assert_eq!(r.rotate_ccw(), Rotation::LandscapeLeft270);

        assert_eq!(
            Rotation::Portrait0.transform_viewport_bp(1234, 5678),
            (1234, 5678)
        );
        assert_eq!(
            Rotation::PortraitUpsideDown180.transform_viewport_bp(2000, 3000),
            (8000, 7000)
        );
        // Top-left raw corner maps to (10000, 0) in 90 deg CW and back to (0, 0).
        assert_eq!(
            Rotation::LandscapeRight90.transform_viewport_bp(10_000, 0),
            (0, 0)
        );
        // Top-left raw corner maps to (0, 10000) in 270 deg CW and back to (0, 0).
        assert_eq!(
            Rotation::LandscapeLeft270.transform_viewport_bp(0, 10_000),
            (0, 0)
        );
    }

    #[test]
    fn rotates_shm_bgra_90_and_270_accurately() {
        // 2x3 image: top-left=(1,0,0,255), top-right=(2,0,0,255), bottom-left=(3,0,0,255)
        let mut src = vec![0_u8; 2 * 3 * 4];
        src[0..4].copy_from_slice(&[1, 0, 0, 255]);
        src[4..8].copy_from_slice(&[2, 0, 0, 255]);
        src[16..20].copy_from_slice(&[3, 0, 0, 255]);
        let meta = ShmFrameMeta {
            sequence: 7,
            slot: 0,
            slot_count: 1,
            slot_capacity: 64,
            width: 2,
            height: 3,
            bytes_per_row: 8,
            pixel_format: crate::shm::PixelFormat::Bgra8888,
            payload_bytes: 24,
            display_id: 0,
        };
        let mut dst = Vec::new();
        let right_meta =
            rotate_shm_pixels(meta, &src, Rotation::LandscapeRight90, &mut dst).unwrap();
        assert_eq!((right_meta.width, right_meta.height), (3, 2));
        // Top-left (0,0) in 90 CW moves to (x=2, y=0) -> byte index 2*4 = 8.
        assert_eq!(&dst[8..12], &[1, 0, 0, 255]);

        let left_meta =
            rotate_shm_pixels(meta, &src, Rotation::LandscapeLeft270, &mut dst).unwrap();
        assert_eq!((left_meta.width, left_meta.height), (3, 2));
        // Top-left (0,0) in 270 CW moves to (x=0, y=1) -> byte index 12.
        assert_eq!(&dst[12..16], &[1, 0, 0, 255]);
    }
}
