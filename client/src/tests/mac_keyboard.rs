use super::*;

fn find_key(state: &KeyboardState, label: &str) -> KeySpec {
    for row in state.rows() {
        for key in row {
            if state.label(key) == label {
                return *key;
            }
        }
    }
    panic!("key {label:?} not found in layout {:?}", state.layout);
}

#[test]
fn english_typing_shift_once_and_shift_lock_work() {
    let mut kb = KeyboardState::default();
    assert_eq!(kb.press(find_key(&kb, "h")), Some(KeyOutput::Text("h".into())));
    // Tap Shift once -> next letter is uppercase, then Shift clears.
    assert_eq!(kb.press(find_key(&kb, "⇧")), None);
    assert_eq!(kb.modifiers.shift, Sticky::Once);
    assert_eq!(kb.press(find_key(&kb, "I")), Some(KeyOutput::Text("I".into())));
    assert_eq!(kb.modifiers.shift, Sticky::Off);
    assert_eq!(kb.press(find_key(&kb, "i")), Some(KeyOutput::Text("i".into())));
    // Tap Shift twice -> locked until a third tap.
    kb.press(find_key(&kb, "⇧"));
    kb.press(find_key(&kb, "⇧"));
    assert_eq!(kb.modifiers.shift, Sticky::Locked);
    assert_eq!(kb.press(find_key(&kb, "A")), Some(KeyOutput::Text("A".into())));
    assert_eq!(kb.press(find_key(&kb, "B")), Some(KeyOutput::Text("B".into())));
    assert_eq!(kb.modifiers.shift, Sticky::Locked);
    kb.press(find_key(&kb, "⇧"));
    assert_eq!(kb.modifiers.shift, Sticky::Off);
}

#[test]
fn russian_and_accents_type_unicode_text_and_return_to_previous_script() {
    let mut kb = KeyboardState::default();
    assert_eq!(kb.press(find_key(&kb, "RU")), None);
    assert_eq!(kb.layout, LayoutKind::Russian);
    assert_eq!(kb.press(find_key(&kb, "п")), Some(KeyOutput::Text("п".into())));
    assert_eq!(kb.press(find_key(&kb, "ё")), Some(KeyOutput::Text("ё".into())));
    // Switch to symbols/accents and type an accented letter, then return to Russian.
    assert_eq!(kb.press(find_key(&kb, "?123")), None);
    assert_eq!(kb.layout, LayoutKind::Symbols);
    assert_eq!(kb.press(find_key(&kb, "é")), Some(KeyOutput::Text("é".into())));
    assert_eq!(kb.press(find_key(&kb, "АБВ")), None);
    assert_eq!(kb.layout, LayoutKind::Russian);
}

#[test]
fn command_shortcuts_work_from_english_and_russian_layouts() {
    let mut kb = KeyboardState::default();
    // Cmd-L on English
    assert_eq!(kb.press(find_key(&kb, "⌘")), None);
    assert_eq!(
        kb.press(find_key(&kb, "L")),
        Some(KeyOutput::Key { code: KeyCode::L, modifiers: KeyModifiers { command: true, ..Default::default() } })
    );
    assert_eq!(kb.modifiers.to_proto(), KeyModifiers::default());

    // Cmd-Shift-T on Russian: keycaps show physical Latin shortcut letters while Cmd is active
    kb.press(find_key(&kb, "RU"));
    kb.press(find_key(&kb, "⌘"));
    kb.press(find_key(&kb, "⇧"));
    assert_eq!(
        kb.press(find_key(&kb, "T")),
        Some(KeyOutput::Key { code: KeyCode::T, modifiers: KeyModifiers { command: true, shift: true, ..Default::default() } })
    );
    // One-shot modifiers clear and Russian caps return
    assert_eq!(kb.modifiers.to_proto(), KeyModifiers::default());
    assert_eq!(kb.press(find_key(&kb, "е")), Some(KeyOutput::Text("е".into())));
}

#[test]
fn editing_arrows_space_and_hide_work() {
    let mut kb = KeyboardState::default();
    assert_eq!(kb.press(find_key(&kb, "⌫")), Some(KeyOutput::Key { code: KeyCode::Backspace, modifiers: KeyModifiers::default() }));
    assert_eq!(kb.press(find_key(&kb, "Del")), Some(KeyOutput::Key { code: KeyCode::Delete, modifiers: KeyModifiers::default() }));
    assert_eq!(kb.press(find_key(&kb, "⏎")), Some(KeyOutput::Key { code: KeyCode::Return, modifiers: KeyModifiers::default() }));
    assert_eq!(kb.press(find_key(&kb, "Esc")), Some(KeyOutput::Key { code: KeyCode::Escape, modifiers: KeyModifiers::default() }));
    assert_eq!(kb.press(find_key(&kb, "Tab")), Some(KeyOutput::Key { code: KeyCode::Tab, modifiers: KeyModifiers::default() }));
    assert_eq!(kb.press(find_key(&kb, "←")), Some(KeyOutput::Key { code: KeyCode::Left, modifiers: KeyModifiers::default() }));
    assert_eq!(kb.press(find_key(&kb, "↑")), Some(KeyOutput::Key { code: KeyCode::Up, modifiers: KeyModifiers::default() }));
    assert_eq!(kb.press(find_key(&kb, "↓")), Some(KeyOutput::Key { code: KeyCode::Down, modifiers: KeyModifiers::default() }));
    assert_eq!(kb.press(find_key(&kb, "→")), Some(KeyOutput::Key { code: KeyCode::Right, modifiers: KeyModifiers::default() }));
    // Cmd-Space opens Spotlight; Hide clears stuck modifiers
    kb.press(find_key(&kb, "⌘"));
    assert_eq!(
        kb.press(find_key(&kb, "Space")),
        Some(KeyOutput::Key { code: KeyCode::Space, modifiers: KeyModifiers { command: true, ..Default::default() } })
    );
    kb.press(find_key(&kb, "⌘"));
    assert_eq!(kb.press(find_key(&kb, "Hide")), Some(KeyOutput::Hide));
    assert_eq!(kb.modifiers.to_proto(), KeyModifiers::default());
}

#[test]
fn shared_keys_keep_identical_positions_and_weights_across_all_layouts() {
    let layouts = [LayoutKind::English, LayoutKind::Russian, LayoutKind::Symbols].map(|layout| KeyboardState { layout, ..Default::default() }.rows());
    let base = layouts[0];
    for other in &layouts[1..] {
        for row in 0..5 {
            let base_weights: Vec<f32> = base[row].iter().map(|k| k.weight()).collect();
            let other_weights: Vec<f32> = other[row].iter().map(|k| k.weight()).collect();
            assert_eq!(other_weights, base_weights, "row {row} weights changed across layouts");
        }
    }
}
