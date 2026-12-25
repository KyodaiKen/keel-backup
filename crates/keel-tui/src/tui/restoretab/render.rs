//! Restore-tab rendering (split from the old monolithic mod.rs — pure
//! code movement): the row list, the guidance panel, the text prompt
//! overlay and the button bar layout helpers.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;
use keel_core::engine::human;
use crate::tui::buttons;
use crate::tui::modals::overlay;
use crate::tui::state::State;
use super::{restore_rows, RestorePurpose, RestoreRow};

pub(crate) fn render_restore(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    // Kyo 16:30: restore mode is SELF-CONTAINED — the shared log tab is
    // out of the restore scope, so a live restore run grows an output
    // strip at the bottom of THIS tab. The full log still lands in
    // keel-restore-run.log (named in the strip title).
    let strip_h = if st.running && st.log_restore {
        (10).min(area.height.saturating_sub(6))
    } else {
        0
    };
    let (main_area, strip_area) = if strip_h > 0 {
        let c = ratatui::layout::Layout::default()
            .direction(ratatui::layout::Direction::Vertical)
            .constraints([
                ratatui::layout::Constraint::Min(0),
                ratatui::layout::Constraint::Length(strip_h),
            ])
            .split(area);
        (c[0], Some(c[1]))
    } else {
        (area, None)
    };

    // No day loaded (or the day-less placeholder) → guidance panel
    // (inc ④: the "connect + mount" screen when discovery came up empty).
    let Some(rd) = st.restore.as_ref().filter(|rd| !rd.day.day_dir.as_os_str().is_empty()) else {
        render_restore_guidance(f, st, main_area);
        return;
    };

    let d = &rd.day;
    let restorable = d.sources.iter().filter(|s| s.restorable()).count();
    let bm_badge = if st.restore_baremetal {
        match &st.restore_baremetal_disk {
            Some(p) => format!("  ·  BARE-METAL -> {} ", p.display()),
            None => "  ·  BARE-METAL (no disk picked — Enter) ".to_string(),
        }
    } else {
        String::new()
    };
    let title = format!(
        " restore — {}  ·  {}  ·  {}{}{}  ·  {} restorable ",
        d.day_dir.display(),
        d.host,
        d.completed_utc,
        if d.complete { "" } else { "  ·  INCOMPLETE DAY " },
        bm_badge,
        restorable,
    );
    let dim = Style::default().fg(Color::DarkGray);
    let sel_bg = Style::default().bg(Color::Blue).fg(Color::White);

    let rows = restore_rows(rd);
    let mut lines = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        let sel = ri == rd.sel;
        let mut spans: Vec<Span> = match row {
            RestoreRow::Source { idx, included } => {
                let src = &d.sources[*idx];
                let stt = &rd.srcs[*idx];
                // Stage (g): in bare-metal mode the gpt/efi rows render
                // FIXED-included — the --baremetal pipeline places them
                // from the capture; the toggle refuses them.
                let fixed_in = src.bare_metal && st.restore_baremetal;
                let shown_in = *included || fixed_in;
                let box_ = if shown_in { "[x]" } else { "[ ]" };
                let target = match &stt.target {
                    Some(t) => format!("{}  (edited)", t.display()),
                    None => src.captured.clone(),
                };
                let note = if src.bare_metal {
                    if st.restore_baremetal {
                        "   — bare-metal (gpt/efi): placed by the pipeline (fixed)"
                    } else {
                        "   — bare-metal (gpt/efi): RESTORE.sh territory"
                    }
                } else if !src.restorable() {
                    "   — no restorable method (failed or payload pruned)"
                } else {
                    ""
                };
                let base = if shown_in {
                    Style::default()
                } else {
                    dim
                };
                vec![
                    Span::styled(format!(" {box_} "), base),
                    Span::styled(
                        format!("{} ", src.name),
                        if shown_in { base.add_modifier(Modifier::BOLD) } else { base },
                    ),
                    Span::styled(
                        format!("· {} · {} -> {}", src.kind, src.category, target),
                        if shown_in {
                            base.fg(Color::Cyan)
                        } else {
                            base
                        },
                    ),
                    Span::styled(note.to_string(), Style::default().fg(Color::Yellow)),
                ]
            }
            RestoreRow::Method { idx, engine, active } => {
                let m = d.sources[*idx].methods.iter().find(|m| m.engine == *engine);
                // ③: radio checkbox — space/x on the row picks it.
                let marker = if *active { "[x]" } else { "[ ]" };
                let (mark, mcol, detail) = match m {
                    Some(m) if !m.ok => (
                        "fail",
                        Color::Red,
                        format!(
                            " failed at backup time{}",
                            m.error.as_deref().map(|e| format!(": {e}")).unwrap_or_default()
                        ),
                    ),
                    Some(m) if !m.payload_present => (
                        "warn",
                        Color::Yellow,
                        " payload missing (pruned?)".to_string(),
                    ),
                    Some(m) => {
                        let detail = if m.engine == "borg" {
                            format!(
                                "  {} :: {}",
                                m.repo.as_deref().unwrap_or("?"),
                                m.archive.as_deref().unwrap_or("?")
                            )
                        } else if let Some(rb) = m.raw_bytes {
                            format!("  {}", human(rb))
                        } else {
                            String::new()
                        };
                        ("ok", Color::Green, detail)
                    }
                    None => ("?", Color::DarkGray, String::new()),
                };
                let base = if sel { sel_bg } else { Style::default() };
                vec![
                    Span::styled(
                        format!("    {marker} "),
                        base.add_modifier(if *active { Modifier::BOLD } else { Modifier::empty() }),
                    ),
                    // ASCII status words, padded to a fixed column (Kyo
                    // 2026-12-21: ✔✘⚠ render double-width on his terminal).
                    Span::styled(format!("{mark:<4} {engine}"), base.fg(mcol)),
                    Span::styled(detail, base.fg(Color::DarkGray)),
                ]
            }
        };
        if sel {
            for s in &mut spans {
                s.style = s.style.bg(Color::Blue).fg(Color::White);
            }
        }
        lines.push(Line::from(spans));
    }

    // Capture the scroll + cursor BEFORE the mutable bar-split borrow.
    let scroll = rd.scroll;
    let sel = rd.sel;
    // Kyo 17:05: BUTTONS EVERYWHERE — the old text hint line becomes a
    // real button bar (the keys keep working in parallel; "Another day"
    // is a first-class button now). Bug 3b1e608-3: the ROWS are clickable
    // too (click selects; the checkbox sub-rect selects AND flips).
    // Kyo 1aaca6d#B4: "Change disk" is ALWAYS visible (nothing running).
    // The click/`C` turns bare-metal ON if it was off, clears any stuck
    // target (the abort case) and reopens the picker — the ERASE prompt +
    // confirm still guard the actual wipe.
    let mut btns = vec![
        buttons::BtnSpec::new("rst:back", "Back (ESC)", None),
        buttons::BtnSpec::new("rst:another", "Another day", Some('d')),
        buttons::BtnSpec::new("rst:browse", "Browse", Some('b')),
        buttons::BtnSpec::new("rst:bm", "Bare-metal", Some('E')),
    ];
    btns.push(buttons::BtnSpec::new("rst:change-disk", "Change disk", Some('C')));
    btns.push(
        // Kyo 17:46: the start action is Enter — the button must say so
        // (`key: Option<char>` can't express Enter → the literal hint).
        buttons::BtnSpec::new("rst:start", "Start restore", None).with_hint(" (enter)"),
    );
    let (rows_area, _bar_area) = split_off_button_bar(f, st, main_area, &btns);

    // ---- geometry: wrapped display rows (planview idiom) — the scroll
    // and the hit rects must agree on where each row sits, even when a
    // row wraps at a narrow width.
    let inner_w = (rows_area.width as usize).saturating_sub(2);
    let inner_h = (rows_area.height as usize).saturating_sub(2);
    let heights: Vec<usize> = lines
        .iter()
        .map(|l| crate::tui::render::wrapped_rows(l, inner_w))
        .collect();
    let total: usize = heights.iter().sum();
    let row_line = heights
        .iter()
        .take(sel.min(heights.len()))
        .sum::<usize>();
    let offset = crate::tui::plantab::plan_view_offset(scroll, row_line, total, inner_h);
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
            .wrap(ratatui::widgets::Wrap { trim: false })
            .scroll((offset as u16, 0)),
        rows_area,
    );

    // ---- mouse hit rects (bug 3b1e608-3): every visible row selects on
    // click; the checkbox sub-rect (registered after the row — row_at
    // scans in reverse, so it wins inside its area) selects AND flips.
    // Source rows carry the ` [x] ` span (5 cols), method rows the
    // `    [x] ` span (7 cols).
    let mut cum = 0usize;
    for (li, row) in rows.iter().enumerate() {
        let visible = if cum >= offset {
            let y = rows_area.y + 1 + (cum - offset) as u16;
            y >= rows_area.y + 1
                && y.saturating_add(2) <= rows_area.y.saturating_add(rows_area.height)
        } else {
            false // scrolled above the viewport
        };
        if visible {
            let y = rows_area.y + 1 + (cum - offset) as u16;
            crate::tui::mouse::register(
                &mut st.hits,
                buttons::RowKind::RestoreRow,
                li,
                ratatui::layout::Rect::new(rows_area.x + 1, y, rows_area.width - 2, 1),
            );
            let box_w = match row {
                RestoreRow::Source { .. } => 5u16,
                RestoreRow::Method { .. } => 7,
            };
            crate::tui::mouse::register(
                &mut st.hits,
                buttons::RowKind::RestoreToggle,
                li,
                ratatui::layout::Rect::new(rows_area.x + 1, y, box_w, 1),
            );
        }
        cum += heights[li];
    }

    // The live tail (Kyo 16:30): the same event lines the log tab would
    // show, titled for the restore run + the log file that keeps
    // everything.
    if let Some(sa) = strip_area {
        let n = sa.height.saturating_sub(2) as usize;
        let tail: Vec<Line> = st
            .events
            .iter()
            .skip(st.events.len().saturating_sub(n))
            .cloned()
            .collect();
        f.render_widget(
            Paragraph::new(tail)
                .block(
                    Block::default()
                        .borders(ratatui::widgets::Borders::ALL)
                        .title(" restore — live run output · full log: keel-restore-run.log "),
                )
                .wrap(ratatui::widgets::Wrap { trim: false }),
            sa,
        );
    }
}

