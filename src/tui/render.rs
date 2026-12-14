//! Drawing: the four tab renderers (capabilities, plan, profile,
//! log), progress bars, and the shared style/wrap/active-toggle
//! helpers.

use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Tabs};
use ratatui::Frame;
use crate::engine::human;
use crate::plan;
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

pub(crate) fn render(f: &mut Frame, st: &State) {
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
        1 => render_plan(f, st, chunks[1]),
        2 => render_profile(f, st, chunks[1]),
        _ => render_log(f, st, chunks[1]),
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
        " keel {}  ·  profile: {profile_s}{run_s}{dirty}  ·  keys: 1-4 tabs · o seed · n new · d destination · p profiles · e settings · s save · i info · r reload · q quit ",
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

/// Plan-tab checkbox (Kyo, 2026-12-14 — replaces the old remove-on-space):
/// toggle the `active` flag of the source under the cursor. Inactive sources
/// STAY in the profile but leave the plan (`plan.skipped` carries them) and
/// every run skips them. In-memory like everything else — `s` writes the
/// flag, `r` reloads discards. Never leaves the profile half-edited: a
/// failed rebuild (e.g. activating a broken source) restores the old flag.
pub(crate) fn toggle_active_source(st: &mut State) {
    if st.running {
        return;
    }
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded — nothing to edit".into();
        return;
    };
    // plan_sel is the ROW index over all sources (items + skipped) in
    // profile order — same index space as prof.sources.
    let idx = st.plan_sel;
    if idx >= prof.sources.len() {
        st.msg = "source index out of range — reload (r)".into();
        return;
    }
    // Owned label first so the plan borrow ends before the profile edit.
    let label = st
        .plan
        .as_ref()
        .and_then(|p| {
            p.items
                .iter()
                .chain(p.skipped.iter())
                .find(|it| it.idx == idx)
                .map(|it| it.source.clone())
        })
        .unwrap_or_default();
    let was = prof.sources[idx].active();
    prof.sources[idx].set_active(!was);
    match plan::build_plan(pp, prof) {
        Ok(p) => {
            st.plan = Some(p);
            st.plan_err = None;
            st.profile_dirty = true;
            st.touched.insert("sources");
            st.msg = if was {
                format!("deactivated '{label}' — skipped by the plan + run; [s] saves the flag, [r] reloads discards")
            } else {
                format!("activated '{label}' — back in the plan + run; [s] saves the flag, [r] reloads discards")
            };
        }
        Err(e) => {
            prof.sources[idx].set_active(was);
            st.plan_err = Some(format!("{e:#}"));
            st.msg = format!("could not rebuild plan after toggling '{label}': {e:#}");
        }
    }
}

/// Short method label for the plan tab's method column.
pub(crate) fn method_tag(k: crate::plan::MethodKind) -> &'static str {
    match k {
        crate::plan::MethodKind::Btrfs => "btrfs-send",
        crate::plan::MethodKind::Tar => "tar+zstd",
        crate::plan::MethodKind::Borg => "borg",
        crate::plan::MethodKind::Squashfs => "squashfs",
        crate::plan::MethodKind::Plain => "plain",
    }
}

