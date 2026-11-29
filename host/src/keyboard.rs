//! Posts Unicode text and key combinations from the headset into the focused Mac window through
//! Core Graphics (`CGEventPost` to `kCGHIDEventTap`).
//!
//! Typed characters travel as UTF-16 strings via `CGEventKeyboardSetUnicodeString` on a private
//! event source with cleared flags, so Latin, Cyrillic, accented letters and symbols arrive as
//! typed regardless of the Mac's active keyboard input source. Special keys and shortcuts travel
//! as physical US ANSI macOS virtual keycodes with explicit `CGEventFlags`.
//!
//! Posting requires macOS Accessibility (`AXIsProcessTrusted`), just as the pointer in `desktop.rs`
//! does. Under `CRANVR_POINTER_DRY_RUN=1` the module counts and logs every event without posting,
//! and typed characters are never written into live logs.

use cranvr_proto::message::{KeyCode, KeyModifiers};
use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

/// `kCGHIDEventTap`
const HID_EVENT_TAP: u32 = 0;
/// `kCGEventSourceStatePrivate`: isolates posted events from held physical keys on the Mac.
const EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
/// Apple's documented maximum UTF-16 code units for one `CGEventKeyboardSetUnicodeString` call.
const MAX_UNICODE_UNITS: usize = 20;
/// Upper bound on one `ClientMsg::KeyText` message so a malformed message cannot stall the loop.
const MAX_TEXT_BYTES: usize = 4096;

/// `CGEventFlags` bitmasks from `<IOKit/hidsystem/IOLLEvent.h>`.
const FLAG_SHIFT: u64 = 0x0002_0000;
const FLAG_CONTROL: u64 = 0x0004_0000;
const FLAG_OPTION: u64 = 0x0008_0000;
const FLAG_COMMAND: u64 = 0x0010_0000;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
    fn CGEventCreateKeyboardEvent(source: *const c_void, virtual_key: u16, key_down: bool) -> *mut c_void;
    fn CGEventKeyboardSetUnicodeString(event: *mut c_void, length: usize, string: *const u16);
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *mut c_void);
}

/// What the keyboard injected since the host started, or would have injected in a dry run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InjectedKeyCounts {
    /// Unicode chunks posted (or logged in a dry run)
    pub texts: u64,
    /// Total UTF-16 code units posted in Unicode chunks
    pub code_units: u64,
    /// Key press/release pairs posted (special keys, shortcuts, newlines and tabs)
    pub keys: u64,
}

static TEXTS: AtomicU64 = AtomicU64::new(0);
static CODE_UNITS: AtomicU64 = AtomicU64::new(0);
static KEYS: AtomicU64 = AtomicU64::new(0);

/// The keyboard events injected so far.
pub fn injected_counts() -> InjectedKeyCounts {
    InjectedKeyCounts {
        texts: TEXTS.load(Ordering::Relaxed),
        code_units: CODE_UNITS.load(Ordering::Relaxed),
        keys: KEYS.load(Ordering::Relaxed),
    }
}

/// One low-level action planned from a `KeyText` or `Key` message.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Planned {
    Unicode(Vec<u16>),
    Key { code: KeyCode, modifiers: KeyModifiers },
}

/// Splits `text` into `CGEvent`-sized chunks (`<= MAX_UNICODE_UNITS` UTF-16 code units, never
/// splitting a surrogate pair), turning newlines and tabs into explicit Return and Tab key events.
fn plan_text(text: &str) -> Vec<Planned> {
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
                    actions.push(Planned::Unicode(std::mem::take(&mut units)));
                }
                actions.push(Planned::Key { code: KeyCode::Return, modifiers: KeyModifiers::default() });
            }
            '\n' => {
                if !units.is_empty() {
                    actions.push(Planned::Unicode(std::mem::take(&mut units)));
                }
                actions.push(Planned::Key { code: KeyCode::Return, modifiers: KeyModifiers::default() });
            }
            '\t' => {
                if !units.is_empty() {
                    actions.push(Planned::Unicode(std::mem::take(&mut units)));
                }
                actions.push(Planned::Key { code: KeyCode::Tab, modifiers: KeyModifiers::default() });
            }
            other => {
                let mut encoded = [0u16; 2];
                let slice = other.encode_utf16(&mut encoded);
                if units.len() + slice.len() > MAX_UNICODE_UNITS {
                    actions.push(Planned::Unicode(std::mem::take(&mut units)));
                }
                units.extend_from_slice(slice);
            }
        }
    }
    if !units.is_empty() {
        actions.push(Planned::Unicode(units));
    }
    actions
}

