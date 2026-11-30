//! Layouts, sticky modifiers and key resolution for the headset's Mac keyboard panel.
//!
//! Plain typing sends Unicode text (`KeyOutput::Text`), so Latin, Cyrillic, accents and symbols
//! arrive as shown on the key regardless of the Mac's active input source. When Command, Control
//! or Option is active, or on an editing/navigation key, the keyboard sends a physical US ANSI
//! `KeyCode` with `KeyModifiers` (`KeyOutput::Key`), so shortcuts such as Cmd-L, Cmd-T, Cmd-C and
//! Cmd-V work from every layout.

use cranvr_proto::message::{KeyCode, KeyModifiers};

/// Which key layout the keyboard panel shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayoutKind {
    #[default]
    English,
    Russian,
    Symbols,
}

/// Sticky state of a modifier key: off, active for the next key press, or locked until tapped again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sticky {
    #[default]
    Off,
    Once,
    Locked,
}

impl Sticky {
    pub const fn is_active(self) -> bool {
        !matches!(self, Sticky::Off)
    }

    pub const fn tap(self) -> Self {
        match self {
            Sticky::Off => Sticky::Once,
            Sticky::Once => Sticky::Locked,
            Sticky::Locked => Sticky::Off,
        }
    }

    pub const fn consume(self) -> Self {
        match self {
            Sticky::Once => Sticky::Off,
            other => other,
        }
    }
}

/// One of the four Mac modifier keys on the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModifierKind {
    Shift,
    Control,
    Option,
    Command,
}

/// Sticky state of all four Mac modifiers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModifiersState {
    pub shift: Sticky,
    pub control: Sticky,
    pub option: Sticky,
    pub command: Sticky,
}

impl ModifiersState {
    pub const fn get(self, kind: ModifierKind) -> Sticky {
        match kind {
            ModifierKind::Shift => self.shift,
            ModifierKind::Control => self.control,
            ModifierKind::Option => self.option,
            ModifierKind::Command => self.command,
        }
    }

    pub fn tap(&mut self, kind: ModifierKind) {
        let slot = match kind {
            ModifierKind::Shift => &mut self.shift,
            ModifierKind::Control => &mut self.control,
            ModifierKind::Option => &mut self.option,
            ModifierKind::Command => &mut self.command,
        };
        *slot = slot.tap();
    }

    pub const fn to_proto(self) -> KeyModifiers {
        KeyModifiers {
            shift: self.shift.is_active(),
            control: self.control.is_active(),
            option: self.option.is_active(),
            command: self.command.is_active(),
        }
    }

    pub const fn any_shortcut(self) -> bool {
        self.control.is_active() || self.option.is_active() || self.command.is_active()
    }

    pub fn consume_once(&mut self) {
        self.shift = self.shift.consume();
        self.control = self.control.consume();
        self.option = self.option.consume();
        self.command = self.command.consume();
    }
}

/// Visual emphasis of a key face.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyRole {
    Normal,
    Primary,
}

/// One key on a row of the keyboard panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum KeySpec {
    /// Types `normal` (or `shifted` with Shift), or sends `code` when Cmd/Ctrl/Opt is active.
    Char { normal: &'static str, shifted: &'static str, code: Option<KeyCode>, weight: f32 },
    /// Always sends a physical keycode with active modifiers (Esc, Tab, Bksp, Del, Return, Space, arrows).
    Special { label: &'static str, code: KeyCode, weight: f32, role: KeyRole },
    /// Toggles a sticky modifier (Off -> Once -> Locked -> Off).
    Modifier { label: &'static str, kind: ModifierKind, weight: f32 },
    /// Switches between English and Russian letter layouts.
    ToggleScript { weight: f32 },
    /// Switches between the current letter layout and symbols/accents.
    ToggleSymbols { weight: f32 },
    /// Hides the keyboard panel.
    Hide { weight: f32 },
}

impl KeySpec {
    pub const fn weight(self) -> f32 {
        match self {
            KeySpec::Char { weight, .. }
            | KeySpec::Special { weight, .. }
            | KeySpec::Modifier { weight, .. }
            | KeySpec::ToggleScript { weight }
            | KeySpec::ToggleSymbols { weight }
            | KeySpec::Hide { weight } => weight,
        }
    }
}

/// What pressing a key sends to the Mac or does in the panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyOutput {
    Text(String),
    Key { code: KeyCode, modifiers: KeyModifiers },
    Hide,
}