pub(crate) fn render_plan(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let title = "backup plan";
    match &st.plan {
        None => {
            // A failed profile load lands here too — show ITS reason, not a
            // bare "no plan" (Kyo, 2026-12-14: a corrupted profile gave no
            // clue where the user actually was).
            let msg = st
                .plan_err
                .clone()
                .or_else(|| st.profile_err.clone())
                .unwrap_or_else(|| "no plan".into());
            f.render_widget(
                Paragraph::new(format!("   {msg}\n\n   Fix the profile, then press [r] to reload."))
                    .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title)),
                area,
            );
        }
        Some(p) => {
            let mut lines = Vec::new();
            lines.push(Line::styled(format!("   profile   : {}", p.profile_path.display()), Style::default().fg(Color::DarkGray)));
            lines.push(Line::styled(format!("   name      : {}", p.profile_name), Style::default().fg(Color::DarkGray)));
            lines.push(Line::styled(format!("   destination: {}", p.destination), Style::default().fg(Color::Cyan)));
            lines.push(Line::styled(format!("   day dir   : {}", p.day_dir.display()), Style::default().fg(Color::Cyan)));
            lines.push(Line::from(Span::raw("   ")));
            // Rows in PROFILE order: active items + inactive (skipped) ones
            // interleaved by source idx — every source gets a checkbox row
            // (Kyo, 2026-12-14: checkboxes instead of remove-on-space).
            let n = p.items.len() + p.skipped.len();
            let mut rows: Vec<(&crate::plan::PlanItem, bool)> = Vec::with_capacity(n);
            for i in 0..n {
                if let Some(it) = p.items.iter().find(|it| it.idx == i) {
                    rows.push((it, true));
                } else if let Some(it) = p.skipped.iter().find(|it| it.idx == i) {
                    rows.push((it, false));
                }
            }
            // Real columns: category width across source rows, method-tag
            // width across all method lines.
            let cat_w = rows.iter().map(|(it, _)| it.category.chars().count()).max().unwrap_or(4);
            let tag_w = p
                .items
                .iter()
                .flat_map(|it| it.methods.iter())
                .map(|m| method_tag(m.kind).chars().count())
                .max()
                .unwrap_or(4);
            for (ri, (it, active)) in rows.iter().enumerate() {
                let sel = ri == st.plan_sel;
                // Selected rows get the editor-style blue background (Kyo,
                // 2026-12-14) — without it, selecting a disabled (darkgray)
                // entry was nearly invisible. Selected text is always white,
                // active or not; the [x]/[ ] glyph carries the state.
                let (cat_style, src_style) = if sel {
                    (
                        Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                        Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                    )
                } else if !*active {
                    (
                        Style::default().fg(Color::DarkGray),
                        Style::default().fg(Color::DarkGray),
                    )
                } else {
                    (
                        Style::default().fg(Color::Yellow),
                        Style::default().add_modifier(Modifier::BOLD),
                    )
                };
                let mut row = Line::from(vec![
                    // Editor-style highlight: equal-width `▸  ` / `   ` prefix.
                    Span::styled(
                        if sel { "▸  " } else { "   " },
                        Style::default().fg(if sel { Color::Yellow } else { Color::DarkGray }),
                    ),
                    Span::styled(
                        if *active { "[x] " } else { "[ ] " },
                        Style::default().fg(if sel {
                            Color::White
                        } else if *active {
                            Color::Green
                        } else {
                            Color::DarkGray
                        }),
                    ),
                    Span::styled(format!("{:<cat_w$}  ", it.category), cat_style),
                    Span::styled(it.source.clone(), src_style),
                ]);
                if sel {
                    row = row.style(Style::default().bg(Color::Blue));
                }
                lines.push(row);
                if *active {
                    for m in &it.methods {
                        let artifact = match m.kind {
                            crate::plan::MethodKind::Btrfs => format!("{}/{}.zst", it.category, it.name),
                            crate::plan::MethodKind::Borg => format!("<repo>::{}", m.artifact),
                            crate::plan::MethodKind::Tar | crate::plan::MethodKind::Squashfs => m.artifact.clone(),
                            crate::plan::MethodKind::Plain => "capture dir".into(),
                        };
                        // Green sub-entry: indented under the source row,
                        // method tag in its own column.
                        let tag = method_tag(m.kind);
                        lines.push(Line::styled(
                            format!("        {tag:<tag_w$}  {artifact}"),
                            Style::default().fg(Color::Green),
                        ));
                    }
                }
            }
            lines.push(Line::from(Span::raw("   ")));
            if p.items.is_empty() && !p.skipped.is_empty() {
                lines.push(Line::styled(
                    "   ⚠ all sources are inactive — nothing will run until you activate one ([space]).",
                    Style::default().fg(Color::Yellow),
                ));
                lines.push(Line::from(Span::raw("   ")));
            }
            lines.push(Line::styled(
                "   start: switch to the [log] tab and press Enter.",
                Style::default().fg(Color::DarkGray),
            ));
            lines.push(Line::styled(
                "   destination: press [d] anywhere to pick a backup device (Enter stamps, s saves).",
                Style::default().fg(Color::DarkGray),
            ));
            lines.push(Line::styled(
                "   sources: [↑↓] select · [space] toggle active (inactive = skipped by plan + run) · [s] save · [r] reload",
                Style::default().fg(Color::DarkGray),
            ));
            f.render_widget(
                Paragraph::new(lines)
                    .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
                    .wrap(ratatui::widgets::Wrap { trim: false }),
                area,
            );
        }
    }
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

