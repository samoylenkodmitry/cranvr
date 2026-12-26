//! CoreGraphics Unicode text chunking, virtual-key event synthesis, and modifier state reset.

use std::ffi::c_void;

/// `kCGHIDEventTap`
pub const HID_EVENT_TAP: u32 = 0;
/// `kCGEventSourceStatePrivate`: isolates posted events from held physical keys on the Mac.
pub const EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
/// Apple's documented maximum UTF-16 code units for one `CGEventKeyboardSetUnicodeString` call.
pub const MAX_UNICODE_UNITS: usize = 20;
/// Upper bound on one text payload so a malformed message cannot stall the input loop.
pub const MAX_TEXT_BYTES: usize = 4096;

/// `kCGEventFlagsChanged`
pub const EVENT_FLAGS_CHANGED: u32 = 12;

/// macOS virtual keycodes (`kVK_Return`, `kVK_Tab`).
pub const VK_RETURN: u16 = 0x24;
pub const VK_TAB: u16 = 0x30;

/// `CGEventFlags` bitmasks from `<IOKit/hidsystem/IOLLEvent.h>`.
pub const FLAG_SHIFT: u64 = 0x0002_0000;
pub const FLAG_CONTROL: u64 = 0x0004_0000;
pub const FLAG_OPTION: u64 = 0x0008_0000;
pub const FLAG_COMMAND: u64 = 0x0010_0000;

/// Left/right Shift, Control, Option, and Command virtual keycodes.
const ALL_MODIFIER_VKS: [u16; 8] = [54, 55, 56, 58, 59, 60, 61, 62];

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
    fn CGEventCreateKeyboardEvent(source: *const c_void, virtual_key: u16, key_down: bool) -> *mut c_void;
    fn CGEventKeyboardSetUnicodeString(event: *mut c_void, length: usize, string: *const u16);
    fn CGEventSetType(event: *mut c_void, kind: u32);
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// One low-level step planned from UTF-8 text input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlannedText {
    /// A chunk of up to [`MAX_UNICODE_UNITS`] UTF-16 code units (never splitting a surrogate pair).
    Unicode(Vec<u16>),
    /// An explicit Return key press/release (`\r`, `\n`, or `\r\n`).
    Return,
    /// An explicit Tab key press/release (`\t`).
    Tab,
}

/// Splits `text` into `CGEvent`-sized chunks (`<= MAX_UNICODE_UNITS` UTF-16 code units, never
/// splitting a surrogate pair), turning newlines and tabs into explicit Return and Tab steps.
pub fn plan_text(text: &str) -> Vec<PlannedText> {
    let end = text.floor_char_boundary(text.len().min(MAX_TEXT_BYTES));
    let mut actions = Vec::new();
    let mut units = Vec::new();
    let mut chars = text[..end].chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if !units.is_empty() {
                    actions.push(PlannedText::Unicode(std::mem::take(&mut units)));
                }
                actions.push(PlannedText::Return);
            }
            '\n' => {
                if !units.is_empty() {
                    actions.push(PlannedText::Unicode(std::mem::take(&mut units)));
                }
                actions.push(PlannedText::Return);
            }
            '\t' => {
                if !units.is_empty() {
                    actions.push(PlannedText::Unicode(std::mem::take(&mut units)));
                }
                actions.push(PlannedText::Tab);
            }
            other => {
                let mut encoded = [0u16; 2];
                let slice = other.encode_utf16(&mut encoded);
                if units.len() + slice.len() > MAX_UNICODE_UNITS {
                    actions.push(PlannedText::Unicode(std::mem::take(&mut units)));
                }
                units.extend_from_slice(slice);
            }
        }
    }
    if !units.is_empty() {
        actions.push(PlannedText::Unicode(units));
    }
    actions
}

/// Creates a private `CGEventSource` (`kCGEventSourceStatePrivate`). Caller releases with
/// [`release_cf`] when non-null.
///
/// # Safety
/// Returns an owned CoreFoundation object pointer (`CGEventSourceRef`) or null.
pub unsafe fn create_private_event_source() -> *mut c_void {
    CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE)
}

