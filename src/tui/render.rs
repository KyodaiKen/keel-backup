//! Drawing: the tab renderers (capabilities, profile, log — the plan tab
//! lives in `plantab`), progress bars, and the shared style/wrap helpers.

use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Tabs};
use ratatui::Frame;
use crate::engine::human;
use crate::progress;
use crate::tui::modals::{render_field_editor, render_name_prompt, render_picker, render_switcher};
use crate::tui::state::{State, TABS};

/// Status-message tone (#7b): the message inherits the run outcome —
/// red after a failed run, green after a clean one, plain bold otherwise
/// (e.g. while running, or for profile-edit messages).
pub(crate) fn msg_style(running: bool, run_done: Option<bool>) -> Style {
    let fg = match (running, run_done) {
        (false, Some(false)) => Color::Red,
        (false, Some(true)) => Color::Green,
        _ => Color::Reset,
    };
    Style::default().fg(fg).add_modifier(Modifier::BOLD)
}

pub(crate) fn render(f: &mut Frame, st: &mut State) {
    let tabs = Tabs::new(TABS).select(st.tab).style(
        Style::default()
            .fg(Color::DarkGray)
            .bg(Color::Reset),
    );
    // Status messages (picker stamp, save results, errors) get their own
    // line on EVERY tab — they used to render only inside the log panel,
    // so stamping the destination from the plan/profile tab showed nothing
    // (Kyo, 2026-12-13: "I thought it would show the mount point").
    let msg_h = u16::from(!st.msg.is_empty());
    // Two-tier progress bars (keel #9): one line per streaming source plus
    // the run-total line at the bottom — visible on EVERY tab while a run is
    // going (or while bars linger), zero height otherwise so the tabs keep
    // the full screen at rest. Bounded at 12 lines: more active sources than
    // that is pathological, and the tab content must not collapse.
    let bars_h = if st.running || !st.bars.is_empty() {
        (st.bars.len().saturating_add(1)).min(12) as u16
    } else {
        0
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(bars_h),
            Constraint::Length(msg_h),
            Constraint::Length(1),
        ])
        .split(f.area());

    f.render_widget(tabs, chunks[0]);

    match st.tab {
        0 => render_caps(f, st, chunks[1]),
        1 => crate::tui::plantab::render_plan(f, st, chunks[1]),
        2 => render_profile(f, st, chunks[1]),
        3 => render_log(f, st, chunks[1]),
        4 => crate::tui::restoretab::render_restore(f, st, chunks[1]),
        _ => {}
    }

    if bars_h > 0 {
        render_bars(f, st, chunks[2]);
    }

    if msg_h > 0 {
        let w = chunks[3].width.saturating_sub(3) as usize;
        let text: String = st.msg.chars().take(w).collect();
        f.render_widget(
            Paragraph::new(Line::styled(
                format!("   {text}"),
                msg_style(st.running, st.run_done),
            )),
            chunks[3],
        );
    }

    if st.picker.is_some() {
        render_picker(f, st, chunks[1]);
    }

    if st.switcher.is_some() {
        render_switcher(f, st, chunks[1]);
    }

    if st.name_prompt.is_some() {
        render_name_prompt(f, st, chunks[1]);
    }
    if st.field_editor.is_some() {
        render_field_editor(f, st, chunks[1]);
    }

    if st.restore_prompt.is_some() {
        crate::tui::restoretab::render_restore_prompt(f, st, chunks[1]);
    }

    // P8 8e.2: the restore confirm overlay (what will run / what gets
    // skipped for lack of root / y·s·n keys) — on top of the prompt.
    if st.restore_confirm.is_some() {
        crate::tui::restoretab::render_restore_confirm(f, st, chunks[1]);
    }

    // P8 8e.3: the borg browse overlay (drillable FUSE-mount listing) —
    // topmost layer; its key block in `run.rs` owns q/Esc/^C so closing
    // always unmounts.
    if st.browse.is_some() {
        crate::tui::restoretab::browse::render_browse(f, st, chunks[1]);
    }

    let profile_s = match &st.profile {
        Some((pp, p)) => format!("{} ({})", p.name, pp.display()),
        None => "— no profile —".to_string(),
    };
    let run_s = if st.running {
        " RUNNING… "
    } else if let Some(d) = st.run_done {
        if d { " DONE " } else { " FAILED " }
    } else {
        ""
    };
    let dirty = if st.profile_dirty { " · UNSAVED " } else { "" };
    let status = format!(
        " keel {}  ·  profile: {profile_s}{run_s}{dirty}  ·  keys: 1-5 tabs · o seed · n new · d destination · p profiles · e settings · s save · i info · r reload · q quit ",
        env!("CARGO_PKG_VERSION")
    );
    let status_line = Paragraph::new(Line::from(vec![Span::styled(
        status,
        Style::default().fg(Color::White).bg(Color::Black).add_modifier(Modifier::BOLD),
    )]))
    .style(Style::default().bg(Color::DarkGray).fg(Color::White));
    // LAST row: the bars + status-message lines above are possibly
    // zero-height.
    f.render_widget(status_line, chunks[4]);
}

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
    let bar_w = w.saturating_sub(64).clamp(8, 48);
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
        let mut text = format!(" ▸ {name} ");
        if text.chars().count() > 20 {
            text = format!(" ▸ {} ", crate::engine::trunc(name, 18));
        }
        text.push_str(&bar);
        match live_pct {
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
                text.push_str(&format!(
                    "  {p:>3.0}%  {} / {}  ETA {eta_s}",
                    human(*raw),
                    total.map(human).unwrap_or_else(|| "?".into())
                ));
            }
            None => {
                text.push_str(&format!("  {} streamed  (no byte signal)", human(u64::max(*written, *raw))));
            }
        }
        lines.push(Line::styled(text, Style::default().fg(Color::Green)));
    }

    // ---- run total: Σ estimates vs Σ actual raw moved -----------------------
    let in_flight: u64 = st.bars.values().map(|(raw, _)| *raw).sum();
    let done = st.run_done_raw.saturating_add(in_flight);
    let run_pct = progress::pct(done, st.run_total);
    let bar = progress::bar_glyphs(run_pct, bar_w);
    let mut text = " ▸ RUN TOTAL ".to_string();
    text.push_str(&bar);
    match run_pct {
        Some(p) => {
            let eta_s = st
                .run_start
                .map(|s| {
                    progress::eta(done, st.run_total, s.elapsed())
                        .map(progress::fmt_duration)
                        .unwrap_or_else(|| "—".into())
                })
                .unwrap_or_else(|| "—".into());
            text.push_str(&format!(
                "  {p:>3.0}%  {} / {}  ETA {eta_s}",
                human(done),
                human(st.run_total)
            ));
        }
        None => {
            text.push_str(&format!("  {} moved  (no finite estimate)", human(done)));
        }
    }
    lines.push(Line::styled(
        text,
        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
    ));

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
        let mark = if c.applicable { "✓" } else { "✗" };
        let hidden = if c.applicable { "" } else { "   (hidden)" };
        let text = format!("{mark}  {}{}", c.title, hidden);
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
        format!("engine : {}", if c.implemented { "implemented (Phase 0)" } else { "planned (Phase 1+)" }),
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

