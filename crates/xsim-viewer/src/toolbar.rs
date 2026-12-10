//! Pure-Rust hardware control toolbar layout, hit-testing, and BGRA rasterizer.

/// Fixed top toolbar strip height in physical pixels when enabled.
pub const TOOLBAR_HEIGHT_PX: u32 = 44;

const BUTTON_COUNT: usize = 8;
const BG_COLOR: [u8; 4] = [0x26, 0x20, 0x1E, 0xFF]; // #1E2026 in BGRA
const BORDER_COLOR: [u8; 4] = [0x3A, 0x31, 0x2D, 0xFF]; // #2D313A
const BTN_COLOR: [u8; 4] = [0x32, 0x2B, 0x28, 0xFF];
const HOVER_COLOR: [u8; 4] = [0x48, 0x3C, 0x36, 0xFF];
const PRESSED_COLOR: [u8; 4] = [0xE6, 0x82, 0x3B, 0xFF]; // #3B82E6
const ICON_COLOR: [u8; 4] = [0xF2, 0xEA, 0xE6, 0xFF]; // #E6EAF2

/// Hardware actions exposed by the viewer toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarAction {
    Home,
    Lock,
    VolumeUp,
    VolumeDown,
    RotateLeft,
    RotateRight,
    Shake,
    Screenshot,
}

const ORDERED_ACTIONS: [ToolbarAction; BUTTON_COUNT] = [
    ToolbarAction::Home,
    ToolbarAction::Lock,
    ToolbarAction::VolumeUp,
    ToolbarAction::VolumeDown,
    ToolbarAction::RotateLeft,
    ToolbarAction::RotateRight,
    ToolbarAction::Shake,
    ToolbarAction::Screenshot,
];

/// Rendered BGRA8888 pixel strip ready for Vulkan staging upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolbarStrip {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Hit-test a pointer position against the rendered toolbar buttons.
#[must_use]
pub fn hit_test(window_width: u32, px: f64, py: f64) -> Option<ToolbarAction> {
    if window_width == 0 || py < 0.0 || py >= f64::from(TOOLBAR_HEIGHT_PX) {
        return None;
    }
    let (btn_w, gap, start_x, top_y, btn_h) = button_geometry(window_width);
    if py < f64::from(top_y) || py >= f64::from(top_y + btn_h) || px < f64::from(start_x) {
        return None;
    }
    for (idx, action) in ORDERED_ACTIONS.iter().enumerate() {
        let bx = start_x + u32::try_from(idx).unwrap_or(0) * (btn_w + gap);
        if px >= f64::from(bx) && px < f64::from(bx + btn_w) {
            return Some(*action);
        }
    }
    None
}

/// Rasterize the horizontal top toolbar strip in `BGRA8888` at `(window_width, TOOLBAR_HEIGHT_PX)`.
#[must_use]
pub fn render_toolbar(
    window_width: u32,
    hovered: Option<ToolbarAction>,
    pressed: Option<ToolbarAction>,
) -> ToolbarStrip {
    let width = window_width.max(1);
    let height = TOOLBAR_HEIGHT_PX;
    let total = usize::try_from(width)
        .unwrap_or(1)
        .saturating_mul(usize::try_from(height).unwrap_or(1))
        .saturating_mul(4);
    let mut pixels = vec![0_u8; total];
    fill_rect(&mut pixels, width, 0, 0, width, height, BG_COLOR);
    fill_rect(&mut pixels, width, 0, height - 1, width, 1, BORDER_COLOR);

    let (btn_w, gap, start_x, top_y, btn_h) = button_geometry(width);
    for (idx, action) in ORDERED_ACTIONS.iter().enumerate() {
        let bx = start_x + u32::try_from(idx).unwrap_or(0) * (btn_w + gap);
        let fill = if pressed == Some(*action) {
            PRESSED_COLOR
        } else if hovered == Some(*action) {
            HOVER_COLOR
        } else {
            BTN_COLOR
        };
        fill_rect(&mut pixels, width, bx, top_y, btn_w, btn_h, fill);
        let cx = bx + btn_w / 2;
        let cy = top_y + btn_h / 2;
        draw_icon(&mut pixels, width, cx, cy, *action);
    }
    ToolbarStrip {
        width,
        height,
        pixels,
    }
}

fn button_geometry(window_width: u32) -> (u32, u32, u32, u32, u32) {
    let gap = 6_u32;
    let count = u32::try_from(BUTTON_COUNT).unwrap_or(8);
    let avail = window_width.saturating_sub(16);
    let max_btn = avail.saturating_sub(gap * (count - 1)) / count;
    let btn_w = max_btn.clamp(12, 36);
    let total_w = btn_w * count + gap * (count - 1);
    let start_x = window_width.saturating_sub(total_w) / 2;
    (btn_w, gap, start_x, 8, TOOLBAR_HEIGHT_PX - 16)
}

fn fill_rect(pixels: &mut [u8], stride_px: u32, x: u32, y: u32, w: u32, h: u32, color: [u8; 4]) {
    let stride = usize::try_from(stride_px).unwrap_or(1);
    let x0 = usize::try_from(x).unwrap_or(0).min(stride);
    let x1 = usize::try_from(x.saturating_add(w))
        .unwrap_or(stride)
        .min(stride);
    let y0 = usize::try_from(y).unwrap_or(0);
    let y1 = usize::try_from(y.saturating_add(h)).unwrap_or(y0);
    for row in y0..y1 {
        let base = row.saturating_mul(stride).saturating_mul(4);
        for col in x0..x1 {
            let off = base + col * 4;
            if let Some(dst) = pixels.get_mut(off..off + 4) {
                dst.copy_from_slice(&color);
            }
        }
    }
}