/// Releases a non-null CoreFoundation object pointer.
///
/// # Safety
/// `cf` must be a valid owned CoreFoundation pointer or null.
pub unsafe fn release_cf(cf: *mut c_void) {
    if !cf.is_null() {
        CFRelease(cf as *const c_void);
    }
}

/// Builds a CoreGraphics keyboard event carrying UTF-16 `units` with cleared modifier flags.
///
/// # Safety
/// `source` must be null or a valid `CGEventSourceRef`. Caller releases the returned event with
/// [`release_cf`] or [`post_event_and_release`].
pub unsafe fn build_unicode_event(source: *const c_void, units: &[u16], down: bool) -> *mut c_void {
    let event = CGEventCreateKeyboardEvent(source, 0, down);
    if !event.is_null() {
        CGEventSetFlags(event, 0);
        CGEventKeyboardSetUnicodeString(event, units.len(), units.as_ptr());
    }
    event
}

/// Builds a CoreGraphics keyboard event for `virtual_key` with explicit `flags`.
///
/// # Safety
/// `source` must be null or a valid `CGEventSourceRef`. Caller releases the returned event with
/// [`release_cf`] or [`post_event_and_release`].
pub unsafe fn build_virtual_key_event(
    source: *const c_void,
    virtual_key: u16,
    flags: u64,
    down: bool,
) -> *mut c_void {
    let event = CGEventCreateKeyboardEvent(source, virtual_key, down);
    if !event.is_null() {
        CGEventSetFlags(event, flags);
    }
    event
}

/// Posts a non-null `CGEvent` to `kCGHIDEventTap` and releases it.
///
/// # Safety
/// `event` must be null or a valid owned `CGEventRef`.
pub unsafe fn post_event_and_release(event: *mut c_void) {
    if !event.is_null() {
        CGEventPost(HID_EVENT_TAP, event);
        CFRelease(event as *const c_void);
    }
}

/// Posts a key-down and key-up pair carrying UTF-16 `units` with clean modifier flags.
///
/// # Safety
/// `source` must be null or a valid `CGEventSourceRef`.
pub unsafe fn post_unicode_tap(source: *const c_void, units: &[u16]) {
    for down in [true, false] {
        let event = build_unicode_event(source, units, down);
        post_event_and_release(event);
    }
}

/// Posts a key-down and key-up pair for `virtual_key` with explicit `flags`.
///
/// # Safety
/// `source` must be null or a valid `CGEventSourceRef`.
pub unsafe fn post_virtual_key_tap(source: *const c_void, virtual_key: u16, flags: u64) {
    for down in [true, false] {
        let event = build_virtual_key_event(source, virtual_key, flags, down);
        post_event_and_release(event);
    }
}

/// Posts a single key-down or key-up event for `virtual_key` with explicit `flags`.
///
/// # Safety
/// `source` must be null or a valid `CGEventSourceRef`.
pub unsafe fn post_virtual_key(source: *const c_void, virtual_key: u16, flags: u64, down: bool) {
    let event = build_virtual_key_event(source, virtual_key, flags, down);
    post_event_and_release(event);
}

/// Posts a `kCGEventFlagsChanged` event for modifier `virtual_key` with explicit `flags`.
///
/// # Safety
/// `source` must be null or a valid `CGEventSourceRef`.
pub unsafe fn post_modifier_flags_changed(
    source: *const c_void,
    virtual_key: u16,
    flags: u64,
    pressed: bool,
) {
    let event = CGEventCreateKeyboardEvent(source, virtual_key, pressed);
    if !event.is_null() {
        CGEventSetType(event, EVENT_FLAGS_CHANGED);
        CGEventSetFlags(event, flags);
        CGEventPost(HID_EVENT_TAP, event);
        CFRelease(event as *const c_void);
    }
}

/// Clears any latched global modifier state in macOS WindowServer so Command/Option/Shift/Ctrl
/// cannot remain stuck across disconnects or restarts.
pub fn reset_stuck_modifiers() {
    unsafe {
        for vk in ALL_MODIFIER_VKS {
            post_virtual_key(std::ptr::null(), vk, 0, false);
            post_modifier_flags_changed(std::ptr::null(), vk, 0, false);
        }
    }
}
