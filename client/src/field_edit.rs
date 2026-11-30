//! Pure text editing buffer for headset fields driven by `mac_keyboard::KeyOutput`.
//!
//! Shared by the console's `Shown::Edit` field editor and the connect panel's headset address
//! entry so every typed field in the headset uses one keyboard and one editing model.

use crate::mac_keyboard::KeyOutput;
use cranvr_proto::message::KeyCode;

/// What a keyboard press asks the field editor to do after updating the buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldAction {
    /// Key had no effect (for example Backspace at start or a desktop shortcut chord)
    None,
    /// The text or cursor position changed
    Changed,
    /// Return pressed: commit the current text
    Submit,
    /// Escape or Hide pressed: dismiss the editor without committing
    Cancel,
}

/// Editable single-line string with a character-indexed cursor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldBuffer {
    text: String,
    cursor: usize,
}

impl FieldBuffer {
    /// Starts with `initial` and the cursor at its end.
    pub fn new(initial: impl Into<String>) -> Self {
        let text = initial.into();
        let cursor = text.chars().count();
        Self { text, cursor }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Replaces the text and puts the cursor at its end.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.chars().count();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    /// Renders the text with a visible cursor bar at the insertion point.
    pub fn with_cursor(&self) -> String {
        let byte = self.cursor_byte();
        let mut out = String::with_capacity(self.text.len() + 1);
        out.push_str(&self.text[..byte]);
        out.push('|');
        out.push_str(&self.text[byte..]);
        out
    }

    /// Applies one output from `mac_keyboard::KeyboardState::press`.
    pub fn apply(&mut self, output: KeyOutput) -> FieldAction {
        match output {
            KeyOutput::Text(inserted) => {
                if inserted.is_empty() {
                    return FieldAction::None;
                }
                let byte = self.cursor_byte();
                self.text.insert_str(byte, &inserted);
                self.cursor += inserted.chars().count();
                FieldAction::Changed
            }
            KeyOutput::Key { code: KeyCode::Space, .. } => {
                let byte = self.cursor_byte();
                self.text.insert(byte, ' ');
                self.cursor += 1;
                FieldAction::Changed
            }
            KeyOutput::Key { code: KeyCode::Backspace, .. } => {
                if self.cursor == 0 {
                    return FieldAction::None;
                }
                let start = byte_index(&self.text, self.cursor - 1);
                let end = self.cursor_byte();
                self.text.replace_range(start..end, "");
                self.cursor -= 1;
                FieldAction::Changed
            }
            KeyOutput::Key { code: KeyCode::Delete, .. } => {
                let len = self.text.chars().count();
                if self.cursor >= len {
                    return FieldAction::None;
                }
                let start = self.cursor_byte();
                let end = byte_index(&self.text, self.cursor + 1);
                self.text.replace_range(start..end, "");
                FieldAction::Changed
            }
            KeyOutput::Key { code: KeyCode::Left, .. } => {
                if self.cursor == 0 {
                    return FieldAction::None;
                }
                self.cursor -= 1;
                FieldAction::Changed
            }
            KeyOutput::Key { code: KeyCode::Right, .. } => {
                if self.cursor >= self.text.chars().count() {
                    return FieldAction::None;
                }
                self.cursor += 1;
                FieldAction::Changed
            }
            KeyOutput::Key { code: KeyCode::Return, .. } => FieldAction::Submit,
            KeyOutput::Key { code: KeyCode::Escape, .. } | KeyOutput::Hide => FieldAction::Cancel,
            KeyOutput::Key { .. } => FieldAction::None,
        }
    }

    fn cursor_byte(&self) -> usize {
        byte_index(&self.text, self.cursor)
    }
}

fn byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices().nth(char_index).map_or(text.len(), |(index, _)| index)
}

#[cfg(test)]
#[path = "tests/field_edit.rs"]
mod tests;
