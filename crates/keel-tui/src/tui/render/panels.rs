//! Capability picker + progress bars (split from the old monolithic
//! render.rs — pure code movement).

use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;
use keel_core::engine::human;
use keel_core::progress;
use crate::tui::state::State;
use super::helpers::wrap;

/// Two-tier progress bars (keel #9): per-source bars (byte-weighted by the
/// preflight estimate) + the run-total bar as the LAST line. Rendered on
/// every tab from the shared `State`, so switching tabs mid-run never hides
/// progress.
pub(crate) fn render_bars(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    if area.height == 0 {
        return;
    }
    let w = area.width as usize;
    // Label column fixed, bytes+ETA right-ish; the bar itself flexes.
    // 84 reserved for label + live text (`%`, raw/total, written, ETA).
    let bar_w = w.saturating_sub(84).clamp(8, 48);
    let mut lines: Vec<Line> = Vec::new();

    for (idx, (raw, written)) in &st.bars {
        let name = st
            .plan
            .as_ref()
            .and_then(|p| p.items.iter().find(|it| it.idx == *idx).map(|it| it.name.as_str()))
            .unwrap_or("?");
        let total = st.totals.get(idx).copied();
        // Indeterminate when there is no finite total (borg/plain) or the
        // engine produces no live byte signal (squashfs without stdbuf) —
        // an honest ▒ bar beats a dead 0% one.
        let live_pct = if st.live.contains(idx) {
            progress::pct(*raw, total.unwrap_or(0))
        } else {
            None
        };
        let bar = progress::bar_glyphs(live_pct, bar_w);
        // C#2: fixed-width label column (21 chars) so every bar starts at
        // the same column — names truncate to 16, then space-pad.
        let mut label = format!(" > {} ", keel_core::engine::trunc(name, 16));
        let pad = 21usize.saturating_sub(label.chars().count());
        label.push_str(&" ".repeat(pad));
        let stats = match live_pct {
            Some(p) => {
                let eta_s = st
                    .starts
                    .get(idx)
                    .map(|s| {
                        progress::eta(*raw, total.unwrap_or(0), s.elapsed())
                            .map(progress::fmt_duration)
                            .unwrap_or_else(|| "—".into())
                    })
                    .unwrap_or_else(|| "—".into());
                // `written` = image bytes so far (compressed — NOT on the
                // same scale as raw/total, so it is never a %): shown as the
                // liveness signal while the counter-driven bar lags
                // (field-test bug #3 heartbeat).
                format!(
                    "  {p:>3.0}%  {} / {}  written {}  ETA {eta_s}",
                    human(*raw),
                    total.map(human).unwrap_or_else(|| "?".into()),
                    human(*written)
                )
            }
            None => {
                format!("  {} streamed  (no byte signal)", human(u64::max(*written, *raw)))
            }
        };
        // Field-test [m:3784]: the bar track is a dark-grey BACKGROUND span
        // (empty cells = spaces, not `░` fg half-tones) so the fine fill
        // glyphs sit on grey without a black gap.
        let base = Style::default().fg(Color::Green);
        lines.push(Line::from(vec![
            Span::styled(label, base),
            Span::styled(bar, base.bg(Color::DarkGray)),
            Span::styled(stats, base),
        ]));
    }

    // ---- run total: Σ estimates vs Σ actual raw moved -----------------------
    // Kyo 2026-12-19 (total-bar fix): only bars of sources that were
    // WEIGHTED into the denominator (a finite total) contribute their
    // in-flight bytes — a count-up source's bar must not overshoot the
    // run-total numerator (mirrors the SourceDone gate in apply_event).
    let in_flight: u64 = st
        .bars
        .iter()
        .filter(|(idx, _)| st.totals.contains_key(*idx))
        .map(|(_, (raw, _))| *raw)
        .sum();
    let done = st.run_done_raw.saturating_add(in_flight);
    let run_pct = progress::pct(done, st.run_total);
    // Bare-metal restore (Kyo 2026-12-21): the content stage is done but
    // the child still runs post-provisioning (boot setup, initramfs, NVRAM
    // — no byte signal). A frozen 100% bar reads as "stuck" — drop the bar
    // and say what is happening instead (the child's own stage banner says
    // "post-provisioning").
    if st.restore_baremetal && st.running && run_pct == Some(100.0) {
        let base = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD);
        lines.push(Line::styled(
            " > post-provisioning — setting up the restored system (boot, initramfs, NVRAM) …",
            base,
        ));
    } else {
        let bar = progress::bar_glyphs(run_pct, bar_w);
        // C#2: same fixed label column as the per-source bars.
        let mut label = " > RUN TOTAL ".to_string();
        let pad = 21usize.saturating_sub(label.chars().count());
        label.push_str(&" ".repeat(pad));
        let stats = match run_pct {
            Some(p) => {
                let eta_s = st
                    .run_start
                    .map(|s| {
                        progress::eta(done, st.run_total, s.elapsed())
                            .map(progress::fmt_duration)
                            .unwrap_or_else(|| "—".into())
                    })
                    .unwrap_or_else(|| "—".into());
                format!(
                    "  {p:>3.0}%  {} / {}  ETA {eta_s}",
                    human(done),
                    human(st.run_total)
                )
            }
            None => {
                format!("  {} moved  (no finite estimate)", human(done))
            }
        };
        // Same dark-grey background track as the per-source bars ([m:3784]).
        let base = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD);
        lines.push(Line::from(vec![
            Span::styled(label, base),
            Span::styled(bar, base.bg(Color::DarkGray)),
            Span::styled(stats, base),
        ]));
    }

    // Top-align inside the (possibly taller than needed) bar area.
    let inner = ratatui::layout::Rect {
        height: lines.len().min(area.height as usize) as u16,
        ..area
    };
    f.render_widget(Paragraph::new(lines), inner);
}