/// macOS virtual keycode (`kVK_*` from `<Carbon/HIToolbox/Events.h>`).
fn virtual_key(code: KeyCode) -> u16 {
    match code {
        KeyCode::A => 0x00,
        KeyCode::S => 0x01,
        KeyCode::D => 0x02,
        KeyCode::F => 0x03,
        KeyCode::H => 0x04,
        KeyCode::G => 0x05,
        KeyCode::Z => 0x06,
        KeyCode::X => 0x07,
        KeyCode::C => 0x08,
        KeyCode::V => 0x09,
        KeyCode::B => 0x0B,
        KeyCode::Q => 0x0C,
        KeyCode::W => 0x0D,
        KeyCode::E => 0x0E,
        KeyCode::R => 0x0F,
        KeyCode::Y => 0x10,
        KeyCode::T => 0x11,
        KeyCode::Digit1 => 0x12,
        KeyCode::Digit2 => 0x13,
        KeyCode::Digit3 => 0x14,
        KeyCode::Digit4 => 0x15,
        KeyCode::Digit6 => 0x16,
        KeyCode::Digit5 => 0x17,
        KeyCode::Equal => 0x18,
        KeyCode::Digit9 => 0x19,
        KeyCode::Digit7 => 0x1A,
        KeyCode::Minus => 0x1B,
        KeyCode::Digit8 => 0x1C,
        KeyCode::Digit0 => 0x1D,
        KeyCode::RightBracket => 0x1E,
        KeyCode::O => 0x1F,
        KeyCode::U => 0x20,
        KeyCode::LeftBracket => 0x21,
        KeyCode::I => 0x22,
        KeyCode::P => 0x23,
        KeyCode::Return => 0x24,
        KeyCode::L => 0x25,
        KeyCode::J => 0x26,
        KeyCode::Quote => 0x27,
        KeyCode::K => 0x28,
        KeyCode::Semicolon => 0x29,
        KeyCode::Backslash => 0x2A,
        KeyCode::Comma => 0x2B,
        KeyCode::Slash => 0x2C,
        KeyCode::N => 0x2D,
        KeyCode::M => 0x2E,
        KeyCode::Period => 0x2F,
        KeyCode::Tab => 0x30,
        KeyCode::Space => 0x31,
        KeyCode::Grave => 0x32,
        KeyCode::Backspace => 0x33,
        KeyCode::Escape => 0x35,
        KeyCode::F5 => 0x60,
        KeyCode::F6 => 0x61,
        KeyCode::F7 => 0x62,
        KeyCode::F3 => 0x63,
        KeyCode::F8 => 0x64,
        KeyCode::F9 => 0x65,
        KeyCode::F11 => 0x67,
        KeyCode::F10 => 0x6D,
        KeyCode::F12 => 0x6F,
        KeyCode::Home => 0x73,
        KeyCode::PageUp => 0x74,
        KeyCode::Delete => 0x75,
        KeyCode::F4 => 0x76,
        KeyCode::End => 0x77,
        KeyCode::F2 => 0x78,
        KeyCode::PageDown => 0x79,
        KeyCode::F1 => 0x7A,
        KeyCode::Left => 0x7B,
        KeyCode::Right => 0x7C,
        KeyCode::Down => 0x7D,
        KeyCode::Up => 0x7E,
    }
}