fn set_px(pixels: &mut [u8], stride_px: u32, x: i32, y: i32, color: [u8; 4]) {
    if x < 0 || y < 0 {
        return;
    }
    let Ok(ux) = usize::try_from(x) else { return };
    let Ok(uy) = usize::try_from(y) else { return };
    let stride = usize::try_from(stride_px).unwrap_or(1);
    if ux >= stride {
        return;
    }
    let off = (uy.saturating_mul(stride) + ux).saturating_mul(4);
    if let Some(dst) = pixels.get_mut(off..off + 4) {
        dst.copy_from_slice(&color);
    }
}

fn draw_icon(pixels: &mut [u8], stride: u32, center_x: u32, center_y: u32, action: ToolbarAction) {
    let cx = i32::try_from(center_x).unwrap_or(0);
    let cy = i32::try_from(center_y).unwrap_or(0);
    match action {
        ToolbarAction::Home => draw_box_outline(pixels, stride, cx, cy, 5),
        ToolbarAction::Lock => draw_lock(pixels, stride, cx, cy),
        ToolbarAction::VolumeUp => draw_plus(pixels, stride, cx, cy),
        ToolbarAction::VolumeDown => draw_hline(pixels, stride, cx - 4, cy, 9),
        ToolbarAction::RotateLeft => draw_rotate_arrow(pixels, stride, cx, cy, -1),
        ToolbarAction::RotateRight => draw_rotate_arrow(pixels, stride, cx, cy, 1),
        ToolbarAction::Shake => draw_shake(pixels, stride, cx, cy),
        ToolbarAction::Screenshot => draw_camera(pixels, stride, cx, cy),
    }
}

fn draw_box_outline(pixels: &mut [u8], stride: u32, cx: i32, cy: i32, r: i32) {
    for d in -r..=r {
        set_px(pixels, stride, cx + d, cy - r, ICON_COLOR);
        set_px(pixels, stride, cx + d, cy + r, ICON_COLOR);
        set_px(pixels, stride, cx - r, cy + d, ICON_COLOR);
        set_px(pixels, stride, cx + r, cy + d, ICON_COLOR);
    }
}

fn draw_hline(pixels: &mut [u8], stride: u32, x0: i32, y: i32, len: i32) {
    for dx in 0..len {
        set_px(pixels, stride, x0 + dx, y, ICON_COLOR);
        set_px(pixels, stride, x0 + dx, y + 1, ICON_COLOR);
    }
}

fn draw_plus(pixels: &mut [u8], stride: u32, cx: i32, cy: i32) {
    draw_hline(pixels, stride, cx - 4, cy, 9);
    for dy in -4..=4 {
        set_px(pixels, stride, cx, cy + dy, ICON_COLOR);
        set_px(pixels, stride, cx + 1, cy + dy, ICON_COLOR);
    }
}

fn draw_lock(pixels: &mut [u8], stride: u32, cx: i32, cy: i32) {
    for dy in 0..=4 {
        draw_hline(pixels, stride, cx - 4, cy + dy, 9);
    }
    for d in -2..=2 {
        set_px(pixels, stride, cx + d, cy - 4, ICON_COLOR);
    }
    for dy in -3..0 {
        set_px(pixels, stride, cx - 2, cy + dy, ICON_COLOR);
        set_px(pixels, stride, cx + 2, cy + dy, ICON_COLOR);
    }
}

fn draw_rotate_arrow(pixels: &mut [u8], stride: u32, cx: i32, cy: i32, dir: i32) {
    draw_box_outline(pixels, stride, cx, cy, 4);
    for d in 1..=4 {
        set_px(
            pixels,
            stride,
            cx + dir * d,
            cy - 4 - (4 - d) / 2,
            ICON_COLOR,
        );
        set_px(pixels, stride, cx + dir * (4 - (d / 2)), cy - d, ICON_COLOR);
    }
}

fn draw_shake(pixels: &mut [u8], stride: u32, cx: i32, cy: i32) {
    draw_box_outline(pixels, stride, cx, cy, 3);
    for dy in -3..=3 {
        let tilt = (dy + 3) % 2;
        set_px(pixels, stride, cx - 6 + tilt, cy + dy, ICON_COLOR);
        set_px(pixels, stride, cx + 6 - tilt, cy + dy, ICON_COLOR);
    }
}

fn draw_camera(pixels: &mut [u8], stride: u32, cx: i32, cy: i32) {
    draw_box_outline(pixels, stride, cx, cy + 1, 5);
    draw_hline(pixels, stride, cx - 2, cy - 5, 5);
    draw_box_outline(pixels, stride, cx, cy + 1, 2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_tests_all_eight_buttons_and_renders_strip() {
        let strip = render_toolbar(420, Some(ToolbarAction::Home), Some(ToolbarAction::Shake));
        assert_eq!(strip.width, 420);
        assert_eq!(strip.height, TOOLBAR_HEIGHT_PX);
        assert_eq!(strip.pixels.len(), 420 * 44 * 4);
        assert!(strip.pixels.iter().any(|&b| b != 0));

        let (btn_w, gap, start_x, top_y, btn_h) = button_geometry(420);
        let mid_y = f64::from(top_y + btn_h / 2);
        for (idx, expected) in ORDERED_ACTIONS.iter().enumerate() {
            let bx = start_x + u32::try_from(idx).unwrap() * (btn_w + gap) + btn_w / 2;
            assert_eq!(hit_test(420, f64::from(bx), mid_y), Some(*expected));
        }
        assert_eq!(hit_test(420, 2.0, mid_y), None);
        assert_eq!(hit_test(420, 210.0, f64::from(TOOLBAR_HEIGHT_PX + 5)), None);
    }
}
