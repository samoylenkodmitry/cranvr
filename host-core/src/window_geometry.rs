//! Platform-independent window hit-testing, display clipping and title formatting for lifted
//! window panels.

/// A window whose visible width reaches this share of its display gains nothing from lifting.
pub const MAX_LIFT_WIDTH_FRACTION: f64 = 0.95;

/// Smallest visible width and height in display points that a host offers for lifting.
pub const MIN_LIFT_POINTS: f64 = 64.0;

/// Maximum characters kept in a window title sent to the headset.
const MAX_TITLE_CHARS: usize = 48;

/// Axis-aligned rectangle in global display points (origin top-left of primary display, Y down).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    /// Reports whether `(px, py)` falls inside this rectangle.
    pub fn contains(self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// One visible host window in front-to-back z-order.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub pid: i32,
    pub layer: i32,
    pub alpha: f64,
    pub bounds: Rect,
    pub title: String,
}

/// Geometry of one display managed by a host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayRect {
    pub stream: u8,
    pub display_id: u32,
    pub bounds: Rect,
    pub pixels: [u32; 2],
}

/// Window bounds clipped to one display, in normalized UV, even-aligned backing pixels and points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClippedBounds {
    /// Visible bounds normalized to `[0.0, 1.0]` on the display: `[u0, v0, u1, v1]`.
    pub bounds_uv: [f32; 4],
    /// Even-aligned crop rectangle in display backing pixels: `[x, y, width, height]`.
    pub crop_px: [u32; 4],
    /// Visible size in even-aligned display backing pixels: `[width, height]`.
    pub size_px: [u32; 2],
    /// Visible size in display points: `[width, height]`.
    pub points: [u32; 2],
    /// Ratio of visible window width to display width.
    pub width_fraction: f64,
}

/// Clips `window` to `display` and converts to normalized UV and even-aligned backing pixels.
pub fn clip_to_display(window: Rect, display: Rect, display_px: [u32; 2]) -> Option<ClippedBounds> {
    if display.w <= 0.0 || display.h <= 0.0 || display_px[0] < 2 || display_px[1] < 2 {
        return None;
    }
    let x0 = window.x.max(display.x);
    let y0 = window.y.max(display.y);
    let x1 = (window.x + window.w).min(display.x + display.w);
    let y1 = (window.y + window.h).min(display.y + display.h);
    let vis_w = x1 - x0;
    let vis_h = y1 - y0;
    if vis_w < 1.0 || vis_h < 1.0 {
        return None;
    }
    let u0 = ((x0 - display.x) / display.w).clamp(0.0, 1.0) as f32;
    let v0 = ((y0 - display.y) / display.h).clamp(0.0, 1.0) as f32;
    let u1 = ((x1 - display.x) / display.w).clamp(0.0, 1.0) as f32;
    let v1 = ((y1 - display.y) / display.h).clamp(0.0, 1.0) as f32;
    let [pw, ph] = display_px;
    let cx = ((f64::from(u0) * f64::from(pw)).round() as u32).min(pw - 2) & !1;
    let cy = ((f64::from(v0) * f64::from(ph)).round() as u32).min(ph - 2) & !1;
    let rx = ((f64::from(u1) * f64::from(pw)).round() as u32).min(pw) & !1;
    let ry = ((f64::from(v1) * f64::from(ph)).round() as u32).min(ph) & !1;
    let cw = rx.saturating_sub(cx) & !1;
    let ch = ry.saturating_sub(cy) & !1;
    if cw < 2 || ch < 2 {
        return None;
    }
    Some(ClippedBounds {
        bounds_uv: [u0, v0, u1, v1],
        crop_px: [cx, cy, cw, ch],
        size_px: [cw, ch],
        points: [vis_w.round().max(1.0) as u32, vis_h.round().max(1.0) as u32],
        width_fraction: vis_w / display.w,
    })
}

/// Reports whether a window's visible bounds on a display qualify for lifting.
pub fn is_liftable(clipped: &ClippedBounds) -> bool {
    clipped.width_fraction < MAX_LIFT_WIDTH_FRACTION
        && f64::from(clipped.points[0]) >= MIN_LIFT_POINTS
        && f64::from(clipped.points[1]) >= MIN_LIFT_POINTS
        && clipped.size_px[0] >= 64
        && clipped.size_px[1] >= 64
}