pub(crate) fn render_caps(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(area);

    let vis = st.visible_cap_idx();
    let mut lines: Vec<Line> = Vec::new();
    for (row, idx) in vis.iter().enumerate() {
        let c = &st.caps[*idx];
        // [Supported]/[NOT supported] (Kyo 12-21 — matches the registry's
        // own language; "ERROR" implied something broke, but a hidden cap
        // is just unavailable here); padded so the titles align.
        let mark = if c.applicable { "[Supported]" } else { "[NOT supported]" };
        let hidden = if c.applicable { "" } else { "   (hidden)" };
        let text = format!("{mark:<15}  {}{}", c.title, hidden);
        let style = if row == st.cap_sel {
            Style::default().bg(Color::Blue).fg(Color::White)
        } else if c.applicable {
            Style::default().fg(Color::Green)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        lines.push(Line::styled(text, style));
    }
    let title = format!(
        "capabilities — {} visible {} · [i] {}",
        vis.len(),
        if st.cap_show_hidden { "(incl. hidden)" } else { "(applicable only)" },
        if st.cap_show_hidden { "hide hidden" } else { "show hidden + why" },
    );
    let inner_h = (cols[0].height as usize).saturating_sub(4);
    let offset = st
        .cap_scroll
        .min(vis.len().saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
            .wrap(ratatui::widgets::Wrap { trim: false })
            .scroll((offset as u16, 0)),
        cols[0],
    );

    // Right: details + "why" panel for the selected capability.
    let sel_idx = *vis.get(st.cap_sel).unwrap_or_else(|| vis.first().unwrap_or(&0));
    let c = &st.caps[sel_idx];
    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(c.id.to_string(), Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
    ]));
    lines.push(Line::from(c.title.clone()));
    lines.push(Line::from(Span::raw(" ")));
    let (verdict, vcol) = if c.applicable {
        ("APPLICABLE", Color::Green)
    } else {
        ("HIDDEN", Color::Red)
    };
    lines.push(Line::styled(format!("status : {verdict}"), Style::default().fg(vcol)));
    lines.push(Line::styled(
        format!("engine : {}", if c.implemented { "implemented" } else { "planned — no engine yet" }),
        Style::default().fg(Color::Yellow),
    ));
    lines.push(Line::from(Span::raw(" ")));
    lines.push(Line::styled("why:".to_string(), Style::default().add_modifier(Modifier::BOLD)));
    for w in wrap(&c.reason, 30) {
        lines.push(Line::from(format!("  {w}")));
    }
    lines.push(Line::from(Span::raw(" ")));
    lines.push(Line::styled("evidence:".to_string(), Style::default().add_modifier(Modifier::BOLD)));
    for e in &c.evidence {
        for w in wrap(e, 30) {
            lines.push(Line::styled(format!("  · {w}"), Style::default().fg(Color::DarkGray)));
        }
    }
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title("details — why applicable / hidden"))
            .wrap(ratatui::widgets::Wrap { trim: false }),
        cols[1],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::State;

    /// Render the bar panel into a TestBackend and return the buffer text.
    fn bars_text(st: &State, w: u16, h: u16) -> String {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render_bars(f, st, f.area())).unwrap();
        term.backend().buffer().content().iter().map(|c| c.symbol()).collect()
    }

    /// Bare-metal restore, content stage done, child still running the
    /// post-provisioning stages: a frozen 100% RUN TOTAL bar reads as
    /// "stuck" — the bar is replaced by the post-provisioning line
    /// (Kyo 2026-12-21).
    #[test]
    fn baremetal_restore_at_100_shows_post_provisioning_not_the_bar() {
        let mut st = State::new(None);
        st.restore_baremetal = true;
        st.running = true;
        st.run_total = 100;
        st.run_done_raw = 100;
        let text = bars_text(&st, 100, 3);
        assert!(text.contains("post-provisioning"), "got: {text}");
        assert!(!text.contains("RUN TOTAL"), "got: {text}");
    }

    /// Same state WITHOUT the bare-metal flag: the bar stays (a normal
    /// restore's child exits right after the last source lands).
    #[test]
    fn normal_restore_at_100_keeps_the_run_total_bar() {
        let mut st = State::new(None);
        st.running = true;
        st.run_total = 100;
        st.run_done_raw = 100;
        let text = bars_text(&st, 100, 3);
        assert!(text.contains("RUN TOTAL"), "got: {text}");
        assert!(!text.contains("post-provisioning"), "got: {text}");
    }
}
