//! Shared text helpers (split from the old monolithic render.rs — pure
//! code movement): word-wrap + the hint/footer line builders used by
//! every overlay.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Word-wrap a hint/footer text to the inner width of a box (`w` minus the
/// 2 border columns and the 2-space indent) and render it in the given
/// style — Kyo 2026-12-17: hints must never be cut off, and DarkGray was
/// too dark to read. Always yields at least one line.
pub(crate) fn hint_lines(text: &str, w: u16, style: Style) -> Vec<Line<'static>> {
    let width = (w as usize).saturating_sub(4).max(8);
    let mut out: Vec<Line> = Vec::new();
    for chunk in wrap(text, width) {
        out.push(Line::styled(format!("  {chunk}"), style));
    }
    if out.is_empty() {
        out.push(Line::from(Span::raw("")));
    }
    out
}

/// `hint_lines` in the normal white fg — Kyo: "use white (non highlighted)"
/// for hints instead of dark grey.
pub(crate) fn hint_lines_white(text: &str, w: u16) -> Vec<Line<'static>> {
    hint_lines(text, w, Style::default().fg(Color::White))
}

pub(crate) fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for w in text.split_whitespace() {
        if cur.is_empty() {
            cur = w.to_string();
        } else if cur.len() + 1 + w.len() <= width {
            cur.push(' ');
            cur.push_str(w);
        } else {
            out.push(cur);
            cur = w.to_string();
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}