/// Split `area` into [content][button bar]: computes the bar's wrapped
/// height from the button widths (the planview idiom), carves the bar off
/// the bottom (clamped so at least 4 rows stay for content), draws the
/// bar and registers its hits. Returns (content_area, bar_area) — the bar
/// area is empty when the terminal is too short for one.
fn split_off_button_bar(
    f: &mut Frame,
    st: &mut State,
    area: ratatui::layout::Rect,
    btns: &[buttons::BtnSpec],
) -> (ratatui::layout::Rect, ratatui::layout::Rect) {
    let widths: Vec<u16> = btns
        .iter()
        .map(|b| buttons::button_width(&b.text()))
        .collect();
    let bar_rows = buttons::wrap_buttons(&widths, area.width).len().max(1);
    let bar_h = ((bar_rows as u16) * 3 + bar_rows.saturating_sub(1) as u16)
        .min(area.height.saturating_sub(4));
    if bar_h < 3 {
        return (area, ratatui::layout::Rect::default());
    }
    let c = ratatui::layout::Layout::default()
        .direction(ratatui::layout::Direction::Vertical)
        .constraints([
            ratatui::layout::Constraint::Min(0),
            ratatui::layout::Constraint::Length(bar_h),
        ])
        .split(area);
    let pressed = st.hits.pressed.clone();
    let hover = st.hits.hover.clone();
    buttons::draw_button_bar(f, &mut st.hits, c[1], btns, pressed.as_deref(), hover.as_deref());
    (c[0], c[1])
}