/// Live state of the headset's Mac keyboard panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyboardState {
    pub layout: LayoutKind,
    /// Last active letter script (`English` or `Russian`), restored when leaving `Symbols`.
    pub script: LayoutKind,
    pub modifiers: ModifiersState,
}

impl Default for KeyboardState {
    fn default() -> Self {
        Self { layout: LayoutKind::English, script: LayoutKind::English, modifiers: ModifiersState::default() }
    }
}

impl KeyboardState {
    /// The five rows of keys for the active layout.
    pub fn rows(&self) -> [&'static [KeySpec]; 5] {
        match self.layout {
            LayoutKind::English => [&NUMBERS_ROW, &EN_ROW_1, &EN_ROW_2, &EN_ROW_3, &BOTTOM_ROW],
            LayoutKind::Russian => [&NUMBERS_ROW, &RU_ROW_1, &RU_ROW_2, &RU_ROW_3, &BOTTOM_ROW],
            LayoutKind::Symbols => [&ACCENTS_ROW, &SYM_ROW_1, &SYM_ROW_2, &SYM_ROW_3, &BOTTOM_ROW],
        }
    }

    /// The label shown on the face of `spec` in the current shift/shortcut/layout state.
    pub fn label(&self, spec: &KeySpec) -> &'static str {
        match spec {
            KeySpec::Char { normal, shifted, code, .. } => {
                if self.modifiers.any_shortcut() {
                    if let Some(short) = code.and_then(shortcut_label) {
                        return short;
                    }
                }
                if self.modifiers.shift.is_active() {
                    shifted
                } else {
                    normal
                }
            }
            KeySpec::Special { label, .. } | KeySpec::Modifier { label, .. } => label,
            KeySpec::ToggleScript { .. } => {
                if self.layout == LayoutKind::Russian {
                    "EN"
                } else {
                    "RU"
                }
            }
            KeySpec::ToggleSymbols { .. } => {
                if self.layout == LayoutKind::Symbols {
                    if self.script == LayoutKind::Russian {
                        "АБВ"
                    } else {
                        "ABC"
                    }
                } else {
                    "?123"
                }
            }
            KeySpec::Hide { .. } => "Hide",
        }
    }

    /// Processes a press on `spec`, updating sticky modifiers or layout and returning any output.
    pub fn press(&mut self, spec: KeySpec) -> Option<KeyOutput> {
        match spec {
            KeySpec::Modifier { kind, .. } => {
                self.modifiers.tap(kind);
                None
            }
            KeySpec::ToggleScript { .. } => {
                self.script = if self.script == LayoutKind::Russian { LayoutKind::English } else { LayoutKind::Russian };
                self.layout = self.script;
                None
            }
            KeySpec::ToggleSymbols { .. } => {
                self.layout = if self.layout == LayoutKind::Symbols { self.script } else { LayoutKind::Symbols };
                None
            }
            KeySpec::Hide { .. } => {
                self.modifiers = ModifiersState::default();
                Some(KeyOutput::Hide)
            }
            KeySpec::Special { code, .. } => {
                let modifiers = self.modifiers.to_proto();
                self.modifiers.consume_once();
                Some(KeyOutput::Key { code, modifiers })
            }
            KeySpec::Char { normal, shifted, code, .. } => {
                if self.modifiers.any_shortcut() {
                    if let Some(code) = code {
                        let modifiers = self.modifiers.to_proto();
                        self.modifiers.consume_once();
                        return Some(KeyOutput::Key { code, modifiers });
                    }
                }
                let text = if self.modifiers.shift.is_active() { shifted } else { normal };
                self.modifiers.consume_once();
                Some(KeyOutput::Text(text.to_string()))
            }
        }
    }
}

/// Finds a special key (such as Return, Space or Backspace) on `rows`.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
pub fn find_special(rows: [&[KeySpec]; 5], target: KeyCode) -> Option<(usize, usize)> {
    rows.iter().enumerate().find_map(|(r, row)| {
        row.iter()
            .position(|spec| matches!(spec, KeySpec::Special { code, .. } if *code == target))
            .map(|c| (r, c))
    })
}