/// Finds the topmost normal window under normalized `[u, v]` on `display`.
pub fn pick_at<'a>(
    windows: &'a [WindowInfo],
    display: &DisplayRect,
    at: [f32; 2],
) -> Option<(&'a WindowInfo, ClippedBounds)> {
    if !at[0].is_finite() || !at[1].is_finite() {
        return None;
    }
    let u = f64::from(at[0].clamp(0.0, 1.0));
    let v = f64::from(at[1].clamp(0.0, 1.0));
    let gx = display.bounds.x + u * display.bounds.w;
    let gy = display.bounds.y + v * display.bounds.h;
    let top = windows
        .iter()
        .find(|w| w.layer == 0 && w.alpha > 0.0 && w.pid > 0 && w.bounds.contains(gx, gy))?;
    let clipped = clip_to_display(top.bounds, display.bounds, display.pixels)?;
    is_liftable(&clipped).then_some((top, clipped))
}

/// Locates an already-lifted `window_id` across `displays`, picking the display with the largest
/// visible area and tie-breaking on `preferred_stream`.
pub fn locate_window<'a>(
    windows: &'a [WindowInfo],
    window_id: u32,
    displays: &'a [DisplayRect],
    preferred_stream: u8,
) -> Option<(&'a WindowInfo, &'a DisplayRect, ClippedBounds)> {
    let window = windows
        .iter()
        .find(|w| w.id == window_id && w.layer == 0 && w.alpha > 0.0)?;
    let mut best: Option<(&'a DisplayRect, ClippedBounds, u64)> = None;
    for display in displays {
        let Some(clipped) = clip_to_display(window.bounds, display.bounds, display.pixels) else {
            continue;
        };
        let area = u64::from(clipped.points[0]) * u64::from(clipped.points[1]);
        let replace = match best {
            None => true,
            Some((prev_disp, _, prev_area)) => {
                area > prev_area
                    || (area == prev_area
                        && display.stream == preferred_stream
                        && prev_disp.stream != preferred_stream)
            }
        };
        if replace {
            best = Some((display, clipped, area));
        }
    }
    best.map(|(display, clipped, _)| (window, display, clipped))
}

/// Computes the even-aligned crop pixel rectangle inside a capture of size `capture_px` for
/// normalized `bounds_uv`, clamped to at least 64 x 64 when the capture allows.
pub fn crop_rect_for_capture(bounds_uv: [f32; 4], capture_px: [u32; 2]) -> Option<[u32; 4]> {
    let [pw, ph] = capture_px;
    if pw < 64 || ph < 64 {
        return None;
    }
    let u0 = f64::from(bounds_uv[0].clamp(0.0, 1.0));
    let v0 = f64::from(bounds_uv[1].clamp(0.0, 1.0));
    let u1 = f64::from(bounds_uv[2].clamp(0.0, 1.0));
    let v1 = f64::from(bounds_uv[3].clamp(0.0, 1.0));
    let mut cx = ((u0 * f64::from(pw)).round() as u32).min(pw - 64) & !1;
    let mut cy = ((v0 * f64::from(ph)).round() as u32).min(ph - 64) & !1;
    let rx = ((u1 * f64::from(pw)).round() as u32).min(pw) & !1;
    let ry = ((v1 * f64::from(ph)).round() as u32).min(ph) & !1;
    let mut cw = rx.saturating_sub(cx).max(64) & !1;
    let mut ch = ry.saturating_sub(cy).max(64) & !1;
    if cx + cw > pw {
        cx = pw.saturating_sub(cw) & !1;
        cw = pw.saturating_sub(cx) & !1;
    }
    if cy + ch > ph {
        cy = ph.saturating_sub(ch) & !1;
        ch = ph.saturating_sub(cy) & !1;
    }
    (cw >= 64 && ch >= 64).then_some([cx, cy, cw, ch])
}

/// Formats a concise display label for a host window.
pub fn format_title(window_name: Option<&str>, owner_name: Option<&str>, window_id: u32) -> String {
    let raw = window_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| owner_name.map(str::trim).filter(|s| !s.is_empty()));
    match raw {
        Some(text) => {
            let mut out = String::new();
            for ch in text.chars().take(MAX_TITLE_CHARS) {
                out.push(ch);
            }
            out
        }
        None => format!("Window {window_id}"),
    }
}
