//! Rendering of the consolidated plan view (split pass 2026-12-21 —
//! extracted from the old monolithic planview.rs; behavior unchanged).
//!
//! The responsive split (Kyo 15:13): ≥100 columns shows the side panel
//! (destination/borg/engines/retention/env pages) next to the rows; below
//! that everything pages. The button bar is the concept's core directive —
//! real buttons for every key.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use keel_core::plan::{self, MethodKind};
use crate::tui::buttons::{self, button_width, wrap_buttons, BtnSpec};
use crate::tui::cands::cand_summary;
use crate::tui::fields::{field_value, FIELDS, FieldId};
use crate::tui::input::LineEditor;
use crate::tui::plantab::{canonical_kind, method_tag};
use crate::tui::srcfields::{source_label, src_def, src_field_value};
use crate::tui::state::State;
use super::*;

// ---- rendering -----------------------------------------------------------------

/// The view's button bar — real buttons for every key (the concept's core
/// directive), flex-wrapped below the panel. Run mode adds ▶ Run; Manage
/// mode adds Remove.
fn pv_buttons(st: &State) -> Vec<BtnSpec> {
    let running = st.running;
    let mut v = vec![
        // Kyo 15:32: the way back to the greeting menu is a real button
        // FIRST in the row (it mirrors ESC — same unsaved-changes guard).
        BtnSpec::new("pv:back", "Back (ESC)", None),
        BtnSpec::new("pv:edit", "Edit row", None).with_hint(" (enter)"),
        BtnSpec::new("pv:save", "Save", Some('s')),
        BtnSpec::new("pv:reload", "Reload", Some('r')),
        BtnSpec::new("pv:switch", "Switch", Some('p')),
        BtnSpec::new("pv:new", "New", Some('n')),
        BtnSpec::new("pv:dest", "Dest", Some('d')),
    ];
    // eb158ad#B3: the offline source picker — live environment (the seed
    // describes the LIVE root; picking a source disk re-seeds/remaps the
    // plan) or a source already mounted (switch to a different one). The
    // `o` key mirrors it in both cases, so the hint is accurate.
    if st.offline_mount.is_some()
        || crate::tui::restoretab::disks::live_env_reason().is_some()
    {
        v.push(BtnSpec::new("pv:source", "Source", Some('o')));
    }
    match st.pv_mode {
        // Kyo 2026-12-21: the ▶ glyph (U+25B6) renders DOUBLE-width on his
        // terminal but `button_width` counts it as one char → the box came
        // out a column too narrow and the label pushed the right border
        // out. Decorative glyphs are banned anyway (three failed rounds);
        // plain "Run" + its `(b)` hint carries the action.
        PvMode::Run => v.push(BtnSpec::new("pv:run", "Run", Some('b'))),
        // eb158ad#B4: (⬆D) — the shift convention (buttons.rs: `(⬆x)`);
        // `d` alone stays Dest (the pv_key arm split in edit.rs).
        PvMode::Manage => v.push(BtnSpec::new("pv:remove", "Remove", Some('D'))),
    }
    if running {
        v = v.into_iter().map(|b| b.disabled()).collect();
    }
    v
}

