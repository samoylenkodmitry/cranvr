//! CoreGraphics display geometry, mode metrics, pointer position, and Accessibility checks.

use std::{
    ffi::c_void,
    time::{Duration, Instant},
};

/// Default TTL for [`DisplayBoundsCache`] (250 ms avoids per-event CoreGraphics IPC while
/// picking up display layout changes quickly).
pub const DEFAULT_BOUNDS_TTL: Duration = Duration::from_millis(250);

/// CoreGraphics 2D point in global display coordinates (points).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGPoint {
    pub x: f64,
    pub y: f64,
}

/// CoreGraphics rectangle in global display coordinates (points).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CGRect {
    pub origin: CGPoint,
    pub size: CGPoint,
}

/// Physical pixel resolution and refresh rate of a macOS display's active mode.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayModeInfo {
    pub pixel_width: usize,
    pub pixel_height: usize,
    pub refresh_hz: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayCopyDisplayMode(display: u32) -> *const c_void;
    fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: *const c_void) -> f64;
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

/// Returns the `CGDirectDisplayID` of the main display.
pub fn main_display_id() -> u32 {
    unsafe { CGMainDisplayID() }
}

/// Returns global display bounds in points for `display_id`.
pub fn display_bounds(display_id: u32) -> CGRect {
    unsafe { CGDisplayBounds(display_id) }
}

/// Returns global display bounds `[x, y, width, height]` in points for `display_id`.
pub fn display_bounds_rect(display_id: u32) -> [f64; 4] {
    let r = display_bounds(display_id);
    [r.origin.x, r.origin.y, r.size.x, r.size.y]
}

/// Returns physical pixel dimensions and refresh rate for `display_id`'s current mode.
pub fn display_mode(display_id: u32) -> Option<DisplayModeInfo> {
    unsafe {
        let mode = CGDisplayCopyDisplayMode(display_id);
        if mode.is_null() {
            return None;
        }
        let info = DisplayModeInfo {
            pixel_width: CGDisplayModeGetPixelWidth(mode),
            pixel_height: CGDisplayModeGetPixelHeight(mode),
            refresh_hz: CGDisplayModeGetRefreshRate(mode),
        };
        CFRelease(mode);
        Some(info)
    }
}

/// Returns the physical pixel width of `display_id` in its current mode, when positive.
pub fn display_pixel_width(display_id: u32) -> Option<usize> {
    display_mode(display_id).and_then(|m| (m.pixel_width > 0).then_some(m.pixel_width))
}

/// Returns the mouse cursor position in global display coordinates. Needs no permission.
pub fn mouse_location() -> Option<CGPoint> {
    unsafe {
        let event = CGEventCreate(std::ptr::null());
        if event.is_null() {
            return None;
        }
        let point = CGEventGetLocation(event);
        CFRelease(event as *const c_void);
        Some(point)
    }
}

/// Whether macOS Accessibility allows this process to post mouse and keyboard events.
pub fn accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// Caches `CGDisplayBounds` lookups for a configurable TTL so high-frequency pointer and cursor
/// loops avoid repeated CoreGraphics IPC calls.
pub struct DisplayBoundsCache {
    display_id: u32,
    bounds: CGRect,
    fetched_at: Option<Instant>,
    ttl: Duration,
}

impl DisplayBoundsCache {
    /// Creates an empty cache that refreshes entries older than `ttl`.
    pub fn new(ttl: Duration) -> Self {
        Self {
            display_id: 0,
            bounds: CGRect::default(),
            fetched_at: None,
            ttl,
        }
    }

    /// Returns cached bounds for `display_id`, refreshing from `CGDisplayBounds` when stale or
    /// when `display_id` changed.
    pub fn get(&mut self, display_id: u32) -> CGRect {
        self.get_with(display_id, Instant::now(), display_bounds)
    }

    /// Returns cached bounds for the main display (`CGMainDisplayID()`), refreshing when stale.
    pub fn get_main(&mut self) -> CGRect {
        self.get_with(0, Instant::now(), |_| display_bounds(main_display_id()))
    }

    /// Pure cache lookup helper using explicit `now` and `fetch` callback (for deterministic tests).
    pub fn get_with(
        &mut self,
        display_id: u32,
        now: Instant,
        fetch: impl FnOnce(u32) -> CGRect,
    ) -> CGRect {
        let stale = self.fetched_at.is_none_or(|at| {
            self.display_id != display_id || now.saturating_duration_since(at) >= self.ttl
        });
        if stale {
            self.bounds = fetch(display_id);
            self.display_id = display_id;
            self.fetched_at = Some(now);
        }
        self.bounds
    }

    /// Forces the next lookup to re-query CoreGraphics.
    pub fn invalidate(&mut self) {
        self.fetched_at = None;
    }
}

impl Default for DisplayBoundsCache {
    fn default() -> Self {
        Self::new(DEFAULT_BOUNDS_TTL)
    }
}