/// Plans the `(row, col)` key taps from a fresh `KeyboardState` to type every character of `text`.
#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
pub fn plan_typing(text: &str) -> Option<Vec<(usize, usize)>> {
    let mut state = KeyboardState::default();
    let mut steps = Vec::new();
    let mut buf = [0u8; 4];
    for ch in text.chars() {
        let want = ch.encode_utf8(&mut buf);
        if ch == ' ' {
            let pos = find_special(state.rows(), KeyCode::Space)?;
            state.press(state.rows()[pos.0][pos.1]);
            steps.push(pos);
            continue;
        }
        if !tap_char(&mut state, want, &mut steps) {
            let toggle = find_toggle_symbols(state.rows())?;
            state.press(state.rows()[toggle.0][toggle.1]);
            steps.push(toggle);
            if !tap_char(&mut state, want, &mut steps) {
                return None;
            }
            let back = find_toggle_symbols(state.rows())?;
            state.press(state.rows()[back.0][back.1]);
            steps.push(back);
        }
    }
    Some(steps)
}

#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
fn tap_char(state: &mut KeyboardState, want: &str, steps: &mut Vec<(usize, usize)>) -> bool {
    let rows = state.rows();
    if let Some((r, c)) = rows.iter().enumerate().find_map(|(r, row)| {
        row.iter().position(|spec| matches!(spec, KeySpec::Char { normal, .. } if *normal == want)).map(|c| (r, c))
    }) {
        state.press(rows[r][c]);
        steps.push((r, c));
        return true;
    }
    if let Some((r, c)) = rows.iter().enumerate().find_map(|(r, row)| {
        row.iter().position(|spec| matches!(spec, KeySpec::Char { shifted, .. } if *shifted == want)).map(|c| (r, c))
    }) {
        let Some((sr, sc)) = rows.iter().enumerate().find_map(|(sr, row)| {
            row.iter()
                .position(|spec| matches!(spec, KeySpec::Modifier { kind: ModifierKind::Shift, .. }))
                .map(|sc| (sr, sc))
        }) else {
            return false;
        };
        state.press(rows[sr][sc]);
        steps.push((sr, sc));
        state.press(rows[r][c]);
        steps.push((r, c));
        return true;
    }
    false
}

#[cfg(any(test, all(feature = "scripted-hand", target_os = "android")))]
fn find_toggle_symbols(rows: [&[KeySpec]; 5]) -> Option<(usize, usize)> {
    rows.iter().enumerate().find_map(|(r, row)| {
        row.iter().position(|spec| matches!(spec, KeySpec::ToggleSymbols { .. })).map(|c| (r, c))
    })
}

/// Latin shortcut cap shown while Cmd, Ctrl or Opt is active, so shortcuts are readable on any script.
fn shortcut_label(code: KeyCode) -> Option<&'static str> {
    Some(match code {
        KeyCode::A => "A",
        KeyCode::B => "B",
        KeyCode::C => "C",
        KeyCode::D => "D",
        KeyCode::E => "E",
        KeyCode::F => "F",
        KeyCode::G => "G",
        KeyCode::H => "H",
        KeyCode::I => "I",
        KeyCode::J => "J",
        KeyCode::K => "K",
        KeyCode::L => "L",
        KeyCode::M => "M",
        KeyCode::N => "N",
        KeyCode::O => "O",
        KeyCode::P => "P",
        KeyCode::Q => "Q",
        KeyCode::R => "R",
        KeyCode::S => "S",
        KeyCode::T => "T",
        KeyCode::U => "U",
        KeyCode::V => "V",
        KeyCode::W => "W",
        KeyCode::X => "X",
        KeyCode::Y => "Y",
        KeyCode::Z => "Z",
        KeyCode::Digit0 => "0",
        KeyCode::Digit1 => "1",
        KeyCode::Digit2 => "2",
        KeyCode::Digit3 => "3",
        KeyCode::Digit4 => "4",
        KeyCode::Digit5 => "5",
        KeyCode::Digit6 => "6",
        KeyCode::Digit7 => "7",
        KeyCode::Digit8 => "8",
        KeyCode::Digit9 => "9",
        KeyCode::Minus => "-",
        KeyCode::Equal => "=",
        KeyCode::LeftBracket => "[",
        KeyCode::RightBracket => "]",
        KeyCode::Backslash => "\\",
        KeyCode::Semicolon => ";",
        KeyCode::Quote => "'",
        KeyCode::Grave => "`",
        KeyCode::Comma => ",",
        KeyCode::Period => ".",
        KeyCode::Slash => "/",
        _ => return None,
    })
}

const fn ch(normal: &'static str, shifted: &'static str, code: KeyCode) -> KeySpec {
    KeySpec::Char { normal, shifted, code: Some(code), weight: 1.0 }
}

const fn sym(normal: &'static str, shifted: &'static str) -> KeySpec {
    KeySpec::Char { normal, shifted, code: None, weight: 1.0 }
}

const fn special(label: &'static str, code: KeyCode, weight: f32, role: KeyRole) -> KeySpec {
    KeySpec::Special { label, code, weight, role }
}