/// The consolidated view: context header, the flat rows (section headers,
/// fields, source/method checkboxes), the inline prompt line, and the
/// button bar. `plan_sel` is the cursor; the view scrolls with it
/// ([`crate::tui::plantab::plan_view_offset`]).
pub(crate) fn render_plan_view(f: &mut Frame, st: &mut State, area: Rect) {
    // The responsive decision (side panel vs pages) reads the CURRENT
    // width — record it before anything else consults it (Kyo 15:13).
    st.pv_last_w = area.width;
    // Layout: [content (min)][inline prompt (1 row when open)][buttons].
    let mut btns = pv_buttons(st);
    if pv_narrow(st) {
        // Narrow terminals page the view — the switch joins the bar
        // (the `v` key mirrors it).
        let label = if st.pv_page == 0 { "Options" } else { "Plan" };
        btns.push(BtnSpec::new("pv:page", label, Some('v')));
    }
    let widths: Vec<u16> = btns.iter().map(|b| button_width(&b.text())).collect();
    let bar_rows = wrap_buttons(&widths, area.width).len().max(1);
    let bar_h = (bar_rows as u16) * 3 + bar_rows.saturating_sub(1) as u16;
    // eb158ad#C1: the edit renders INSIDE its row now — no bottom prompt
    // line (Kyo: "put the cursor into the list item itself … doesn't need
    // to search where the feedback goes").
    let chunks = Layout::default()
        .direction(ratatui::layout::Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(bar_h)])
        .split(area);

    render_view_content(f, st, chunks[0]);

    if bar_h > 0 {
        let pressed = st.hits.pressed.clone();
        let hover = st.hits.hover.clone();
        buttons::draw_button_bar(
            f,
            &mut st.hits,
            chunks[1],
            &btns,
            pressed.as_deref(),
            hover.as_deref(),
        );
    }
}

/// The content panel: no-profile guidance, or the rows — WIDE terminals
/// get the two-panel split (plan | options side panel), NARROW ones page
/// the view instead (Kyo 15:13: "destination, borg, engines … on a side
/// panel; if the terminal is small, a separate tab, responsive").
fn render_view_content(f: &mut Frame, st: &mut State, area: Rect) {
    // A seeded-but-unsaved onboarding profile must not look saved.
    let title = if st.seeded.is_some() {
        " plan + options — SEEDED, NOT SAVED — s writes it "
    } else {
        " plan + options "
    };
    if st.profile.is_none() {
        // Fresh machine / no profile: the onboarding guidance (moved from
        // the old plan tab — #05 put it here, the view keeps it).
        if st.plan_err.is_none() && st.profile_err.is_none() {
            let mut lines = Vec::new();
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
                "   [d]  seed, then pick the destination device",
                Style::default().fg(Color::Green),
            ));
            lines.push(Line::styled(
                "   [s]  saves — nothing is ever written without you pressing s",
                Style::default().fg(Color::DarkGray),
            ));
            f.render_widget(
                Paragraph::new(lines)
                    .block(Block::default().borders(Borders::ALL).title(title)),
                area,
            );
            return;
        }
        // A failed profile load lands here too — show ITS reason, and the
        // escape keys (Kyo's TUI trap, 2026-12-18).
        let msg = st
            .plan_err
            .clone()
            .or_else(|| st.profile_err.clone())
            .unwrap_or_else(|| "no profile".into());
        f.render_widget(
            Paragraph::new(format!(
                "   {msg}\n\n   \
                 Fix the profile file, then press [r] to reload.\n   \
                 Or get unstuck without touching the file:\n   \
                 [p] switch to another profile · [n] new profile · [o] seed from detection"
            ))
            .block(Block::default().borders(Borders::ALL).title(title)),
            area,
        );
        return;
    }

    let rows = pv_rows(st);
    if rows.is_empty() {
        return;
    }
    let pages = pv_row_pages(&rows);
    if pv_narrow(st) {
        // ---- narrow: one panel, two pages ----
        let idxs: Vec<usize> = (0..rows.len()).filter(|&i| pages[i] == st.pv_page).collect();
        let t = if st.pv_page == 0 {
            format!("{title}— plan page (v: options) ")
        } else {
            format!("{title}— options page (v: plan) ")
        };
        render_pv_panel(f, st, area, &rows, &idxs, &t, true, false, true);
    } else {
        // ---- wide: side panels (plan | options) ----
        let split = pages.iter().position(|&p| p == 1).unwrap_or(rows.len());
        let left: Vec<usize> = (0..split).collect();
        let right: Vec<usize> = (split..rows.len()).collect();
        let cols = Layout::default()
            .direction(ratatui::layout::Direction::Horizontal)
            .constraints([Constraint::Percentage(54), Constraint::Percentage(46)])
            .split(area);
        // The focused panel gets the bright border (Kyo 15:32 — Tab flips
        // the focus; the border is the "you are here" cue). Kyo 15:57: the
        // "(press tab)" hint rides on the INACTIVE box — it names the switch
        // Tab is about to perform.
        let lt = if st.pv_focus_side {
            format!("{title}(press tab) ")
        } else {
            title.to_string()
        };
        let rt = if st.pv_focus_side {
            " options ".to_string()
        } else {
            " options (press tab) ".to_string()
        };
        render_pv_panel(f, st, cols[0], &rows, &left, &lt, true, false, !st.pv_focus_side);
        if !right.is_empty() {
            render_pv_panel(f, st, cols[1], &rows, &right, &rt, false, true, st.pv_focus_side);
        }
    }
}

