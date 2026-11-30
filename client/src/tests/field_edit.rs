use super::*;
use crate::mac_keyboard::{plan_typing, KeyboardState};
use cranvr_proto::message::KeyModifiers;

#[test]
fn typing_a_windows_path_with_backslash_and_space_through_mac_keyboard() {
    let target = r"C:\Games\My Mod";
    let steps = plan_typing(target).expect("every character has a key on the keyboard");
    let mut keyboard = KeyboardState::default();
    let mut buffer = FieldBuffer::default();
    for (row, col) in steps {
        let spec = keyboard.rows()[row][col];
        if let Some(output) = keyboard.press(spec) {
            assert_eq!(buffer.apply(output), FieldAction::Changed);
        }
    }
    assert_eq!(buffer.text(), target);
    assert_eq!(buffer.with_cursor(), format!("{target}|"));
}

#[test]
fn cursor_movement_deletion_and_unicode_edits_stay_char_aligned() {
    let mut buffer = FieldBuffer::new("aбв");
    assert_eq!(buffer.with_cursor(), "aбв|");
    assert_eq!(buffer.apply(KeyOutput::Key { code: KeyCode::Left, modifiers: KeyModifiers::default() }), FieldAction::Changed);
    assert_eq!(buffer.with_cursor(), "aб|в");
    assert_eq!(buffer.apply(KeyOutput::Text("!".into())), FieldAction::Changed);
    assert_eq!(buffer.with_cursor(), "aб!|в");
    assert_eq!(buffer.apply(KeyOutput::Key { code: KeyCode::Backspace, modifiers: KeyModifiers::default() }), FieldAction::Changed);
    assert_eq!(buffer.with_cursor(), "aб|в");
    assert_eq!(buffer.apply(KeyOutput::Key { code: KeyCode::Delete, modifiers: KeyModifiers::default() }), FieldAction::Changed);
    assert_eq!(buffer.with_cursor(), "aб|");
    assert_eq!(buffer.apply(KeyOutput::Key { code: KeyCode::Delete, modifiers: KeyModifiers::default() }), FieldAction::None);
    assert_eq!(buffer.apply(KeyOutput::Key { code: KeyCode::Space, modifiers: KeyModifiers::default() }), FieldAction::Changed);
    assert_eq!(buffer.text(), "aб ");
    buffer.clear();
    assert_eq!(buffer.text(), "");
    assert_eq!(buffer.with_cursor(), "|");
    assert_eq!(buffer.apply(KeyOutput::Key { code: KeyCode::Backspace, modifiers: KeyModifiers::default() }), FieldAction::None);
}

#[test]
fn return_submits_and_escape_or_hide_cancels_while_shortcuts_are_ignored() {
    let mut buffer = FieldBuffer::new("winhttp=n,b");
    assert_eq!(buffer.apply(KeyOutput::Key { code: KeyCode::Return, modifiers: KeyModifiers::default() }), FieldAction::Submit);
    assert_eq!(buffer.apply(KeyOutput::Key { code: KeyCode::Escape, modifiers: KeyModifiers::default() }), FieldAction::Cancel);
    assert_eq!(buffer.apply(KeyOutput::Hide), FieldAction::Cancel);
    assert_eq!(
        buffer.apply(KeyOutput::Key { code: KeyCode::L, modifiers: KeyModifiers { command: true, ..Default::default() } }),
        FieldAction::None
    );
    assert_eq!(buffer.text(), "winhttp=n,b");
}
