//! The log tab (split from the old monolithic render.rs — pure code
//! movement): the live run-output view with follow-bottom scrolling.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;
use keel_core::engine::human;
use keel_core::plan::MethodKind;
use keel_core::progress;
use crate::tui::state::State;

pub(crate) fn render_log(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    let mut lines: Vec<Line> = Vec::new();
    if st.events.is_empty() && !st.running {
        lines.push(Line::from(Span::raw("   no run yet.")));
        lines.push(Line::styled(
            "   review [capabilities] and [plan], then press Enter here to start.",
            Style::default().fg(Color::Yellow),
        ));
    }
    lines.extend(st.events.iter().cloned());
    // live bars for sources still streaming — finite pct/ETA once the
    // preflight estimate is known, count-up otherwise
    for (idx, (raw, written)) in &st.bars {
        // What `written` MEANS for this source (field-test 250454e follow-up):
        // borg's streamer reports deduplicated_size — the bytes that land on
        // the repo after chunk-dedup — while the streamers (btrfs/tar/
        // squashfs) report compressed output bytes. Label accordingly;
        // a source mixing borg with streamers gets the neutral "stored".
        let item = st
            .plan
            .as_ref()
            .and_then(|p| p.items.iter().find(|it| it.idx == *idx));
        let borg = item
            .map(|it| it.methods.iter().any(|m| m.kind == MethodKind::Borg))
            .unwrap_or(false);
        let streamer = item
            .map(|it| it.methods.iter().any(|m| m.kind != MethodKind::Borg))
            .unwrap_or(false);
        let label = if borg && streamer {
            "stored"
        } else if borg {
            "dedup"
        } else {
            "compressed"
        };
        let mut text = format!(
            "   … source #{idx}: {} raw -> {} {label}",
            human(*raw),
            human(*written)
        );
        if let Some(start) = st.starts.get(idx) {
            let snap = progress::snapshot(*raw, st.totals.get(idx).copied(), *start);
            if let Some(p) = snap.pct {
                text.push_str(&format!(" · {p:.0}%"));
            }
            if let Some(e) = snap.eta {
                text.push_str(&format!(" · ETA {}", progress::fmt_duration(e)));
            }
        }
        text.push_str(" (streaming…)");
        lines.push(Line::styled(text, Style::default().fg(Color::Green)));
    }
    if st.confirm_start {
        lines.push(Line::from(Span::raw("   ")));
        let prompt = if st.is_root {
            "   START BACKUP?  [y] yes   [n] cancel"
        } else {
            "   START BACKUP AS ROOT?  [y] yes — sudo authentication prompt follows   [n] cancel"
        };
        lines.push(Line::styled(
            prompt,
            Style::default().add_modifier(Modifier::BOLD).fg(Color::Yellow),
        ));
    }
    if st.running {
        lines.push(Line::styled(
            "   running… (press q twice to abort)",
            Style::default().fg(Color::DarkGray),
        ));
    }
    // st.msg renders on the global status line (see render()) — not here,
    // so it stays visible no matter which tab is active.

    // Border geometry: Borders::ALL eats exactly 2 rows (top+bottom; the
    // title rides the top border row), matching inner_w's -2 for the side
    // borders. The old -4 (Phase-0 leftover) underestimated the view by 2
    // rows → the follow-bottom scroll kicked in 2 rows early and left 2
    // phantom blank rows under the last line (Kyo field report 2026-12-19).
    let inner_h = (area.height as usize).saturating_sub(2);
    // Word wrap is ON (Kyo 2026-12-17): one content line can occupy several
    // display rows, and the scroll offset counts wrapped rows — so the
    // follow-bottom math has to count them too.
    let inner_w = (area.width as usize).saturating_sub(2);
    let rows: usize = lines.iter().map(|l| wrapped_rows(l, inner_w)).sum();
    let (offset, bottom) = log_view_offset(st.log_scroll, rows, inner_h);
    st.log_bottom = bottom;
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(if st.log_restore {
                        "restore — live run output"
                    } else {
                        "backup — live run output"
                    }),
            )
            .wrap(ratatui::widgets::Wrap { trim: false })
            .scroll((offset as u16, 0)),
        area,
    );
}

/// Display rows one line occupies after `Paragraph` wrapping at `width`
/// (border-adjusted content width). Empty lines count as one row.
/// (pub(crate): planview registers mouse hit rects against the same math.)
pub(crate) fn wrapped_rows(line: &ratatui::text::Line, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let w: usize = line.spans.iter().map(|s| s.width()).sum();
    if w == 0 {
        1
    } else {
        (w + width - 1) / width
    }
}

/// Log-view scroll math: `usize::MAX` in `scroll` = follow the bottom
/// (offset = last full page). Manual scrolls clamp at the bottom page so
/// the tail stays reachable. Returns (offset, bottom) — `bottom` is stored
/// in `State::log_bottom` so the Up key can step one line up from the
/// followed bottom (the view height is only known at draw time).
pub(crate) fn log_view_offset(scroll: usize, n: usize, inner_h: usize) -> (usize, usize) {
    let bottom = n.saturating_sub(inner_h);
    let offset = if scroll == usize::MAX { bottom } else { scroll.min(bottom) };
    (offset, bottom)
}