/// One bordered panel of the view. `idxs` = ABSOLUTE row indices (mouse
/// hits + the cursor compare against them); `with_context` adds the
/// profile/day-dir header, the exclude warnings and the mode hint;
/// `side` picks the scroll state (plan side → `plan_scroll`, options
/// side → `pv_side_scroll`).
///
/// Mouse hit rects are registered per DISPLAY row (wrapped lines count
/// their display rows — [`crate::tui::render::wrapped_rows`]) so a click
/// lands on the row the user actually sees.
fn render_pv_panel(
    f: &mut Frame,
    st: &mut State,
    area: Rect,
    rows: &[PvRow],
    idxs: &[usize],
    title: &str,
    with_context: bool,
    side: bool,
    focused: bool,
) {
    if area.width < 10 || area.height < 4 {
        return;
    }
    // Label column: the widest field label in THIS panel (stable columns).
    let label_w = idxs
        .iter()
        .filter_map(|&i| match &rows[i] {
            PvRow::Field { id } => FIELDS
                .iter()
                .find(|f| f.id == *id)
                .map(|f| f.label.chars().count()),
            _ => None,
        })
        .chain(idxs.iter().filter_map(|&i| match &rows[i] {
            PvRow::SrcField { id, .. } => Some(src_def(*id).label.chars().count()),
            _ => None,
        }))
        .max()
        .unwrap_or(10);
    // Method tag column (same idiom as the old plan tab).
    let tag_w = idxs
        .iter()
        .filter_map(|&i| match &rows[i] {
            PvRow::Method { name, .. } => {
                canonical_kind(name).map(|k| method_tag(k).chars().count())
            }
            _ => None,
        })
        .max()
        .unwrap_or(4);

    let mut lines: Vec<Line> = Vec::new();
    if with_context {
        // Context header (plan-derived; skipped when the plan is broken).
        if let Some(p) = st.plan.as_ref() {
            lines.push(Line::styled(
                format!("   profile   : {}", p.profile_path.display()),
                Style::default().fg(Color::DarkGray),
            ));
            lines.push(Line::styled(
                format!("   day dir   : {}", p.day_dir.display()),
                Style::default().fg(Color::Cyan),
            ));
            for it in p.items.iter() {
                for w in plan::exclude_warnings(&it.excludes, &it.methods) {
                    lines.push(Line::styled(
                        format!("   /!\\ {}: {}", it.name, w.replace('\n', " ")),
                        Style::default().fg(Color::Yellow),
                    ));
                }
            }
        } else if let Some(e) = st.plan_err.as_ref() {
            lines.push(Line::styled(
                format!("   /!\\ plan failed to build: {e} — fields stay editable, fix + [s] to save"),
                Style::default().fg(Color::Yellow),
            ));
        }
        lines.push(Line::from(Span::raw("")));
    }
    let header_len = lines.len();
    for &i in idxs {
        let sel = i == st.plan_sel;
        // eb158ad#C1: the open inline edit renders INSIDE its row — the
        // row is the edit field now (the bottom prompt line is retired).
        let ed = st
            .pv_edit
            .as_ref()
            .filter(|pe| row_is_edited(&rows[i], &pe.target))
            .map(|pe| &pe.ed);
        lines.push(pv_row_line(st, &rows[i], sel, label_w, tag_w, ed, area.width));
    }
    if with_context {
        lines.push(Line::from(Span::raw("")));
        if let Some(p) = st.plan.as_ref() {
            if p.items.is_empty() && !p.skipped.is_empty() {
                lines.push(Line::styled(
                    "   /!\\ all sources are inactive — nothing will run until you activate one ([space]).",
                    Style::default().fg(Color::Yellow),
                ));
                lines.push(Line::from(Span::raw("")));
            }
        }
        if st.pv_edit.is_some() {
            // eb158ad#C1: while the buffer is open it owns EVERY key —
            // `s` would type into the value instead of saving, so the mode
            // hint becomes the editing hint.
            lines.push(Line::styled(
                "   editing — ←/→ move · Enter applies · Esc cancels",
                Style::default().fg(Color::Cyan),
            ));
        } else {
            match st.pv_mode {
                PvMode::Run => lines.push(Line::styled(
                    "   ↑↓ rows · Enter edits · space toggles · Tab switches panels · [b / Run] starts the backup (confirm on the log)",
                    Style::default().fg(Color::DarkGray),
                )),
                PvMode::Manage => lines.push(Line::styled(
                    "   ↑↓ rows · Enter edits · space toggles · Tab switches panels · s saves · r reloads · ESC back to the menu",
                    Style::default().fg(Color::DarkGray),
                )),
            }
        }
    }

    // ---- geometry: wrapped display rows ----
    let inner_w = (area.width as usize).saturating_sub(2);
    let inner_h = (area.height as usize).saturating_sub(2);
    let heights: Vec<usize> = lines
        .iter()
        .map(|l| crate::tui::render::wrapped_rows(l, inner_w))
        .collect();
    let total: usize = heights.iter().sum();
    let scroll = if side { st.pv_side_scroll } else { st.plan_scroll };
    // The cursor's display-row position — only when it is in THIS panel
    // (otherwise keep the current scroll; never yank a panel the cursor
    // isn't in).
    let row_line = match idxs.iter().position(|&i| i == st.plan_sel) {
        Some(j) => heights[..header_len + j].iter().sum(),
        None => scroll,
    };
    let offset = crate::tui::plantab::plan_view_offset(scroll, row_line, total, inner_h);

    // ---- mouse hit rects (Kyo 15:13) ----
    let mut cum = 0usize;
    for li in 0..lines.len() {
        let is_row = li >= header_len && li < header_len + idxs.len();
        // Visibility is decided WITHOUT a sentinel: `u16::MAX + 2` overflows
        // (debug panic — Kyo's 15:22 crash: resize-narrow wraps lines, the
        // view scrolls, the first row above the viewport panicked here).
        let visible = if cum >= offset {
            let y = area.y + 1 + (cum - offset) as u16;
            y >= area.y + 1 && y.saturating_add(2) <= area.y.saturating_add(area.height)
        } else {
            false // scrolled above the viewport
        };
        if is_row && visible {
            let y = area.y + 1 + (cum - offset) as u16;
            let i = idxs[li - header_len];
            crate::tui::mouse::register(
                &mut st.hits,
                buttons::RowKind::PlanRow,
                i,
                Rect::new(area.x + 1, y, area.width - 2, 1),
            );
            // The checkbox sub-rect wins INSIDE its area (row_at scans in
            // reverse registration order): source rows carry the marker
            // (`▸  ` = 3 cols), method rows an 8-col indent.
            let box_off = match &rows[i] {
                PvRow::Source { .. } => 3u16,
                PvRow::Method { .. } => 8,
                _ => u16::MAX,
            };
            if box_off != u16::MAX {
                crate::tui::mouse::register(
                    &mut st.hits,
                    buttons::RowKind::PlanToggle,
                    i,
                    Rect::new(area.x + 1 + box_off, y, 5, 1),
                );
            }
        }
        cum += heights[li];
    }

    // The focused panel's border is bright; the other one recedes (the
    // Tab-focus cue — Kyo 15:32). Narrow mode has a single panel: bright.
    let border_st = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border_st)
                    .title(title),
            )
            .wrap(ratatui::widgets::Wrap { trim: false })
            .scroll((offset as u16, 0)),
        area,
    );
}