pub(crate) fn render_log(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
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
    let n = lines.len();
    let offset = if st.log_scroll == usize::MAX {
        n.saturating_sub(1).min(inner_h.saturating_sub(1))
    } else {
        st.log_scroll.min(n.saturating_sub(1)).min(inner_h.saturating_sub(1))
    };
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title("log — live run output"))
            .scroll((offset as u16, 0)),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::profile_save::save_profile;
    use crate::tui::state::State;
    use crate::profile;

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

    /// Plan-tab checkbox (Kyo 2026-12-14, replaces the #14 remove-on-space):
    /// toggling the source under the cursor flips its `active` flag in the
    /// in-memory profile and rebuilds the plan — the source MOVES from
    /// `items` to `skipped` but STAYS in the profile — and marks dirty,
    /// WITHOUT touching disk until `s`.
    #[test]
    fn toggle_active_source_flips_flag_and_rebuilds_plan() {
        let dir = std::env::temp_dir().join(format!("keel-tui-srcsel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"
name: srcsel
destination:
  candidates:
    - kind: uuid
      uuid: DEST-UUID
  mount_point: /mnt/backup
sources:
  - path: /
    name: root
  - path: /etc
    name: etc
"#,
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.plan.as_ref().unwrap().items.len(), 2, "both sources planned");

        // Toggle the second source (etc) off.
        st.plan_sel = 1;
        toggle_active_source(&mut st);

        // The source STAYS in the profile — only the flag flips.
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(prof.sources.len(), 2, "toggle must NOT remove the source");
        assert!(prof.sources[0].active(), "first source stays active");
        assert!(!prof.sources[1].active(), "second source must flip to inactive");

        // The plan moves it to `skipped`; the row (and the cursor) stays.
        let plan = st.plan.as_ref().unwrap();
        assert_eq!(plan.items.len(), 1, "plan must rebuild to one active item");
        assert_eq!(plan.skipped.len(), 1, "inactive source lands in skipped");
        assert_eq!(plan.skipped[0].idx, 1, "skipped carries the source idx");
        assert_eq!(st.plan_sel, 1, "cursor stays on the row — it still exists");
        assert!(st.profile_dirty, "toggle must mark dirty");
        assert!(st.touched.contains("sources"), "toggle must mark sources");
        assert!(st.msg.contains("deactivated"), "msg must confirm, got: {}", st.msg);

        // Nothing on disk yet — the flag is in-memory until `s`.
        let text = std::fs::read_to_string(&pp).unwrap();
        assert!(!text.contains("active"), "toggle must NOT touch disk before s, got:\n{text}");

        // `s` persists the flag.
        save_profile(&mut st);
        let on_disk: profile::Profile =
            serde_yaml::from_str(&std::fs::read_to_string(&pp).unwrap()).unwrap();
        assert_eq!(on_disk.sources.len(), 2, "save keeps both sources");
        assert!(on_disk.sources[0].active());
        assert!(!on_disk.sources[1].active(), "save must persist active: false");
        assert!(!st.profile_dirty, "save clears dirty");

        // Toggle again → back into the plan.
        toggle_active_source(&mut st);
        let plan = st.plan.as_ref().unwrap();
        assert_eq!(plan.items.len(), 2, "re-activation returns it to items");
        assert!(plan.skipped.is_empty(), "nothing skipped after re-activation");
        assert!(st.profile.as_ref().unwrap().1.sources[1].active());

        std::fs::remove_dir_all(&dir).ok();
    }
}
