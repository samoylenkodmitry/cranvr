//! macOS window enumeration, hit-testing, bounds clipping and window raising for lifted window
//! panels (issue #222).
//!
//! Uses `CGWindowListCopyWindowInfo` in global display points (origin top-left of the primary
//! display, Y down — matching `CGDisplayBounds`). Only normal application windows (`layer == 0`,
//! visible alpha) smaller than 95% of their display's width are offered for lifting: a window as
//! wide as the display gains nothing from being lifted.

use cranvr_vt::ffi::{
    kCFBooleanTrue, kCFNumberFloat64Type, kCFNumberSInt64Type, CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef,
    CFDictionaryGetValue, CFDictionaryRef, CFIndex, CFRelease, CFStringRef, CFTypeRef,
};
use objc2::{
    msg_send,
    runtime::{AnyClass, AnyObject},
};
use objc2_foundation::NSString;
use std::ffi::{c_char, c_void, CStr};

/// A window whose visible width is at least this share of its display gains nothing from lifting.
pub const MAX_LIFT_WIDTH_FRACTION: f64 = 0.95;

/// Smallest visible width and height in display points that can be lifted.
pub const MIN_LIFT_POINTS: f64 = 64.0;

/// Maximum characters kept for a window title sent to the headset.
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
    pub fn contains(self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// One on-screen macOS window in front-to-back order.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub pid: i32,
    pub layer: i32,
    pub alpha: f64,
    pub bounds: Rect,
    pub title: String,
}

/// Geometry of one display managed by the host.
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

/// Whether a window's visible bounds on a display qualify for lifting.
pub fn is_liftable(clipped: &ClippedBounds) -> bool {
    clipped.width_fraction < MAX_LIFT_WIDTH_FRACTION
        && f64::from(clipped.points[0]) >= MIN_LIFT_POINTS
        && f64::from(clipped.points[1]) >= MIN_LIFT_POINTS
        && clipped.size_px[0] >= 64
        && clipped.size_px[1] >= 64
}

/// Finds the topmost normal window under normalized `[u, v]` on `display`, returning `None` if no
/// normal window lies there or if that topmost window is as wide as the display.
pub fn pick_at<'a>(windows: &'a [WindowInfo], display: &DisplayRect, at: [f32; 2]) -> Option<(&'a WindowInfo, ClippedBounds)> {
    if !at[0].is_finite() || !at[1].is_finite() {
        return None;
    }
    let u = f64::from(at[0].clamp(0.0, 1.0));
    let v = f64::from(at[1].clamp(0.0, 1.0));
    let gx = display.bounds.x + u * display.bounds.w;
    let gy = display.bounds.y + v * display.bounds.h;
    let top = windows.iter().find(|w| w.layer == 0 && w.alpha > 0.0 && w.pid > 0 && w.bounds.contains(gx, gy))?;
    let clipped = clip_to_display(top.bounds, display.bounds, display.pixels)?;
    is_liftable(&clipped).then_some((top, clipped))
}

