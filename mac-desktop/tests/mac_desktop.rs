use cranvr_mac_desktop::{
    display::{CGPoint, CGRect, DisplayBoundsCache},
    keyboard::{
        build_unicode_event, build_virtual_key_event, create_private_event_source, plan_text,
        release_cf, PlannedText, FLAG_COMMAND, FLAG_SHIFT, MAX_TEXT_BYTES, MAX_UNICODE_UNITS,
        VK_RETURN,
    },
};
use std::{
    ffi::c_void,
    time::{Duration, Instant},
};

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventGetType(event: *mut c_void) -> u32;
    fn CGEventGetFlags(event: *mut c_void) -> u64;
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    fn CGEventKeyboardGetUnicodeString(
        event: *mut c_void,
        max_len: usize,
        actual_len: *mut usize,
        buffer: *mut u16,
    );
}

const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const KEYBOARD_EVENT_KEYCODE: u32 = 9;

#[test]
fn plan_text_splits_twenty_unit_chunks_without_breaking_surrogate_pairs_or_control_keys() {
    let text = format!("{}😀tail\r\nпривет\t!", "a".repeat(19));
    let planned = plan_text(&text);
    assert_eq!(
        planned,
        vec![
            PlannedText::Unicode("a".repeat(19).encode_utf16().collect()),
            PlannedText::Unicode("😀tail".encode_utf16().collect()),
            PlannedText::Return,
            PlannedText::Unicode("привет".encode_utf16().collect()),
            PlannedText::Tab,
            PlannedText::Unicode("!".encode_utf16().collect()),
        ]
    );
}

#[test]
fn plan_text_clamps_long_utf8_on_char_boundary() {
    let huge = "😀".repeat(MAX_TEXT_BYTES);
    let planned = plan_text(&huge);
    let total_units: usize = planned
        .iter()
        .map(|p| match p {
            PlannedText::Unicode(u) => {
                assert!(u.len() <= MAX_UNICODE_UNITS);
                u.len()
            }
            _ => 0,
        })
        .sum();
    // Each 4-byte emoji is 2 UTF-16 code units; MAX_TEXT_BYTES / 4 emojis -> MAX_TEXT_BYTES / 2 units.
    assert_eq!(total_units, MAX_TEXT_BYTES / 2);
}

#[test]
fn keyboard_event_builders_populate_unicode_and_virtual_key_fields() {
    unsafe {
        let source = create_private_event_source();
        let units: Vec<u16> = "café 👋".encode_utf16().collect();
        let ev = build_unicode_event(source, &units, true);
        assert!(!ev.is_null());
        assert_eq!(CGEventGetType(ev), KEY_DOWN);
        assert_eq!(CGEventGetFlags(ev), 0);
        let mut actual = 0usize;
        let mut out = vec![0u16; MAX_UNICODE_UNITS];
        CGEventKeyboardGetUnicodeString(ev, out.len(), &mut actual, out.as_mut_ptr());
        out.truncate(actual);
        assert_eq!(out, units);
        release_cf(ev);

        let key = build_virtual_key_event(source, VK_RETURN, FLAG_COMMAND | FLAG_SHIFT, false);
        assert!(!key.is_null());
        assert_eq!(CGEventGetType(key), KEY_UP);
        assert_eq!(CGEventGetIntegerValueField(key, KEYBOARD_EVENT_KEYCODE), i64::from(VK_RETURN));
        assert_eq!(CGEventGetFlags(key), FLAG_COMMAND | FLAG_SHIFT);
        release_cf(key);
        release_cf(source);
    }
}

#[test]
fn display_bounds_cache_reuses_within_ttl_and_refreshes_on_expiry_or_display_change() {
    let t0 = Instant::now();
    let mut cache = DisplayBoundsCache::new(Duration::from_millis(250));
    let mut calls = 0usize;
    let rect_for = |id: u32| CGRect {
        origin: CGPoint { x: f64::from(id) * 100.0, y: 0.0 },
        size: CGPoint { x: 1920.0, y: 1080.0 },
    };

    let first = cache.get_with(1, t0, |id| {
        calls += 1;
        rect_for(id)
    });
    assert_eq!(first, rect_for(1));
    assert_eq!(calls, 1);

    // Within TTL for the same display: cached, zero fetches.
    let second = cache.get_with(1, t0 + Duration::from_millis(200), |id| {
        calls += 1;
        rect_for(id)
    });
    assert_eq!(second, rect_for(1));
    assert_eq!(calls, 1);

    // Past TTL: refreshes.
    let third = cache.get_with(1, t0 + Duration::from_millis(250), |id| {
        calls += 1;
        rect_for(id)
    });
    assert_eq!(third, rect_for(1));
    assert_eq!(calls, 2);

    // Switching display refreshes immediately even within TTL.
    let fourth = cache.get_with(2, t0 + Duration::from_millis(260), |id| {
        calls += 1;
        rect_for(id)
    });
    assert_eq!(fourth, rect_for(2));
    assert_eq!(calls, 3);

    // Explicit invalidation forces refresh.
    cache.invalidate();
    let fifth = cache.get_with(2, t0 + Duration::from_millis(265), |id| {
        calls += 1;
        rect_for(id)
    });
    assert_eq!(fifth, rect_for(2));
    assert_eq!(calls, 4);
}