const fn modifier(label: &'static str, kind: ModifierKind, weight: f32) -> KeySpec {
    KeySpec::Modifier { label, kind, weight }
}

const NUMBERS_ROW: [KeySpec; 14] = [
    special("Esc", KeyCode::Escape, 1.2, KeyRole::Normal),
    ch("1", "!", KeyCode::Digit1),
    ch("2", "@", KeyCode::Digit2),
    ch("3", "#", KeyCode::Digit3),
    ch("4", "$", KeyCode::Digit4),
    ch("5", "%", KeyCode::Digit5),
    ch("6", "^", KeyCode::Digit6),
    ch("7", "&", KeyCode::Digit7),
    ch("8", "*", KeyCode::Digit8),
    ch("9", "(", KeyCode::Digit9),
    ch("0", ")", KeyCode::Digit0),
    ch("-", "_", KeyCode::Minus),
    ch("=", "+", KeyCode::Equal),
    special("⌫", KeyCode::Backspace, 1.6, KeyRole::Normal),
];

const EN_ROW_1: [KeySpec; 14] = [
    special("Tab", KeyCode::Tab, 1.3, KeyRole::Normal),
    ch("q", "Q", KeyCode::Q),
    ch("w", "W", KeyCode::W),
    ch("e", "E", KeyCode::E),
    ch("r", "R", KeyCode::R),
    ch("t", "T", KeyCode::T),
    ch("y", "Y", KeyCode::Y),
    ch("u", "U", KeyCode::U),
    ch("i", "I", KeyCode::I),
    ch("o", "O", KeyCode::O),
    ch("p", "P", KeyCode::P),
    ch("[", "{", KeyCode::LeftBracket),
    ch("]", "}", KeyCode::RightBracket),
    KeySpec::Char { normal: "\\", shifted: "|", code: Some(KeyCode::Backslash), weight: 1.2 },
];

const EN_ROW_2: [KeySpec; 13] = [
    modifier("⇧", ModifierKind::Shift, 1.6),
    ch("a", "A", KeyCode::A),
    ch("s", "S", KeyCode::S),
    ch("d", "D", KeyCode::D),
    ch("f", "F", KeyCode::F),
    ch("g", "G", KeyCode::G),
    ch("h", "H", KeyCode::H),
    ch("j", "J", KeyCode::J),
    ch("k", "K", KeyCode::K),
    ch("l", "L", KeyCode::L),
    ch(";", ":", KeyCode::Semicolon),
    ch("'", "\"", KeyCode::Quote),
    special("⏎", KeyCode::Return, 1.9, KeyRole::Primary),
];

const EN_ROW_3: [KeySpec; 14] = [
    KeySpec::ToggleScript { weight: 1.4 },
    ch("z", "Z", KeyCode::Z),
    ch("x", "X", KeyCode::X),
    ch("c", "C", KeyCode::C),
    ch("v", "V", KeyCode::V),
    ch("b", "B", KeyCode::B),
    ch("n", "N", KeyCode::N),
    ch("m", "M", KeyCode::M),
    ch(",", "<", KeyCode::Comma),
    ch(".", ">", KeyCode::Period),
    ch("/", "?", KeyCode::Slash),
    special("Del", KeyCode::Delete, 1.2, KeyRole::Normal),
    special("↑", KeyCode::Up, 1.0, KeyRole::Normal),
    KeySpec::Hide { weight: 1.3 },
];

const RU_ROW_1: [KeySpec; 14] = [
    special("Tab", KeyCode::Tab, 1.3, KeyRole::Normal),
    ch("й", "Й", KeyCode::Q),
    ch("ц", "Ц", KeyCode::W),
    ch("у", "У", KeyCode::E),
    ch("к", "К", KeyCode::R),
    ch("е", "Е", KeyCode::T),
    ch("н", "Н", KeyCode::Y),
    ch("г", "Г", KeyCode::U),
    ch("ш", "Ш", KeyCode::I),
    ch("щ", "Щ", KeyCode::O),
    ch("з", "З", KeyCode::P),
    ch("х", "Х", KeyCode::LeftBracket),
    ch("ъ", "Ъ", KeyCode::RightBracket),
    KeySpec::Char { normal: "ё", shifted: "Ё", code: Some(KeyCode::Grave), weight: 1.2 },
];

