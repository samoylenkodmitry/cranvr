use super::*;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventGetType(event: *mut c_void) -> u32;
    fn CGEventGetFlags(event: *mut c_void) -> u64;
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    fn CGEventKeyboardGetUnicodeString(event: *mut c_void, max_len: usize, actual_len: *mut usize, buffer: *mut u16);
}

const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const KEYBOARD_EVENT_KEYCODE: u32 = 9;

fn read_unicode(units: &[u16], down: bool) -> (u32, u64, Vec<u16>) {
    unsafe {
        let source = CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE);
        let event = build_unicode_event(source, units, down);
        assert!(!event.is_null());
        let kind = CGEventGetType(event);
        let flags = CGEventGetFlags(event);
        let mut actual = 0usize;
        let mut buf = vec![0u16; MAX_UNICODE_UNITS + 4];
        CGEventKeyboardGetUnicodeString(event, buf.len(), &mut actual, buf.as_mut_ptr());
        buf.truncate(actual);
        CFRelease(event);
        if !source.is_null() {
            CFRelease(source);
        }
        (kind, flags, buf)
    }
}

fn read_key(code: KeyCode, modifiers: KeyModifiers, down: bool) -> (u32, i64, u64) {
    unsafe {
        let source = CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE);
        let event = build_key_event(source, code, modifiers, down);
        assert!(!event.is_null());
        let kind = CGEventGetType(event);
        let keycode = CGEventGetIntegerValueField(event, KEYBOARD_EVENT_KEYCODE);
        let flags = CGEventGetFlags(event);
        CFRelease(event);
        if !source.is_null() {
            CFRelease(source);
        }
        (kind, keycode, flags)
    }
}

#[test]
fn unicode_events_carry_latin_cyrillic_accents_and_surrogate_pairs_with_clean_flags() {
    for sample in ["hello", "привет", "café naïve ß", "👋"] {
        let units: Vec<u16> = sample.encode_utf16().collect();
        let (down_kind, down_flags, down_units) = read_unicode(&units, true);
        let (up_kind, up_flags, up_units) = read_unicode(&units, false);
        assert_eq!((down_kind, down_flags, down_units), (KEY_DOWN, 0, units.clone()), "{sample}");
        assert_eq!((up_kind, up_flags, up_units), (KEY_UP, 0, units), "{sample}");
    }
}

#[test]
fn long_text_splits_into_twenty_unit_chunks_without_splitting_surrogate_pairs() {
    // 19 BMP characters followed by a 2-unit surrogate pair: must split at 19 + 2, not 20 + 1.
    let text = format!("{}😀tail", "a".repeat(19));
    let planned = plan_text(&text);
    assert_eq!(planned.len(), 2);
    let Planned::Unicode(first) = &planned[0] else { panic!("expected unicode chunk") };
    let Planned::Unicode(second) = &planned[1] else { panic!("expected unicode chunk") };
    assert_eq!(first.len(), 19);
    assert!(second.len() <= MAX_UNICODE_UNITS);
    assert_eq!(String::from_utf16(first).unwrap(), "a".repeat(19));
    assert_eq!(String::from_utf16(second).unwrap(), "😀tail");
}

#[test]
fn newlines_and_tabs_in_text_plan_as_return_and_tab_keys() {
    let planned = plan_text("hi\r\nпривет\t!");
    assert_eq!(
        planned,
        vec![
            Planned::Unicode("hi".encode_utf16().collect()),
            Planned::Key { code: KeyCode::Return, modifiers: KeyModifiers::default() },
            Planned::Unicode("привет".encode_utf16().collect()),
            Planned::Key { code: KeyCode::Tab, modifiers: KeyModifiers::default() },
            Planned::Unicode("!".encode_utf16().collect()),
        ]
    );
}

#[test]
fn key_events_carry_macos_virtual_keycodes_and_modifier_flags() {
    let cmd = KeyModifiers { command: true, ..Default::default() };
    let cmd_shift = KeyModifiers { command: true, shift: true, ..Default::default() };
    let ctrl_opt = KeyModifiers { control: true, option: true, ..Default::default() };

    assert_eq!(read_key(KeyCode::L, cmd, true), (KEY_DOWN, 0x25, FLAG_COMMAND));
    assert_eq!(read_key(KeyCode::L, cmd, false), (KEY_UP, 0x25, FLAG_COMMAND));
    assert_eq!(read_key(KeyCode::T, cmd_shift, true), (KEY_DOWN, 0x11, FLAG_COMMAND | FLAG_SHIFT));
    assert_eq!(read_key(KeyCode::Backspace, KeyModifiers::default(), true), (KEY_DOWN, 0x33, 0));
    assert_eq!(read_key(KeyCode::Delete, KeyModifiers::default(), true), (KEY_DOWN, 0x75, 0));
    assert_eq!(read_key(KeyCode::Return, KeyModifiers::default(), true), (KEY_DOWN, 0x24, 0));
    assert_eq!(read_key(KeyCode::Escape, KeyModifiers::default(), true), (KEY_DOWN, 0x35, 0));
    assert_eq!(read_key(KeyCode::Left, ctrl_opt, true), (KEY_DOWN, 0x7B, FLAG_CONTROL | FLAG_OPTION));
    assert_eq!(read_key(KeyCode::Right, KeyModifiers::default(), true), (KEY_DOWN, 0x7C, 0));
    assert_eq!(read_key(KeyCode::Down, KeyModifiers::default(), true), (KEY_DOWN, 0x7D, 0));
    assert_eq!(read_key(KeyCode::Up, KeyModifiers::default(), true), (KEY_DOWN, 0x7E, 0));
}