/// Locates an already-lifted `window_id` across `displays`, picking the display with the largest
/// visible area (tie-breaking on `preferred_stream`). Returns `None` when the window closed or
/// moved off all tracked displays.
pub fn locate_window<'a>(
    windows: &'a [WindowInfo],
    window_id: u32,
    displays: &'a [DisplayRect],
    preferred_stream: u8,
) -> Option<(&'a WindowInfo, &'a DisplayRect, ClippedBounds)> {
    let window = windows.iter().find(|w| w.id == window_id && w.layer == 0 && w.alpha > 0.0)?;
    let mut best: Option<(&'a DisplayRect, ClippedBounds, u64)> = None;
    for display in displays {
        let Some(clipped) = clip_to_display(window.bounds, display.bounds, display.pixels) else {
            continue;
        };
        let area = u64::from(clipped.points[0]) * u64::from(clipped.points[1]);
        let replace = match best {
            None => true,
            Some((prev_disp, _, prev_area)) => area > prev_area || (area == prev_area && display.stream == preferred_stream && prev_disp.stream != preferred_stream),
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

/// Global display bounds in points for `display_id`.
pub fn display_bounds(display_id: u32) -> Rect {
    let [x, y, w, h] = crate::desktop::display_bounds_rect(display_id);
    Rect { x, y, w, h }
}

/// Native backing pixel dimensions of `display_id`, matching `desktop::Capture::start_with`.
pub fn display_pixel_size(display_id: u32, bounds: Rect) -> [u32; 2] {
    let points_w = bounds.w.round().max(1.0) as usize;
    let points_h = bounds.h.round().max(1.0) as usize;
    let pixels_w = crate::display_modes::pixel_width(display_id).map_or(points_w * 2, |pixels| pixels.min(points_w * 2));
    let width = (pixels_w & !1).max(2) as u32;
    let height = ((pixels_w * points_h / points_w) & !1).max(2) as u32;
    [width, height]
}

/// Formats a concise display label for a macOS window.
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

/// Lists all currently on-screen macOS windows in front-to-back z-order.
pub fn on_screen_windows() -> Vec<WindowInfo> {
    const OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
    const OPTION_EXCLUDE_DESKTOP: u32 = 1 << 4;
    let array = unsafe { CGWindowListCopyWindowInfo(OPTION_ON_SCREEN_ONLY | OPTION_EXCLUDE_DESKTOP, 0) };
    if array.is_null() {
        return Vec::new();
    }
    let _owned = CfOwned(array as CFTypeRef);
    let count = unsafe { CFArrayGetCount(array) };
    let mut out = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count {
        let dict = unsafe { CFArrayGetValueAtIndex(array, i) as CFDictionaryRef };
        if dict.is_null() {
            continue;
        }
        let Some(id) = dict_i64(dict, unsafe { kCGWindowNumber }).and_then(|v| u32::try_from(v).ok()) else {
            continue;
        };
        let layer = dict_i64(dict, unsafe { kCGWindowLayer }).unwrap_or(0) as i32;
        let pid = dict_i64(dict, unsafe { kCGWindowOwnerPID }).unwrap_or(0) as i32;
        let alpha = dict_f64(dict, unsafe { kCGWindowAlpha }).unwrap_or(1.0);
        let bounds_dict = unsafe { CFDictionaryGetValue(dict, kCGWindowBounds) as CFDictionaryRef };
        if bounds_dict.is_null() {
            continue;
        }
        let mut bounds = Rect::default();
        if unsafe { !CGRectMakeWithDictionaryRepresentation(bounds_dict, &mut bounds) } {
            continue;
        }
        let name = dict_string(dict, unsafe { kCGWindowName });
        let owner = dict_string(dict, unsafe { kCGWindowOwnerName });
        let title = format_title(name.as_deref(), owner.as_deref(), id);
        out.push(WindowInfo { id, pid, layer, alpha, bounds, title });
    }
    out
}

/// Raises and activates macOS window `window_id` owned by `pid` when its lifted panel gets focus.
/// In `CRANVR_POINTER_DRY_RUN=1` mode this only logs and never touches real Mac windows.
pub fn raise_window(window_id: u32, pid: i32, title: &str) {
    if pid <= 0 {
        return;
    }
    if crate::desktop::dry_run() {
        log::info!("Native window {window_id} ({title:?}): dry run, would raise (pid {pid})");
        return;
    }
    activate_pid(pid);
    if crate::desktop::accessibility_trusted() {
        ax_raise_window(pid, window_id);
    }
}

fn activate_pid(pid: i32) {
    const ACTIVATE_IGNORING_OTHER_APPS: usize = 1 << 1;
    let Some(cls) = AnyClass::get(c"NSRunningApplication") else {
        return;
    };
    unsafe {
        let app: *mut AnyObject = msg_send![cls, runningApplicationWithProcessIdentifier: pid];
        if !app.is_null() {
            let _: bool = msg_send![app, activateWithOptions: ACTIVATE_IGNORING_OTHER_APPS];
        }
    }
}

fn ax_raise_window(pid: i32, window_id: u32) {
    type AxGetWindowFn = unsafe extern "C" fn(*const c_void, *mut u32) -> i32;
    let get_window = unsafe {
        let sym = libc::dlsym(libc::RTLD_DEFAULT, c"_AXUIElementGetWindow".as_ptr());
        if sym.is_null() {
            return;
        }
        std::mem::transmute::<*mut c_void, AxGetWindowFn>(sym)
    };
    let app = unsafe { AXUIElementCreateApplication(pid) };
    if app.is_null() {
        return;
    }
    let _app_owned = CfOwned(app);
    let attr_windows = NSString::from_str("AXWindows");
    let mut windows_ref: CFTypeRef = std::ptr::null();
    let status = unsafe { AXUIElementCopyAttributeValue(app, &*attr_windows as *const NSString as CFStringRef, &mut windows_ref) };
    if status != 0 || windows_ref.is_null() {
        return;
    }
    let _windows_owned = CfOwned(windows_ref);
    let count = unsafe { CFArrayGetCount(windows_ref as CFArrayRef) };
    let action_raise = NSString::from_str("AXRaise");
    let attr_main = NSString::from_str("AXMain");
    for i in 0..count {
        let elem = unsafe { CFArrayGetValueAtIndex(windows_ref as CFArrayRef, i) };
        if elem.is_null() {
            continue;
        }
        let mut wid = 0u32;
        if unsafe { get_window(elem, &mut wid) } == 0 && wid == window_id {
            unsafe {
                AXUIElementPerformAction(elem, &*action_raise as *const NSString as CFStringRef);
                AXUIElementSetAttributeValue(elem, &*attr_main as *const NSString as CFStringRef, kCFBooleanTrue);
            }
            break;
        }
    }
}

struct CfOwned(CFTypeRef);

impl Drop for CfOwned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

fn dict_i64(dict: CFDictionaryRef, key: CFStringRef) -> Option<i64> {
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    if val.is_null() {
        return None;
    }
    let mut out = 0i64;
    unsafe { CFNumberGetValue(val, kCFNumberSInt64Type, &mut out as *mut i64 as *mut c_void) != 0 }.then_some(out)
}

fn dict_f64(dict: CFDictionaryRef, key: CFStringRef) -> Option<f64> {
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    if val.is_null() {
        return None;
    }
    let mut out = 0.0f64;
    unsafe { CFNumberGetValue(val, kCFNumberFloat64Type, &mut out as *mut f64 as *mut c_void) != 0 }.then_some(out)
}

fn dict_string(dict: CFDictionaryRef, key: CFStringRef) -> Option<String> {
    const UTF8: u32 = 0x0800_0100;
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    if val.is_null() {
        return None;
    }
    let len = unsafe { CFStringGetLength(val) };
    if len <= 0 {
        return None;
    }
    let cap = unsafe { CFStringGetMaximumSizeForEncoding(len, UTF8) + 1 };
    if cap <= 1 {
        return None;
    }
    let mut buf = vec![0u8; cap as usize];
    let ok = unsafe { CFStringGetCString(val, buf.as_mut_ptr() as *mut c_char, cap, UTF8) != 0 };
    if !ok {
        return None;
    }
    CStr::from_bytes_until_nul(&buf).ok().and_then(|s| s.to_str().ok()).map(str::to_owned)
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFNumberGetValue(number: CFTypeRef, kind: CFIndex, out: *mut c_void) -> u8;
    fn CFStringGetLength(string: CFStringRef) -> CFIndex;
    fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
    fn CFStringGetCString(string: CFStringRef, buffer: *mut c_char, buffer_size: CFIndex, encoding: u32) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGWindowNumber: CFStringRef;
    static kCGWindowLayer: CFStringRef;
    static kCGWindowOwnerPID: CFStringRef;
    static kCGWindowOwnerName: CFStringRef;
    static kCGWindowName: CFStringRef;
    static kCGWindowBounds: CFStringRef;
    static kCGWindowAlpha: CFStringRef;

    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
    fn CGRectMakeWithDictionaryRepresentation(dict: CFDictionaryRef, rect: *mut Rect) -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementCopyAttributeValue(element: CFTypeRef, attribute: CFStringRef, value: *mut CFTypeRef) -> i32;
    fn AXUIElementPerformAction(element: CFTypeRef, action: CFStringRef) -> i32;
    fn AXUIElementSetAttributeValue(element: CFTypeRef, attribute: CFStringRef, value: CFTypeRef) -> i32;
}

#[cfg(test)]
#[path = "tests/window_list.rs"]
mod tests;
