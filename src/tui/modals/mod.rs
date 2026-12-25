//! Overlay renderers: device picker, profile switcher, name prompt,
//! field editor and list picker boxes.
//!
//! REFACTOR phase 1 (2026-12-25): the monolithic modals.rs moved into
//! submodules — [`pickers`] (destination picker + profile switcher +
//! cand_kind), [`name_prompt`] (new-profile prompt), [`field_editor`]
//! (field editor + embedded list-picker/excl-builder). The shared
//! [`overlay`] primitive stays here. Pure code movement — behavior
//! unchanged.

mod field_editor;
mod name_prompt;
mod pickers;

// Named re-exports keep the pre-split `crate::tui::modals::X` paths
// working (render.rs + the 9 overlay consumers). cand_kind, render_list_
// picker and render_excl_builder are internal to their submodules — no
// external consumers, no re-export.
pub(crate) use field_editor::render_field_editor;
pub(crate) use name_prompt::render_name_prompt;
pub(crate) use pickers::{render_picker, render_switcher};

use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;

/// Draw a centered overlay: ERASE the area first, then the content on top.
///
/// ratatui merges widgets into the existing buffer and `Paragraph` only
/// patches styles (`Cell::set_style` with the default style is a no-op) —
/// the symbols underneath stay. Without the `Clear` first, the main UI
/// shows through the modal (Kyo 2026-12-18: squished windows made modals
/// unreadable). `Clear` resets symbol AND style of every cell in the area.
pub(crate) fn overlay(
    f: &mut Frame,
    parea: ratatui::layout::Rect,
    block: Block,
    lines: Vec<Line>,
    wrap: bool,
    scroll: (u16, u16),
) {
    f.render_widget(Clear, parea);
    let mut p = Paragraph::new(lines).block(block);
    if wrap {
        p = p.wrap(ratatui::widgets::Wrap { trim: false });
    }
    f.render_widget(p.scroll(scroll), parea);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::text::Span;
    use ratatui::Terminal;

    /// The overlay must ERASE what's underneath (Kyo 2026-12-18: modals
    /// were transparent — the main UI bled through). Fill the screen with
    /// a marker, draw an overlay on top, assert: no marker inside the box,
    /// the content drawn, outside untouched.
    #[test]
    fn overlay_erases_whats_underneath() {
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let area = ratatui::layout::Rect::new(0, 0, 80, 24);
        term.draw(|f| {
            let fill: Vec<Line> = (0..area.height)
                .map(|_| Line::from(Span::raw("X".repeat(area.width as usize))))
                .collect();
            f.render_widget(Paragraph::new(fill), area);
            let parea = ratatui::layout::Rect::new(10, 5, 40, 10);
            overlay(
                f,
                parea,
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(" t "),
                vec![Line::from(Span::raw("MODAL"))],
                false,
                (0, 0),
            );
        })
        .unwrap();
        let buf = term.backend().buffer();
        // Interior (inside the border): no marker left.
        for y in 6..14 {
            for x in 11..49 {
                assert_ne!(buf[(x, y)].symbol(), "X", "bleed-through at ({x},{y})");
            }
        }
        // The content is drawn at the inner top-left.
        assert_eq!(buf[(11, 6)].symbol(), "M");
        // Outside the overlay: untouched.
        assert_eq!(buf[(0, 0)].symbol(), "X");
        assert_eq!(buf[(79, 23)].symbol(), "X");
    }

}
