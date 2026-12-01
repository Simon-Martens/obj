use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::*;

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

#[test]
fn input_handles_unicode_cursor_and_readline_edits() {
    let mut input = Input::with_text("Straße über");
    assert_eq!(input.len(), 11);
    assert_eq!(
        input.handle_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL)),
        Some(true)
    );
    assert_eq!(input.text, "Straße ");
    assert_eq!(
        input.handle_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL)),
        Some(false)
    );
    assert_eq!(input.cursor, 0);
    assert_eq!(
        input.handle_key(key(KeyCode::Char('X'), KeyModifiers::NONE)),
        Some(true)
    );
    assert_eq!(input.text, "XStraße ");
    assert_eq!(
        input.handle_key(key(KeyCode::Char('k'), KeyModifiers::CONTROL)),
        Some(true)
    );
    assert_eq!(input.text, "X");
}