pub(crate) fn render_profile(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    // A seeded-but-unsaved onboarding profile (#14) must not look like a
    // saved one — the title says so until `s` commits it.
    let title = if st.seeded.is_some() {
        "profile (yaml) — SEEDED, NOT SAVED — s writes it"
    } else {
        "profile (yaml)"
    };
    if st.profile.is_none() {
        // Onboarding panel (#14): fresh machine, no profile — say exactly
        // what to do, in order. (run_app auto-seeds when it can; this is
        // the visible fallback when that failed or was skipped.)
        let mut lines = Vec::new();
        if let Some(err) = &st.profile_err {
            lines.push(Line::styled(format!("   {err}"), Style::default().fg(Color::Yellow)));
            lines.push(Line::from(Span::raw("")));
        }
        lines.push(Line::styled(
            "   No profile loaded — this is where keel starts on a fresh machine.",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "   [o]  seed a starting profile from this host's detection",
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::styled(
            "        (root fs + subvolumes, /boot, ESP, GPT — what `keel suggest` prints)",
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::styled(
            "   [1]  review what this system can back up (capabilities/doctor)",
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::styled(
            "   [2]  seed, then [d] pick the destination device",
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::styled(
            "   [s]  saves — nothing is ever written without you pressing s",
            Style::default().fg(Color::DarkGray),
        ));
        f.render_widget(
            Paragraph::new(lines)
                .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title)),
            area,
        );
        return;
    }
    let text = if st.profile_yaml.is_empty() {
        String::new()
    } else {
        st.profile_yaml.clone()
    };
    let lines: Vec<Line> = text.lines().map(|l| Line::from(l.to_string())).collect();
    let inner_h = (area.height as usize).saturating_sub(4);
    let offset = st
        .profile_scroll
        .min(lines.len().saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
            .scroll((offset as u16, 0)),
        area,
    );
}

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
        let mut text = format!(
            "   … source #{idx}: {} raw → {} compressed",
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

    let inner_h = (area.height as usize).saturating_sub(4);
    let (offset, bottom) = log_view_offset(st.log_scroll, lines.len(), inner_h);
    st.log_bottom = bottom;
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title("log — live run output"))
            .scroll((offset as u16, 0)),
        area,
    );
}