/// Guidance panel — no day loaded yet (inc ④: day-first restore). Two
/// faces: the friendly "connect + mount the backup source" screen when
/// discovery ran and found nothing, and the resume screen when the picker
/// or prompt was closed without a selection. Kyo 17:05: the panel's
/// actions ([r]/[d]) are REAL BUTTONS below it, not just text.
fn render_restore_guidance(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    let title = if st.restore_no_source {
        " restore — no backup source found "
    } else {
        " restore — pick a backup day "
    };
    let mut lines = Vec::new();
    if st.restore_no_source {
        lines.push(Line::styled(
            "   No backup source found — keel searched every mounted device",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            "   (and auto-mounted backup partitions, when root) for keel backup days.",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "   To continue:",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::from(Span::styled(
            "     1.  connect the backup drive (SSD / HDD / USB) or the rescue medium",
            Style::default(),
        )));
        lines.push(Line::from(Span::styled(
            "     2.  [r]  search again — keel re-runs discovery (auto-mounts as root)",
            Style::default().fg(Color::Green),
        )));
        lines.push(Line::from(Span::styled(
            "     3.  [d]  same — scan for backup days (alias of step 2)",
            Style::default().fg(Color::Green),
        )));
    } else {
        lines.push(Line::styled(
            "   No backup day loaded yet — pick a day to browse a day dir for",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            "   a NATIVE restore.",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "   [r]  search for backup roots again (mounted probe + auto-mount)",
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::styled(
            "   [d]  same — scan for backup days (the day-dir prompt is retired)",
            Style::default().fg(Color::Green),
        ));
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        "   CLI equivalent: keel restore --discover · keel restore --day <dir> --native",
        Style::default().fg(Color::DarkGray),
    ));
    // The panel's actions as buttons (Kyo 17:05) — below the panel,
    // planview idiom.
    let btns = vec![
        buttons::BtnSpec::new("rst:back", "Back (ESC)", None),
        buttons::BtnSpec::new("rst:find", "Search again", Some('r')),
        // Bug 3b1e608-1: "Type a path" retired — `d` now runs the same
        // automatic scan as "Search again".
        buttons::BtnSpec::new("rst:day", "Scan days", Some('d')),
    ];
    let (panel_area, _bar) = split_off_button_bar(f, st, area, &btns);
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
            .wrap(ratatui::widgets::Wrap { trim: false }),
        panel_area,
    );
}

