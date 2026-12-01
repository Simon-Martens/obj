//! Single-line UTF-8 text input with character cursor and readline editing keys.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthStr;

/// Single-line editable text state whose cursor is indexed in Unicode scalar values.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Input {
    pub text: String,
    pub cursor: usize,
}

impl Input {
    /// Construct an input pre-filled with `text`, placing the cursor at the end.
    pub fn with_text(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.chars().count();
        Self { text, cursor }
    }

    /// Number of Unicode scalar values in the input.
    pub fn len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Replace all contents and move cursor to the end.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.chars().count();
    }

    /// Clear text and reset cursor to zero.
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    /// Display width (terminal columns) of the prefix before the cursor.
    pub fn cursor_display_width(&self) -> usize {
        let byte = self.byte_at(self.cursor);
        self.text[..byte].width()
    }

    /// Byte offset corresponding to character index `ch_idx`.
    pub fn byte_at(&self, ch_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(ch_idx)
            .map_or(self.text.len(), |(byte, _)| byte)
    }

    /// Replace character range `start..end` with `replacement` and place cursor after it.
    pub fn replace(&mut self, start: usize, end: usize, replacement: &str) {
        assert!(start <= end);
        let (from, to) = (self.byte_at(start), self.byte_at(end));
        self.text.replace_range(from..to, replacement);
        self.cursor = start + replacement.chars().count();
    }

    fn word_start(&self) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut at = self.cursor.min(chars.len());
        while at > 0 && chars[at - 1].is_whitespace() {
            at -= 1;
        }
        while at > 0 && !chars[at - 1].is_whitespace() {
            at -= 1;
        }
        at
    }

    fn word_end(&self) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut at = self.cursor.min(chars.len());
        while at < chars.len() && chars[at].is_whitespace() {
            at += 1;
        }
        while at < chars.len() && !chars[at].is_whitespace() {
            at += 1;
        }
        at
    }

    /// Apply one editing key event.
    /// Returns `Some(true)` if text changed, `Some(false)` if only cursor moved, `None` if unhandled.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<bool> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            // Ctrl+Alt is AltGr on international keyboards; allow printable chars through.
            KeyCode::Char(ch) if !ch.is_control() && (!ctrl || alt) => {
                let ch = if key.modifiers.contains(KeyModifiers::SHIFT) {
                    ch.to_ascii_uppercase()
                } else {
                    ch
                };
                let byte = self.byte_at(self.cursor);
                self.text.insert(byte, ch);
                self.cursor += 1;
                Some(true)
            }
            KeyCode::Char('w') | KeyCode::Backspace
                if ctrl || (alt && key.code == KeyCode::Backspace) =>
            {
                let start = self.word_start();
                let changed = start < self.cursor;
                self.replace(start, self.cursor, "");
                Some(changed)
            }
            KeyCode::Char('u') if ctrl => {
                let changed = self.cursor > 0;
                self.replace(0, self.cursor, "");
                Some(changed)
            }
            KeyCode::Char('k') if ctrl => {
                let len = self.len();
                let changed = self.cursor < len;
                self.replace(self.cursor, len, "");
                Some(changed)
            }
            KeyCode::Char('a') if ctrl => {
                self.cursor = 0;
                Some(false)
            }
            KeyCode::Char('e') if ctrl => {
                self.cursor = self.len();
                Some(false)
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.replace(self.cursor - 1, self.cursor, "");
                Some(true)
            }
            KeyCode::Delete if self.cursor < self.len() => {
                let at = self.cursor;
                self.replace(at, at + 1, "");
                self.cursor = at;
                Some(true)
            }
            KeyCode::Backspace | KeyCode::Delete => Some(false),
            KeyCode::Left if ctrl || alt => {
                self.cursor = self.word_start();
                Some(false)
            }
            KeyCode::Right if ctrl || alt => {
                self.cursor = self.word_end();
                Some(false)
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                Some(false)
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.len());
                Some(false)
            }
            KeyCode::Home => {
                self.cursor = 0;
                Some(false)
            }
            KeyCode::End => {
                self.cursor = self.len();
                Some(false)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
#[path = "input.test.rs"]
mod tests;
