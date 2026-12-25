//! The new-profile name prompt ([`render_name_prompt`], #18): a centered
//! box with the typed buffer and an inverted block at the cursor —
//! hand-rolled input, keel adds no deps. Split out of the monolithic
//! tui/modals.rs (refactor phase 1, 2026-12-25).

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use crate::tui::render::hint_lines_white;
use super::overlay;
use crate::tui::state::{NamePurpose, State};

/// New-profile name prompt (#18): a centered box with the typed buffer and
/// an inverted block at the cursor. Hand-rolled input — keel adds no deps.
pub(crate) fn render_name_prompt(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    // Cloned (not borrowed) so the hit-rect registration below can take
    // `&mut st.hits` while `np` feeds the rendering.
    let Some(np) = st.name_prompt.clone() else { return };
    let w = area.width.saturating_sub(4).clamp(40, 84);
    // Hints wrap (Kyo 2026-12-17: nothing gets cut off) and the box sizes
    // itself to them.
    let name_rule = hint_lines_white(
        "name: ASCII letters, digits, - _ .  (one path component, no ..)",
        w,
    );
    let purpose_hint = match np.purpose {
        NamePurpose::NewProfile => {
            "seeds from this host's detection — s saves it, r reloads discards"
        }
        NamePurpose::SaveAs => {
            "writes the unsaved profile under profiles/<name>.yaml — Esc keeps it unsaved"
        }
    };
    let purpose = hint_lines_white(purpose_hint, w);
    let h = (name_rule.len() as u16 + purpose.len() as u16 + 6)
        .min(area.height.saturating_sub(2))
        .max(9);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed
    // while the prompt is open — nothing behind it may fire.
    st.hits.overlay_rects.push(parea);

    let mut lines: Vec<Line> = Vec::new();
    let verb = if np.purpose == NamePurpose::SaveAs { "saves" } else { "creates" };
    lines.push(Line::styled(
        format!(" {}  —  Enter {verb} · Esc cancels ", np.title),
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));

    // The buffer with an inverted block at the cursor. Long buffers window
    // so the cursor stays visible (MAXW chars shown at once).
    const MAXW: usize = 56;
    let cut = np.cursor.min(np.chars.len());
    let start = cut.saturating_sub(MAXW - 1);
    let end = (start + MAXW).min(np.chars.len());
    let before: String = np.chars[start..cut].iter().collect();
    let block = np.chars.get(cut).copied().unwrap_or(' ');
    let after: String = np.chars[cut..end].iter().skip(1).collect();
    let mut spans: Vec<Span> = Vec::new();
    spans.push(Span::styled(
        format!("  {before}"),
        Style::default().fg(Color::White),
    ));
    spans.push(Span::styled(
        block.to_string(),
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(after, Style::default().fg(Color::White)));
    lines.push(Line::from(spans));

    lines.push(Line::from(Span::raw("")));
    lines.extend(name_rule);
    lines.extend(purpose);

    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(format!(" {} ", np.title))
            .border_style(Style::default().fg(Color::Yellow)),
        lines,
        false,
        (0, 0),
    );
}
