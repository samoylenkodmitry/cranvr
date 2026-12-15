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

pub use cranvr_host_core::window_geometry::{
    crop_rect_for_capture, format_title, locate_window, pick_at, DisplayRect, Rect, WindowInfo,
};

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