const RU_ROW_2: [KeySpec; 13] = [
    modifier("⇧", ModifierKind::Shift, 1.6),
    ch("ф", "Ф", KeyCode::A),
    ch("ы", "Ы", KeyCode::S),
    ch("в", "В", KeyCode::D),
    ch("а", "А", KeyCode::F),
    ch("п", "П", KeyCode::G),
    ch("р", "Р", KeyCode::H),
    ch("о", "О", KeyCode::J),
    ch("л", "Л", KeyCode::K),
    ch("д", "Д", KeyCode::L),
    ch("ж", "Ж", KeyCode::Semicolon),
    ch("э", "Э", KeyCode::Quote),
    special("⏎", KeyCode::Return, 1.9, KeyRole::Primary),
];

const RU_ROW_3: [KeySpec; 14] = [
    KeySpec::ToggleScript { weight: 1.4 },
    ch("я", "Я", KeyCode::Z),
    ch("ч", "Ч", KeyCode::X),
    ch("с", "С", KeyCode::C),
    ch("м", "М", KeyCode::V),
    ch("и", "И", KeyCode::B),
    ch("т", "Т", KeyCode::N),
    ch("ь", "Ь", KeyCode::M),
    ch("б", "Б", KeyCode::Comma),
    ch("ю", "Ю", KeyCode::Period),
    ch(".", ",", KeyCode::Slash),
    special("Del", KeyCode::Delete, 1.2, KeyRole::Normal),
    special("↑", KeyCode::Up, 1.0, KeyRole::Normal),
    KeySpec::Hide { weight: 1.3 },
];

const ACCENTS_ROW: [KeySpec; 14] = [
    special("Esc", KeyCode::Escape, 1.2, KeyRole::Normal),
    sym("é", "É"),
    sym("è", "È"),
    sym("ê", "Ê"),
    sym("à", "À"),
    sym("ä", "Ä"),
    sym("ö", "Ö"),
    sym("ü", "Ü"),
    sym("ß", "ẞ"),
    sym("ñ", "Ñ"),
    sym("ç", "Ç"),
    sym("ё", "Ё"),
    sym("€", "$"),
    special("⌫", KeyCode::Backspace, 1.6, KeyRole::Normal),
];

const SYM_ROW_1: [KeySpec; 14] = [
    special("Tab", KeyCode::Tab, 1.3, KeyRole::Normal),
    sym("!", "!"),
    sym("@", "@"),
    sym("#", "#"),
    sym("$", "$"),
    sym("%", "%"),
    sym("^", "^"),
    sym("&", "&"),
    sym("*", "*"),
    sym("(", "("),
    sym(")", ")"),
    sym("_", "_"),
    sym("+", "+"),
    KeySpec::Char { normal: "~", shifted: "~", code: None, weight: 1.2 },
];

const SYM_ROW_2: [KeySpec; 13] = [
    modifier("⇧", ModifierKind::Shift, 1.6),
    sym("`", "~"),
    sym("[", "["),
    sym("]", "]"),
    sym("{", "{"),
    sym("}", "}"),
    sym("|", "|"),
    sym("\\", "\\"),
    sym(";", ";"),
    sym(":", ":"),
    sym("'", "'"),
    sym("\"", "\""),
    special("⏎", KeyCode::Return, 1.9, KeyRole::Primary),
];

const SYM_ROW_3: [KeySpec; 14] = [
    KeySpec::ToggleScript { weight: 1.4 },
    sym("<", "<"),
    sym(">", ">"),
    sym("/", "/"),
    sym("?", "?"),
    sym("-", "-"),
    sym("=", "="),
    sym(",", ","),
    sym(".", "."),
    sym("«", "»"),
    sym("—", "–"),
    special("Del", KeyCode::Delete, 1.2, KeyRole::Normal),
    special("↑", KeyCode::Up, 1.0, KeyRole::Normal),
    KeySpec::Hide { weight: 1.3 },
];

const BOTTOM_ROW: [KeySpec; 9] = [
    KeySpec::ToggleSymbols { weight: 1.5 },
    modifier("⌃", ModifierKind::Control, 1.2),
    modifier("⌥", ModifierKind::Option, 1.2),
    modifier("⌘", ModifierKind::Command, 1.4),
    special("Space", KeyCode::Space, 4.6, KeyRole::Normal),
    modifier("⌘", ModifierKind::Command, 1.3),
    special("←", KeyCode::Left, 1.0, KeyRole::Normal),
    special("↓", KeyCode::Down, 1.0, KeyRole::Normal),
    special("→", KeyCode::Right, 1.0, KeyRole::Normal),
];

#[cfg(test)]
#[path = "tests/mac_keyboard.rs"]
mod tests;