/// eb158ad#C1: does `row` own the open inline edit? Field rows match
/// their FieldId, source sub-fields their (idx, id), source rows their
/// idx (the MAIN field target).
fn row_is_edited(row: &PvRow, t: &PvTarget) -> bool {
    match (row, t) {
        (PvRow::Field { id }, PvTarget::Field(tid)) => id == tid,
        (PvRow::SrcField { idx, id }, PvTarget::SrcField { idx: j, id: jid }) => {
            idx == j && id == jid
        }
        (PvRow::Source { idx, .. }, PvTarget::SourceMain { idx: j }) => idx == j,
        _ => false,
    }
}

/// One row's display line (the old flat-list match, now panel-aware):
/// the cursor highlight is the BLUE row background (house idiom).
/// eb158ad#C1: `edit` = the open inline editor when THIS row owns it —
/// the buffer (with its block cursor) renders in the value area; `panel_w`
/// windows the buffer to the panel.
fn pv_row_line(
    st: &State,
    row: &PvRow,
    sel: bool,
    label_w: usize,
    tag_w: usize,
    edit: Option<&LineEditor>,
    panel_w: u16,
) -> Line<'static> {
    let prof = st.profile.as_ref().map(|(_, p)| p);
    match (row, prof) {
        // Kyo 15:57: the "(press tab)" hint MOVED — it now lives on the
        // INACTIVE panel's block title (see render_view_content), so the
        // headers stay clean shouts.
        (PvRow::Header(t), _) => Line::from(Span::styled(
            format!("  {} ", t.to_uppercase()),
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
        (PvRow::Field { id }, Some(prof)) => {
            let def = FIELDS.iter().find(|f| f.id == *id).expect("def");
            // eb158ad#C1: the row IS the edit field — the buffer with its
            // block cursor renders right here, no bottom prompt to find.
            if let Some(ed) = edit {
                let maxw = (panel_w as usize).saturating_sub(label_w + 7).max(8);
                let mut spans = vec![
                    marker_span(sel),
                    Span::styled(
                        format!("{:<label_w$}  ", def.label),
                        Style::default().fg(Color::White),
                    ),
                ];
                spans.extend(ed.spans(maxw));
                let mut l = Line::from(spans);
                if sel {
                    l = l.style(Style::default().bg(Color::Blue));
                }
                return l;
            }
            let value = if *id == FieldId::Candidates {
                cand_summary(&prof.destination.candidates)
            } else {
                field_value(*id, prof, st.pv_borg_stage.as_ref())
            };
            let (vcol, shown) = if value.is_empty() || value == "(none)" {
                (Color::DarkGray, "(unset)".to_string())
            } else {
                (Color::White, value.clone())
            };
            field_line(sel, def.label, label_w, &shown, vcol)
        }
        (PvRow::Source { idx, active }, Some(prof)) => {
            let label = prof
                .sources
                .get(*idx)
                .map(source_label)
                .unwrap_or_else(|| format!("source #{idx}"));
            let (box_st, text_st) = if !*active {
                (
                    Style::default().fg(Color::DarkGray),
                    Style::default().fg(Color::DarkGray),
                )
            } else {
                (
                    Style::default().fg(Color::Green),
                    Style::default().add_modifier(Modifier::BOLD),
                )
            };
            // eb158ad#C1: editing the source's MAIN field renders inline
            // after the label — the buffer owns the rest of the row.
            if let Some(ed) = edit {
                let maxw = (panel_w as usize)
                    .saturating_sub(3 + 4 + label.chars().count() + 4)
                    .max(8);
                let mut spans = vec![
                    marker_span(sel),
                    Span::styled(if *active { "[x] " } else { "[ ] " }, box_st),
                    Span::styled(label, text_st),
                ];
                spans.extend(ed.spans(maxw));
                let mut l = Line::from(spans);
                if sel {
                    l = l.style(Style::default().bg(Color::Blue));
                }
                return l;
            }
            let spans = vec![
                marker_span(sel),
                Span::styled(if *active { "[x] " } else { "[ ] " }, box_st),
                Span::styled(label, text_st),
            ];
            let mut l = Line::from(spans);
            if sel {
                l = l.style(Style::default().bg(Color::Blue));
            }
            l
        }
        (PvRow::SrcField { idx, id }, Some(prof)) => {
            let def = src_def(*id);
            // eb158ad#C1: inline edit — the buffer replaces the value.
            if let Some(ed) = edit {
                let maxw = (panel_w as usize).saturating_sub(8 + label_w + 4).max(8);
                let mut spans = vec![
                    Span::raw("        "),
                    Span::styled(
                        format!("{:<label_w$}  ", def.label),
                        Style::default().fg(Color::White),
                    ),
                ];
                spans.extend(ed.spans(maxw));
                let mut l = Line::from(spans);
                if sel {
                    l = l.style(Style::default().bg(Color::Blue));
                }
                return l;
            }
            let value = prof
                .sources
                .get(*idx)
                .map(|s| src_field_value(*id, s))
                .unwrap_or_default();
            let (vcol, shown) = if value.is_empty() {
                (Color::DarkGray, "(unset)".to_string())
            } else {
                (Color::White, value)
            };
            // Nested look: 8-col indent (same as the method rows),
            // then the padded label column + value.
            let spans = vec![
                Span::raw("        "),
                Span::styled(
                    format!("{:<label_w$}  ", def.label),
                    Style::default().fg(Color::White),
                ),
                Span::styled(shown, Style::default().fg(vcol)),
            ];
            let mut l = Line::from(spans);
            if sel {
                l = l.style(Style::default().bg(Color::Blue));
            }
            l
        }
        (PvRow::Method { idx, name, checked }, Some(_)) => {
            let kind = canonical_kind(name);
            let tag = kind.map(method_tag).unwrap_or(name.as_str());
            // The artifact only exists once the method is effective —
            // looked up from the PLAN item (the profile has no methods).
            let artifact = if *checked {
                kind.and_then(|k| {
                    st.plan.as_ref().and_then(|pl| {
                        pl.items.iter().find(|it| it.idx == *idx).and_then(|it| {
                            it.methods.iter().find(|m| m.kind == k).map(|m| match m.kind {
                                MethodKind::Btrfs => {
                                    format!("{}/{}.zst", it.category, it.name)
                                }
                                MethodKind::Borg => format!("<repo>::{}", m.artifact),
                                MethodKind::Tar | MethodKind::Squashfs => {
                                    m.artifact.clone()
                                }
                                MethodKind::Plain => "capture dir".into(),
                            })
                        })
                    })
                })
            } else {
                None
            };
            let text_style = if sel {
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD)
            } else if *checked {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let mut spans = vec![
                Span::raw("        "),
                Span::styled(
                    if *checked { "[x] " } else { "[ ] " },
                    text_style,
                ),
                Span::styled(format!("{tag:<tag_w$}"), text_style),
            ];
            if let Some(a) = artifact {
                spans.push(Span::styled(format!("  {a}"), text_style));
            }
            let mut l = Line::from(spans);
            if sel {
                l = l.style(Style::default().bg(Color::Blue));
            }
            l
        }
        (_, None) => Line::from(Span::raw("   no profile loaded")),
    }
}

/// The cursor marker prefix (`▸  ` selected / `   ` plain) — equal-width,
/// the house idiom.
fn marker_span(sel: bool) -> Span<'static> {
    Span::styled(
        if sel { ">  " } else { "   " },
        Style::default().fg(if sel { Color::Yellow } else { Color::DarkGray }),
    )
}

/// A field row: marker + padded label + value. The selection highlight is
/// a BLUE background over the whole line (the house row-highlight).
fn field_line(sel: bool, label: &str, label_w: usize, value: &str, vcol: Color) -> Line<'static> {
    let spans = vec![
        marker_span(sel),
        Span::styled(
            format!("{label:<label_w$}  "),
            Style::default().fg(Color::White),
        ),
        Span::styled(value.to_string(), Style::default().fg(vcol)),
    ];
    let mut l = Line::from(spans);
    if sel {
        l = l.style(Style::default().bg(Color::Blue));
    }
    l
}