/// Log-view scroll math: `usize::MAX` in `scroll` = follow the bottom
/// (offset = last full page). Manual scrolls clamp at the bottom page so
/// the tail stays reachable. Returns (offset, bottom) — `bottom` is stored
/// in `State::log_bottom` so the Up key can step one line up from the
/// followed bottom (the view height is only known at draw time).
fn log_view_offset(scroll: usize, n: usize, inner_h: usize) -> (usize, usize) {
    let bottom = n.saturating_sub(inner_h);
    let offset = if scroll == usize::MAX { bottom } else { scroll.min(bottom) };
    (offset, bottom)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bottom-follow: content shorter than the view shows from the top
    /// (offset 0 — the old `n-1` pinned the LAST line to the window top
    /// with padding below, the 8e.2 smoke find); longer content shows the
    /// last full page, not a mid-slice.
    #[test]
    fn log_view_offset_follow_bottom() {
        assert_eq!(log_view_offset(usize::MAX, 10, 44), (0, 0));
        assert_eq!(log_view_offset(usize::MAX, 100, 44), (56, 56));
        assert_eq!(log_view_offset(usize::MAX, 44, 44), (0, 0));
        assert_eq!(log_view_offset(usize::MAX, 45, 44), (1, 1));
    }

    /// Manual scroll passes through below the bottom page and clamps at it.
    #[test]
    fn log_view_offset_manual_clamps_at_bottom() {
        assert_eq!(log_view_offset(10, 100, 44), (10, 56));
        assert_eq!(log_view_offset(56, 100, 44), (56, 56));
        assert_eq!(log_view_offset(99, 100, 44), (56, 56));
        assert_eq!(log_view_offset(5, 10, 44), (0, 0)); // short content: bottom=0, everything pinned visible
    }

    /// The core #7a bug: `plan::run` returned Err before emitting any event
    /// (e.g. the root check). The Err used to be dropped, leaving an EMPTY
    /// log under "run finished with errors ✘ — see log". Now the full
    /// context chain lands in the log, in red, and the status is FAILED.
    #[test]
    fn msg_style_tone_matches_run_outcome() {
        // #7b: status-message color tracks the run outcome.
        assert_eq!(msg_style(false, Some(false)).fg, Some(Color::Red));
        assert_eq!(msg_style(false, Some(true)).fg, Some(Color::Green));
        // running (or no run yet) stays plain bold.
        assert_eq!(msg_style(true, None).fg, Some(Color::Reset));
        assert_eq!(msg_style(false, None).fg, Some(Color::Reset));
        assert_eq!(msg_style(true, Some(true)).fg, Some(Color::Reset));
        // bold in every case.
        assert_eq!(msg_style(false, Some(false)).add_modifier, Modifier::BOLD);
    }
}