/// The open restore prompt (day dir / target path) — centered box overlay,
/// same idiom as the name prompt (modals.rs): content-sized, windowed
/// buffer with a block cursor, title + hint lines. NOT a full-area box —
/// `Block::style` only restyles cells, it does not erase the symbols under
/// it, so a full-area overlay would let the day rows bleed through.
pub(crate) fn render_restore_prompt(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    // Cloned (not borrowed) so the overlay-rect registration can take
    // `&mut st.hits` (Kyo 12-22: every modal swallows clicks outside its rect).
    let Some(p) = st.restore_prompt.clone() else { return; };
    let w = area.width.saturating_sub(4).clamp(40, 100);
    // The hint wraps (Kyo 2026-12-17: nothing gets cut off) and the box
    // sizes itself to it.
    let hint = match p.purpose {
        RestorePurpose::Target(_) => {
            "empty input resets to the captured path — ~ expands to $HOME"
        }
        RestorePurpose::Erase => {
            "type the word ERASE in capital letters — anything else keeps the prompt open (the disk is NOT touched yet)"
        }
    };
    let hint_l = crate::tui::render::hint_lines_white(hint, w);
    // Kyo df2315e#B4: the button bar rides INSIDE the box (house pattern).
    let bar_h = 3u16;
    let h = (hint_l.len() as u16 + bar_h + 4)
        .min(area.height.saturating_sub(2))
        .max(7);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed.
    st.hits.overlay_rects.push(parea);

    // Kyo df2315e#B4: the old verb line is gone — the buttons below carry
    // the key hints (house convention).
    let mut lines: Vec<Line> = Vec::new();

    // Buffer with an inverted block at the cursor; long buffers window so
    // the cursor stays visible (same idiom as the name prompt).
    const MAXW: usize = 72;
    let cut = p.cursor.min(p.chars.len());
    let start = cut.saturating_sub(MAXW.saturating_sub(1));
    let end = (start + MAXW).min(p.chars.len());
    let before: String = p.chars[start..cut].iter().collect();
    let block_ch = p.chars.get(cut).copied().unwrap_or(' ');
    let after: String = p.chars[cut..end].iter().skip(1).collect();
    lines.push(Line::from(vec![
        Span::styled(format!("  {before}"), Style::default().fg(Color::White)),
        Span::styled(
            block_ch.to_string(),
            Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        Span::styled(after, Style::default().fg(Color::White)),
    ]));
    lines.push(Line::from(Span::raw("")));

    lines.extend(hint_l);

    let title = format!(" {} ", p.title);
    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::Yellow)),
        lines,
        true,
        (0, 0),
    );

    // Buttons (Kyo df2315e#B4): Arm/Apply + Cancel — clicks fire the same
    // state functions the keys use (rp: block in mouse.rs).
    let mut btns: Vec<buttons::BtnSpec> = Vec::new();
    match p.purpose {
        RestorePurpose::Target(_) => btns.push(
            buttons::BtnSpec::new("rp:enter", "Apply", None).with_hint(" (enter)"),
        ),
        RestorePurpose::Erase => btns.push(
            buttons::BtnSpec::new("rp:enter", "Arm", None).with_hint(" (enter)"),
        ),
    }
    btns.push(
        buttons::BtnSpec::new("rp:cancel", "Cancel", None).with_hint(" (esc)"),
    );
    let pressed = st.hits.pressed.clone();
    let hover = st.hits.hover.clone();
    buttons::draw_button_bar(
        f,
        &mut st.hits,
        ratatui::layout::Rect {
            x: parea.x + 1,
            y: parea.y + parea.height - 1 - bar_h,
            width: w.saturating_sub(2),
            height: bar_h + 1,
        },
        &btns,
        pressed.as_deref(),
        hover.as_deref(),
    );
}