fn modifier_flags(modifiers: KeyModifiers) -> u64 {
    let mut flags = 0u64;
    if modifiers.shift {
        flags |= FLAG_SHIFT;
    }
    if modifiers.control {
        flags |= FLAG_CONTROL;
    }
    if modifiers.option {
        flags |= FLAG_OPTION;
    }
    if modifiers.command {
        flags |= FLAG_COMMAND;
    }
    flags
}

fn build_unicode_event(source: *const c_void, units: &[u16], down: bool) -> *mut c_void {
    unsafe {
        let event = CGEventCreateKeyboardEvent(source, 0, down);
        if !event.is_null() {
            CGEventSetFlags(event, 0);
            CGEventKeyboardSetUnicodeString(event, units.len(), units.as_ptr());
        }
        event
    }
}

fn build_key_event(source: *const c_void, code: KeyCode, modifiers: KeyModifiers, down: bool) -> *mut c_void {
    unsafe {
        let event = CGEventCreateKeyboardEvent(source, virtual_key(code), down);
        if !event.is_null() {
            CGEventSetFlags(event, modifier_flags(modifiers));
        }
        event
    }
}

/// Checks macOS Accessibility permission, refreshing at most every two seconds while untrusted.
fn accessibility_ready() -> bool {
    static TRUSTED: AtomicBool = AtomicBool::new(false);
    static WARNED: AtomicBool = AtomicBool::new(false);
    static CHECKED: Mutex<Option<Instant>> = Mutex::new(None);
    if TRUSTED.load(Ordering::Relaxed) {
        return true;
    }
    let mut checked = CHECKED.lock().unwrap();
    if checked.is_some_and(|at| at.elapsed() < Duration::from_secs(2)) {
        return false;
    }
    *checked = Some(Instant::now());
    if crate::desktop::accessibility_trusted() {
        TRUSTED.store(true, Ordering::Relaxed);
        if WARNED.load(Ordering::Relaxed) {
            log::info!("Keyboard: Accessibility allowed, headset typing is active");
        }
        return true;
    }
    if !WARNED.swap(true, Ordering::Relaxed) {
        log::warn!("Keyboard: Accessibility is off, so headset keys cannot reach Mac apps");
    }
    false
}

fn post_planned(action: &Planned) {
    let dry = crate::desktop::dry_run();
    if !dry && !accessibility_ready() {
        return;
    }
    match action {
        Planned::Unicode(units) => {
            let count = TEXTS.fetch_add(1, Ordering::Relaxed) + 1;
            CODE_UNITS.fetch_add(units.len() as u64, Ordering::Relaxed);
            if dry {
                log::info!("Keyboard (dry run): text chunk {count} ({} UTF-16 units)", units.len());
                return;
            }
            unsafe {
                let source = CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE);
                for down in [true, false] {
                    let event = build_unicode_event(source, units, down);
                    if !event.is_null() {
                        CGEventPost(HID_EVENT_TAP, event);
                        CFRelease(event);
                    }
                }
                if !source.is_null() {
                    CFRelease(source);
                }
            }
        }
        Planned::Key { code, modifiers } => {
            let count = KEYS.fetch_add(1, Ordering::Relaxed) + 1;
            if dry {
                log::info!("Keyboard (dry run): key {count} {code:?} modifiers={modifiers:?}");
                return;
            }
            unsafe {
                let source = CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE);
                for down in [true, false] {
                    let event = build_key_event(source, *code, *modifiers, down);
                    if !event.is_null() {
                        CGEventPost(HID_EVENT_TAP, event);
                        CFRelease(event);
                    }
                }
                if !source.is_null() {
                    CFRelease(source);
                }
            }
        }
    }
}

/// Types `text` into the focused Mac window.
pub fn type_text(text: &str) {
    if text.is_empty() {
        return;
    }
    for action in plan_text(text) {
        post_planned(&action);
    }
}

/// Presses and releases `code` with `modifiers` in the focused Mac window.
pub fn press_key(code: KeyCode, modifiers: KeyModifiers) {
    post_planned(&Planned::Key { code, modifiers });
}

#[cfg(test)]
#[path = "tests/keyboard.rs"]
mod tests;
