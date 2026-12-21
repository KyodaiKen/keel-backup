//! The hand-rolled single-line text input primitive (TUI rework 2026-12-21).
//!
//! ratatui 0.29 has no input widget and keel adds no deps — every prompt in
//! the old TUI hand-rolled the SAME chars/cursor buffer (name prompt, field
//! editor, restore prompt, excludes/candidate builders): insert, backspace,
//! delete, arrows, home/end, and the windowed block-cursor rendering. This
//! module is that logic ONCE. Every prompt owns a [`LineEditor`] and routes
//! its keys through [`LineEditor::key`]; the submit/cancel decisions stay
//! with the owning layer (house pattern: every overlay owns its key block).
//!
//! Rendering: [`LineEditor::spans`] produces the windowed buffer with an
//! inverted block at the cursor — long buffers window so the cursor stays
//! visible (the old MAXW idiom).

use crossterm::event::KeyCode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

/// A single-line text buffer + cursor. Plain `Vec<char>` (the house
/// representation — every prompt stores/validates chars the same way).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LineEditor {
    pub(crate) chars: Vec<char>,
    pub(crate) cursor: usize,
}

impl LineEditor {
    /// Empty editor.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Editor seeded with `s`, cursor at the end (prefill idiom).
    pub(crate) fn seeded(s: &str) -> Self {
        let chars: Vec<char> = s.chars().collect();
        let cursor = chars.len();
        LineEditor { chars, cursor }
    }

    /// The buffer as a String (owned snapshot for submit handlers).
    pub(crate) fn text(&self) -> String {
        self.chars.iter().collect()
    }

    /// Insert a typed char at the cursor.
    pub(crate) fn insert(&mut self, c: char) {
        self.chars.insert(self.cursor.min(self.chars.len()), c);
        self.cursor += 1;
    }

    /// Backspace: delete the char BEFORE the cursor.
    pub(crate) fn backspace(&mut self) {
        if self.cursor > 0 {
            self.chars.remove(self.cursor - 1);
            self.cursor -= 1;
        }
    }

    /// Delete: remove the char AT the cursor.
    pub(crate) fn delete(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    pub(crate) fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub(crate) fn move_right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.chars.len());
    }

    pub(crate) fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub(crate) fn move_end(&mut self) {
        self.cursor = self.chars.len();
    }

    /// Route one keypress through the editing primitives. Returns true when
    /// the key was consumed as an editing action (the owning layer still
    /// handles Enter/Esc/submit itself — those are layer decisions).
    pub(crate) fn key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Backspace => {
                self.backspace();
                true
            }
            KeyCode::Delete => {
                self.delete();
                true
            }
            KeyCode::Left => {
                self.move_left();
                true
            }
            KeyCode::Right => {
                self.move_right();
                true
            }
            KeyCode::Home => {
                self.move_home();
                true
            }
            KeyCode::End => {
                self.move_end();
                true
            }
            KeyCode::Char(c) => {
                self.insert(c);
                true
            }
            _ => false,
        }
    }

    /// The windowed buffer as styled spans: white text, INVERTED block at
    /// the cursor. `maxw` = the most chars shown at once — the window slides
    /// so the cursor stays inside (the old MAXW idiom, per prompt).
    pub(crate) fn spans(&self, maxw: usize) -> Vec<Span<'static>> {
        let cut = self.cursor.min(self.chars.len());
        let start = cut.saturating_sub(maxw.saturating_sub(1));
        let end = (start + maxw).min(self.chars.len());
        let before: String = self.chars[start..cut].iter().collect();
        let block = self.chars.get(cut).copied().unwrap_or(' ');
        let after: String = self.chars[cut..end].iter().skip(1).collect();
        vec![
            Span::styled(format!("  {before}"), Style::default().fg(Color::White)),
            Span::styled(
                block.to_string(),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(after, Style::default().fg(Color::White)),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The editing primitives behave like the hand-rolled originals:
    /// insert at cursor, backspace before, delete at, arrows clamped.
    #[test]
    fn editing_primitives() {
        let mut e = LineEditor::seeded("ac");
        e.cursor = 1;
        e.insert('b');
        assert_eq!(e.text(), "abc");
        assert_eq!(e.cursor, 2);
        e.backspace();
        assert_eq!(e.text(), "ac");
        assert_eq!(e.cursor, 1);
        e.insert('b');
        assert_eq!(e.text(), "abc");
        // Delete removes AT the cursor (here: the 'c' after the inserted 'b').
        e.delete();
        assert_eq!(e.text(), "ab");
        // Arrows clamp at both ends.
        e.move_home();
        assert_eq!(e.cursor, 0);
        e.move_left();
        assert_eq!(e.cursor, 0, "left at 0 stays");
        e.move_end();
        assert_eq!(e.cursor, 2);
        e.move_right();
        assert_eq!(e.cursor, 2, "right at end stays");
        // Backspace at 0 is a no-op.
        e.move_home();
        e.backspace();
        assert_eq!(e.text(), "ab");
    }

    /// The key router consumes exactly the editing keys (Enter/Esc belong
    /// to the owning layer).
    #[test]
    fn key_router_consumes_editing_keys_only() {
        let mut e = LineEditor::new();
        assert!(e.key(KeyCode::Char('x')));
        assert!(e.key(KeyCode::Backspace));
        assert!(e.key(KeyCode::Delete));
        assert!(e.key(KeyCode::Left));
        assert!(e.key(KeyCode::Right));
        assert!(e.key(KeyCode::Home));
        assert!(e.key(KeyCode::End));
        assert!(!e.key(KeyCode::Enter), "Enter is the layer's submit");
        assert!(!e.key(KeyCode::Esc), "Esc is the layer's cancel");
        assert!(!e.key(KeyCode::Up), "up/down are list navigation");
        assert!(!e.key(KeyCode::Down));
    }

    /// Windowed spans: the cursor block is always inside the window, long
    /// buffers slide the window, short buffers show everything.
    #[test]
    fn spans_window_around_cursor() {
        let e = LineEditor::seeded(&"a".repeat(100));
        // Cursor at the very end: the window slides to the tail — the last
        // 19 chars show, then the (empty) cursor block.
        let spans = e.spans(20);
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        let a_count = text.chars().filter(|c| *c == 'a').count();
        assert!(a_count >= 19 && a_count <= 20, "windowed tail, got {a_count} chars");
        assert_eq!(spans.len(), 3, "before + block + after");
        // Cursor in the middle of a short buffer: everything shows.
        let e2 = LineEditor { chars: "hello".chars().collect(), cursor: 2 };
        let spans2 = e2.spans(56);
        let t2: String = spans2.iter().map(|s| s.content.as_ref()).collect();
        assert!(t2.contains("hello"), "short buffer shows fully: {t2}");
        // The block span (middle) is the char AT the cursor.
        assert_eq!(spans2[1].content.as_ref(), "l");
    }

    /// seeded() puts the cursor at the end (prefill idiom — Enter on an
    /// unchanged prompt re-submits the same value).
    #[test]
    fn seeded_cursor_at_end() {
        let e = LineEditor::seeded("profiles/work.yaml");
        assert_eq!(e.cursor, e.chars.len());
    }
}
