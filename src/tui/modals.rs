//! Overlay renderers: device picker, profile switcher, name prompt,
//! field editor and list picker boxes.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use crate::detect;
use crate::engine::human;
use crate::profile::DestinationCandidate;
use crate::tui::excl::normalize_excludes;
use crate::tui::fields::{FIELDS, field_value, visible_fields};
use crate::tui::profiles::cand_desc;
use crate::tui::render::{hint_lines, hint_lines_white};
use crate::tui::srcfields::{source_kind, source_label, src_def, src_field_value, src_fields};
use crate::tui::buttons::{self, BtnSpec};
use crate::tui::state::{FieldEditor, NamePurpose, State};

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

/// The destination picker overlay (#5b): every physical disk with its
/// partitions indented, fs UUID/label, mount point, removable/dm flags —
/// and a live preview of what Enter would stamp.
/// Kyo 2026-12-21: buttons + click-to-select rows — the "buttons
/// everywhere" contract, same shape as the bare-metal disk picker (verbs
/// on buttons, rows select, keys keep working in parallel).
pub(crate) fn render_picker(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    // ---- snapshot: build every line from immutable picker data ----------
    // (the borrow of `st` ends with the block, so `&mut st.hits` is free
    // for the registration/bar below — the two-phase borrow idiom).
    let (lines, n_dev, sel, w) = {
        let Some(pick) = &st.picker else { return };
        // Min width fits the three buttons on ONE row even when narrow:
        // 17 + 12 + 18 + 2×2 gaps = 51 ≤ 54 - 2.
        let w = area.width.saturating_sub(4).clamp(54, 84);
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(Span::raw("")));
        if pick.devices.is_empty() {
            lines.push(Line::styled(
                "  (no block devices detected)",
                Style::default().fg(Color::DarkGray),
            ));
        }
        for (row, d) in pick.devices.iter().enumerate() {
            let sel = row == pick.sel;
            let dim = if sel { Color::White } else { Color::DarkGray };
            let mut spans: Vec<Span> = Vec::new();
            spans.push(Span::styled(
                if sel { ">  " } else { "   " },
                Style::default().fg(Color::Yellow),
            ));
            if d.is_disk {
                spans.push(Span::styled(
                    format!("{:<11}", d.name),
                    Style::default().fg(if sel { Color::White } else { Color::Cyan }).add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::styled(
                    format!("    {name:<11}", name = d.name),
                    Style::default().fg(if sel { Color::White } else { Color::Gray }),
                ));
            }
            spans.push(Span::styled(
                format!("{:>9}  ", human(d.size)),
                Style::default().fg(dim),
            ));
            if let Some(m) = &d.model {
                spans.push(Span::styled(format!("{m}  "), Style::default().fg(dim)));
            }
            if let Some(u) = &d.fs_uuid {
                spans.push(Span::styled(
                    format!("uuid {u}"),
                    Style::default().fg(if sel { Color::White } else { Color::Green }),
                ));
            } else if let Some(l) = &d.fs_label {
                spans.push(Span::styled(
                    format!("label {l}"),
                    Style::default().fg(if sel { Color::White } else { Color::Green }),
                ));
            } else if !d.is_disk {
                spans.push(Span::styled("no fs uuid", Style::default().fg(Color::Red)));
            }
            if let Some(mp) = &d.mounted_at {
                spans.push(Span::styled(
                    format!("  mounted {mp}"),
                    Style::default().fg(if sel { Color::White } else { Color::Yellow }),
                ));
            }
            if d.removable {
                spans.push(Span::styled("  [removable]", Style::default().fg(dim)));
            }
            if d.dm_holder {
                spans.push(Span::styled("  [LVM/dm on top]", Style::default().fg(dim)));
            }
            let mut line = Line::from(spans);
            if sel {
                line = line.style(Style::default().bg(Color::Blue));
            }
            lines.push(line);
        }
        // Live preview of what Enter would stamp for the selected device.
        if !pick.devices.is_empty() {
            let dev = &pick.devices[pick.sel.min(pick.devices.len().saturating_sub(1))];
            let preview = match detect::candidate_for(dev, &pick.devices) {
                Some(c) => format!(" Enter -> stamp `kind: {}` ({}) into the profile", cand_kind(&c), cand_desc(&c)),
                None => " Enter -> nothing stable to stamp here (no fs UUID)".to_string(),
            };
            lines.push(Line::from(Span::raw("")));
            lines.push(Line::styled(preview, Style::default().fg(Color::Cyan)));
        }
        lines.push(Line::from(Span::raw("")));
        // Verb hints live on the BUTTONS now — the footer keeps only the
        // non-interactive line (scan/disk-picker idiom).
        lines.push(Line::styled(
            " \u{2191}\u{2193} move · click a row to select",
            Style::default().fg(Color::DarkGray),
        ));
        (lines, pick.devices.len(), pick.sel, w)
    };

    // ---- buttons (Kyo 2026-12-21) -----------------------------------------
    let btns = vec![
        BtnSpec::new("pick:stamp", "Stamp", None).with_hint(" (enter)"),
        BtnSpec::new("pick:save", "Save", None).with_hint(" (s)"),
        BtnSpec::new("pick:cancel", "Cancel", None).with_hint(" (esc/q)"),
    ];
    let bar_h = 3u16; // all three fit one row even at min width (see above)

    // Window around the cursor when the list is taller than the box (the
    // device rows sit after the leading spacer line).
    let h = (lines.len() as u16 + bar_h + 2)
        .min(area.height.saturating_sub(2))
        .max(9);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed.
    st.hits.overlay_rects.push(parea);
    let content_h = h.saturating_sub(2 + bar_h) as usize;
    let sel_line = 1 + sel;
    let start = sel_line
        .saturating_sub(content_h.saturating_sub(2))
        .min(lines.len().saturating_sub(content_h));
    let visible: Vec<Line> = lines
        .iter()
        .skip(start)
        .take(content_h)
        .cloned()
        .collect();

    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(" destination picker ")
            .border_style(Style::default().fg(Color::Yellow)),
        visible,
        false,
        (0, 0),
    );

    // ---- clickable rows + button bar --------------------------------------
    // Rows register as PickDevice (click-to-select — the SELECT half of the
    // contract); the bar fires the verbs (click-release inside).
    for i in 0..n_dev {
        let vis_idx = (1 + i).saturating_sub(start);
        if vis_idx < content_h {
            buttons::register_row(
                &mut st.hits,
                buttons::RowKind::PickDevice,
                i,
                ratatui::layout::Rect {
                    x: parea.x + 1,
                    y: parea.y + 1 + vis_idx as u16,
                    width: w.saturating_sub(2),
                    height: 1,
                },
            );
        }
    }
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

/// Profile switcher overlay (#18): the available profiles, the active one
/// marked, Enter loads the selection.
/// Kyo 2026-12-21: buttons + click-to-select rows (same contract as the
/// destination picker — the "buttons everywhere" directive).
pub(crate) fn render_switcher(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    let (lines, n_entries, sel, w) = {
        let Some(sw) = &st.switcher else { return };
        // Min width fits the two buttons on ONE row: 16 + 18 + 2 = 36 ≤ 40 - 2.
        let w = area.width.saturating_sub(4).clamp(40, 84);
        let active_path = st.profile.as_ref().map(|(pp, _)| pp.clone());
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(Span::raw("")));
        if sw.entries.is_empty() {
            lines.push(Line::styled(
                "  (no profiles found)",
                Style::default().fg(Color::DarkGray),
            ));
        }
        for (row, e) in sw.entries.iter().enumerate() {
            let sel = row == sw.sel;
            let is_active = active_path.as_ref() == Some(&e.path);
            let mut spans: Vec<Span> = Vec::new();
            spans.push(Span::styled(
                if sel { ">  " } else { "   " },
                Style::default().fg(Color::Yellow),
            ));
            spans.push(Span::styled(
                format!("{:<16}", e.name),
                Style::default()
                    .fg(if sel { Color::White } else { Color::Cyan })
                    .add_modifier(Modifier::BOLD),
            ));
            if is_active {
                spans.push(Span::styled("(active) ", Style::default().fg(Color::Green)));
            } else if e.is_default {
                spans.push(Span::styled("(default) ", Style::default().fg(Color::DarkGray)));
            }
            spans.push(Span::styled(
                format!("{}", e.path.display()),
                Style::default().fg(if sel { Color::White } else { Color::DarkGray }),
            ));
            let mut line = Line::from(spans);
            if sel {
                line = line.style(Style::default().bg(Color::Blue));
            }
            lines.push(line);
        }
        lines.push(Line::from(Span::raw("")));
        // Verb hints live on the BUTTONS now — the footer keeps only the
        // non-interactive lines.
        lines.push(Line::styled(
            " \u{2191}\u{2193} move · click a row to select",
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            " loads the selected profile (save/discard unsaved changes first)",
            Style::default().fg(Color::Cyan),
        ));
        (lines, sw.entries.len(), sw.sel, w)
    };

    // ---- buttons (Kyo 2026-12-21) -----------------------------------------
    let btns = vec![
        BtnSpec::new("sw:load", "Load", None).with_hint(" (enter)"),
        BtnSpec::new("sw:cancel", "Cancel", None).with_hint(" (esc/q)"),
    ];
    let bar_h = 3u16; // both fit one row even at min width (see above)

    let h = (lines.len() as u16 + bar_h + 2)
        .min(area.height.saturating_sub(2))
        .max(8);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed.
    st.hits.overlay_rects.push(parea);
    let content_h = h.saturating_sub(2 + bar_h) as usize;
    let sel_line = 1 + sel;
    let start = sel_line
        .saturating_sub(content_h.saturating_sub(2))
        .min(lines.len().saturating_sub(content_h));
    let visible: Vec<Line> = lines
        .iter()
        .skip(start)
        .take(content_h)
        .cloned()
        .collect();

    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(" profile switcher ")
            .border_style(Style::default().fg(Color::Yellow)),
        visible,
        false,
        (0, 0),
    );

    // ---- clickable rows + button bar --------------------------------------
    for i in 0..n_entries {
        let vis_idx = (1 + i).saturating_sub(start);
        if vis_idx < content_h {
            buttons::register_row(
                &mut st.hits,
                buttons::RowKind::ProfileEntry,
                i,
                ratatui::layout::Rect {
                    x: parea.x + 1,
                    y: parea.y + 1 + vis_idx as u16,
                    width: w.saturating_sub(2),
                    height: 1,
                },
            );
        }
    }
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

/// Settings field editor overlay (#18 Inc 4b): the field list grouped by
/// section, or — in edit mode — the value input with a block cursor (same
/// windowing idiom as the name prompt).
pub(crate) fn render_field_editor(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    // eb158ad#B5: the candidate builder takes over the WHOLE editor box
    // (it's the window the user asked for; the field list behind it is
    // scaffolding). Checked FIRST so the `st.field_editor` borrow ends
    // before `render_cand_builder` needs `&mut st` for the hit registry.
    if st
        .field_editor
        .as_ref()
        .map(|fe| fe.cand_edit.is_some())
        .unwrap_or(false)
    {
        crate::tui::cands::render_cand_builder(f, st, area);
        return;
    }
    // Cloned (not borrowed) so the overlay-rect registration below can
    // take `&mut st.hits` while the rows still read the editor/profile
    // (Kyo 12-22: every modal overlay swallows clicks outside its rect).
    let Some(fe) = st.field_editor.clone() else { return };
    let Some((_, prof)) = st.profile.clone() else { return };

    // ---- edit mode: the value input (static field OR source field) ------
    // The same box renders both — only label/required/hint differ.
    let edit_target: Option<(String, String, String)> = if let Some(fid) = fe.editing {
        let def = FIELDS.iter().find(|f| f.id == fid);
        Some((
            def.map(|d| d.label).unwrap_or("?").to_string(),
            def.map(|d| if d.optional { "optional" } else { "required" })
                .unwrap_or("")
                .to_string(),
            def.map(|d| d.hint).unwrap_or("").to_string(),
        ))
    } else if let Some(sid) = fe.src_editing {
        let def = src_def(sid);
        Some((
            def.label.to_string(),
            if def.optional { "optional" } else { "required" }.to_string(),
            def.hint.to_string(),
        ))
    } else {
        None
    };
    if let Some((label, req, hint)) = edit_target {
        let w = area.width.saturating_sub(4).clamp(40, 84);
        // The hint wraps and the box grows with it — the long field hints
        // (env_file, passphrase_file) used to be cut off (Kyo 2026-12-17).
        let hint_l = hint_lines_white(&hint, w);
        let h = (hint_l.len() as u16 + 6)
            .min(area.height.saturating_sub(2))
            .max(8);
        let parea = ratatui::layout::Rect {
            x: area.x + area.width.saturating_sub(w) / 2,
            y: area.y + area.height.saturating_sub(h) / 2,
            width: w,
            height: h,
        };
        // Modal contract (Kyo 12-22): clicks outside this rect are swallowed.
        st.hits.overlay_rects.push(parea);
        let mut lines: Vec<Line> = Vec::new();
        // Surfacing required/optional up front is the beginner-friendly half
        // of the editor: you can see before typing whether empty is allowed.
        lines.push(Line::styled(
            format!(" {label} ({req})  —  Enter applies · Esc cancels "),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        // Buffer with an inverted block at the cursor; long buffers window
        // so the cursor stays visible (same idiom as the name prompt).
        const MAXW: usize = 56;
        let cut = fe.cursor.min(fe.chars.len());
        let start = cut.saturating_sub(MAXW - 1);
        let end = (start + MAXW).min(fe.chars.len());
        let before: String = fe.chars[start..cut].iter().collect();
        let block = fe.chars.get(cut).copied().unwrap_or(' ');
        let after: String = fe.chars[cut..end].iter().skip(1).collect();
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(format!("  {before}"), Style::default().fg(Color::White)));
        spans.push(Span::styled(
            block.to_string(),
            Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(after, Style::default().fg(Color::White)));
        lines.push(Line::from(spans));
        lines.push(Line::from(Span::raw("")));
        lines.extend(hint_l);
        overlay(
            f,
            parea,
            Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .title(" edit value ")
                .border_style(Style::default().fg(Color::Cyan)),
            lines,
            false,
            (0, 0),
        );
        return;
    }

    // ---- list-mode picker (Inc 4d) ---------------------------------------
    if fe.list_edit.is_some() {
        if let Some(r) = render_list_picker(f, &fe, area) {
            st.hits.overlay_rects.push(r);
        }
        return;
    }

    // ---- excludes builder (Inc 4e) ----------------------------------------
    if fe.excl_edit.is_some() {
        if let Some(r) = render_excl_builder(f, &fe, area) {
            st.hits.overlay_rects.push(r);
        }
        return;
    }

    // (The candidate builder renders from the TOP of this function now —
    // eb158ad#B5: it takes over the whole editor box.)

    // ---- list mode ------------------------------------------------------
    // Either the drilled source's fields (Inc 4c) or the main list: static
    // fields grouped by section + a sources section (one row per source).
    let mut rows: Vec<Line> = Vec::new();
    let hdr: String;
    let title: String;
    if let Some(spec) = fe.drill.and_then(|idx| prof.sources.get(idx)) {
        // Drill-down: the source's own fields (kind-specific + shared tail).
        let sfields = src_fields(spec);
        for (fi, fd) in sfields.iter().enumerate() {
            let sel = fi == fe.sel;
            let val = src_field_value(fd.id, spec);
            let unset = val.is_empty();
            let val_shown = if unset { "(unset)".to_string() } else { val };
            let mut spans: Vec<Span> = Vec::new();
            spans.push(Span::styled(
                if sel { ">  " } else { "   " },
                Style::default().fg(Color::Yellow),
            ));
            spans.push(Span::styled(
                format!("{:<12}", fd.label),
                Style::default()
                    .fg(if sel { Color::White } else { Color::Cyan })
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                val_shown,
                Style::default().fg(match sel {
                    true => Color::White,
                    false if unset => Color::DarkGray,
                    false => Color::Gray,
                }),
            ));
            let mut line = Line::from(spans);
            if sel {
                line = line.style(Style::default().bg(Color::Blue));
            }
            rows.push(line);
        }
        hdr = format!(
            " source fields — {}  —  ↑↓ move · Enter edit · Esc back · q close ",
            source_kind(spec)
        );
        title = format!(" source fields — {} ", source_kind(spec));
    } else {
        // Main list: static fields grouped by section, then the sources.
        let fields = visible_fields(&prof);
        let mut last_section = "";
        for (fi, fd) in fields.iter().enumerate() {
            if fd.section != last_section {
                rows.push(Line::styled(
                    format!(" {}", fd.section),
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ));
                last_section = fd.section;
            }
            let sel = fi == fe.sel;
            let val = field_value(fd.id, &prof, fe.borg_stage.as_ref());
            let unset = val.is_empty();
            let val_shown = if unset { "(unset)".to_string() } else { val };
            let mut spans: Vec<Span> = Vec::new();
            spans.push(Span::styled(
                if sel { ">  " } else { "   " },
                Style::default().fg(Color::Yellow),
            ));
            spans.push(Span::styled(
                format!("{:<18}", fd.label),
                Style::default()
                    .fg(if sel { Color::White } else { Color::Cyan })
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                val_shown,
                Style::default().fg(match sel {
                    true => Color::White,
                    false if unset => Color::DarkGray,
                    false => Color::Gray,
                }),
            ));
            let mut line = Line::from(spans);
            if sel {
                line = line.style(Style::default().bg(Color::Blue));
            }
            rows.push(line);
        }
        // sources section (Inc 4c): one row per source — Enter drills in.
        rows.push(Line::styled(
            " sources",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
        if prof.sources.is_empty() {
            rows.push(Line::styled(
                "    (no sources)",
                Style::default().fg(Color::DarkGray),
            ));
        } else {
            for (si, spec) in prof.sources.iter().enumerate() {
                let sel = fields.len() + si == fe.sel;
                let mut spans: Vec<Span> = Vec::new();
                spans.push(Span::styled(
                    if sel { ">  " } else { "   " },
                    Style::default().fg(Color::Yellow),
                ));
                spans.push(Span::styled(
                    source_label(spec),
                    Style::default()
                        .fg(if sel { Color::White } else { Color::Cyan })
                        .add_modifier(Modifier::BOLD),
                ));
                let mut line = Line::from(spans);
                if sel {
                    line = line.style(Style::default().bg(Color::Blue));
                }
                rows.push(line);
            }
        }
        hdr = " settings editor  —  ↑↓ move · Enter edit/open · Esc/q close ".to_string();
        title = " settings editor ".to_string();
    }

    let w = area.width.saturating_sub(4).clamp(40, 90);
    let h = area.height.saturating_sub(4).clamp(6, rows.len() as u16 + 6);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed.
    st.hits.overlay_rects.push(parea);
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        hdr,
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    lines.extend(rows);
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        " edits apply in memory — [s] saves, [r] reloads discards ",
        Style::default().fg(Color::Cyan),
    ));
    // Keep the selection visible inside the inner box (same idiom as the picker).
    let inner_h = (h as usize).saturating_sub(4);
    let n = lines.len();
    let offset = fe
        .scroll
        .min(n.saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(Color::Cyan)),
        lines,
        false,
        (offset as u16, 0),
    );
}

/// The list-mode picker box (Inc 4d): checkbox list (multi) or dropdown
/// (single), same centered-box idiom as the text editor. Row prefixes are
/// equality-width (3-char cursor + 3-char marker) — the alignment rule.
pub(crate) fn render_list_picker(
    f: &mut Frame,
    fe: &FieldEditor,
    area: ratatui::layout::Rect,
) -> Option<ratatui::layout::Rect> {
    let Some(le) = &fe.list_edit else { return None };
    let label = src_def(le.field).label;
    const MAXOPTS: usize = 12;
    let w = area.width.saturating_sub(4).clamp(40, 76);
    let nshow = le.options.len().min(MAXOPTS);
    let hint_l = hint_lines_white(&le.hint, w);
    // opts + title + 2 blanks + wrapped hint + borders
    let h = ((nshow as u16) + 4 + hint_l.len() as u16 + 2).clamp(6, 26);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Window the options so the cursor stays visible (same idiom as the
    // text buffer).
    let start = le.sel.saturating_sub(MAXOPTS.saturating_sub(1));
    let mut lines: Vec<Line> = Vec::new();
    let hdr = if le.multi {
        format!(" {label} — ↑↓ move · space toggles · Enter applies · Esc cancels ")
    } else {
        format!(" {label} — ↑↓ move · Enter picks · Esc cancels ")
    };
    lines.push(Line::styled(
        hdr,
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    for (oi, o) in le.options.iter().enumerate().skip(start).take(nshow) {
        let sel = oi == le.sel;
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if sel { ">  " } else { "   " },
            Style::default().fg(Color::Yellow),
        ));
        let marker = if le.multi {
            if o.checked { "[x] " } else { "[ ] " }
        } else if sel {
            "(•) "
        } else {
            "( ) "
        };
        spans.push(Span::styled(
            marker,
            Style::default().fg(if o.checked { Color::Green } else { Color::DarkGray }),
        ));
        spans.push(Span::styled(
            o.label.clone(),
            Style::default().fg(if sel { Color::White } else { Color::Gray }),
        ));
        let mut line = Line::from(spans);
        if sel {
            line = line.style(Style::default().bg(Color::Blue));
        }
        lines.push(line);
    }
    lines.push(Line::from(Span::raw("")));
    lines.extend(hint_l);
    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(format!(" pick {label} "))
            .border_style(Style::default().fg(Color::Cyan)),
        lines,
        false,
        (0, 0),
    );
    Some(parea)
}

/// Excludes builder (Inc 4e): the CRUD list of portable `**/name` patterns
/// for a drilled tree source. Row mode lists the working copy with the key
/// footer; the add/edit prompt opens inside the same box, typing into its
/// own buffer, with a live normalization preview (what Enter will store).
pub(crate) fn render_excl_builder(
    f: &mut Frame,
    fe: &FieldEditor,
    area: ratatui::layout::Rect,
) -> Option<ratatui::layout::Rect> {
    let Some(ee) = &fe.excl_edit else { return None };
    const MAXROWS: usize = 10;
    const MAXW: usize = 56;
    let w = area.width.saturating_sub(4).clamp(48, 80);
    // Placeholder counts as one row so the empty list keeps the box height.
    let rows_shown = ee.items.len().min(MAXROWS).max(1);
    let prompt_open = ee.prompt.is_some();
    // The normalization preview can be long too, so it wraps (green kept),
    // and the footer hints wrap in white — Kyo 2026-12-17: nothing gets
    // cut off. Both are computed up front so the box can size to them.
    let preview_l: Vec<Line> = if prompt_open {
        let typed: String = ee.prompt.as_ref().unwrap().chars.iter().collect();
        let norm = normalize_excludes(&typed);
        let preview = if norm.is_empty() {
            "(nothing — Enter keeps the list as is)".to_string()
        } else {
            norm.join(", ")
        };
        let msg = format!("-> normalized: {preview}");
        hint_lines(&msg, w, Style::default().fg(Color::Green))
    } else {
        Vec::new()
    };
    let footer: Vec<Line> = if prompt_open {
        hint_lines_white("Enter keeps · Esc discards the input", w)
    } else {
        let mut v = hint_lines_white("a add · e edit · d delete · Enter applies · Esc cancels", w);
        v.extend(hint_lines_white(
            "bare names are promoted to **/name — any depth, all engines",
            w,
        ));
        v
    };
    // title + blank + rows + blank + borders + (prompt mode: input line,
    // preview, blank, wrapped footer)
    let h = (rows_shown as u16 + 5 + footer.len() as u16 + preview_l.len() as u16
        + if prompt_open { 2 } else { 0 })
        .clamp(8, 28);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " excludes builder — portable **/name form ".to_string(),
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    // Window the rows so the cursor stays visible (same idiom as the other
    // pickers).
    let start = ee.sel.saturating_sub(MAXROWS.saturating_sub(1));
    if ee.items.is_empty() {
        lines.push(Line::styled(
            "   (no excludes — everything gets backed up)".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    }
    for (ii, item) in ee.items.iter().enumerate().skip(start).take(rows_shown) {
        let sel = ii == ee.sel && !prompt_open;
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if sel { ">  " } else { "   " },
            Style::default().fg(Color::Yellow),
        ));
        spans.push(Span::styled(
            format!("{:>2}. ", ii + 1),
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            item.clone(),
            Style::default().fg(if sel { Color::White } else { Color::Gray }),
        ));
        let mut line = Line::from(spans);
        if sel {
            line = line.style(Style::default().bg(Color::Blue));
        }
        lines.push(line);
    }
    lines.push(Line::from(Span::raw("")));
    if let Some(p) = &ee.prompt {
        // Input line: inverted block at the cursor (same idiom as the
        // edit-value box), long buffers windowed.
        let verb = if p.editing.is_some() { "edit" } else { "add" };
        let cut = p.cursor.min(p.chars.len());
        let istart = cut.saturating_sub(MAXW.saturating_sub(1));
        let iend = (istart + MAXW).min(p.chars.len());
        let before: String = p.chars[istart..cut].iter().collect();
        let block = p.chars.get(cut).copied().unwrap_or(' ');
        let after: String = p.chars[cut..iend].iter().skip(1).collect();
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            format!("  {verb}: {before}"),
            Style::default().fg(Color::White),
        ));
        spans.push(Span::styled(
            block.to_string(),
            Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(after, Style::default().fg(Color::White)));
        lines.push(Line::from(spans));
        // Live normalization preview — the promotion is never silent.
        lines.extend(preview_l);
        lines.push(Line::from(Span::raw("")));
        lines.extend(footer);
    } else {
        lines.extend(footer);
    }
    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(" excludes ")
            .border_style(Style::default().fg(Color::Cyan)),
        lines,
        false,
        (0, 0),
    );
    Some(parea)
}

/// `kind:` name of a candidate (for the picker preview line).
pub(crate) fn cand_kind(c: &DestinationCandidate) -> &'static str {
    match c {
        DestinationCandidate::Uuid { .. } => "uuid",
        DestinationCandidate::Path { .. } => "path",
        DestinationCandidate::Device { .. } => "device",
        DestinationCandidate::Label { .. } => "label",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// Kyo 2026-12-21: the destination picker has buttons + clickable rows
    /// (the "buttons everywhere" contract) — same shape as the disk-picker
    /// test.
    #[test]
    fn picker_renders_buttons_and_rows() {
        let mut st = State::new(None);
        st.menu = None;
        st.picker = Some(crate::tui::state::Pick {
            devices: vec![
                crate::detect::BlockDev {
                    name: "sda".into(),
                    disk: "sda".into(),
                    size: 960_197_124_096,
                    model: Some("Samsung SSD 970 EVO Plus".into()),
                    removable: false,
                    is_disk: true,
                    fs_uuid: Some("1111-2222".into()),
                    fs_label: None,
                    mounted_at: None,
                    dm_holder: false,
                },
                crate::detect::BlockDev {
                    name: "sda1".into(),
                    disk: "sda".into(),
                    size: 536_870_912,
                    model: None,
                    removable: false,
                    is_disk: false,
                    fs_uuid: None,
                    fs_label: Some("BOOT".into()),
                    mounted_at: Some("/boot".into()),
                    dm_holder: false,
                },
            ],
            sel: 0,
            scroll: 0,
        });
        let mut term = Terminal::new(TestBackend::new(110, 30)).unwrap();
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let buf = term.backend().buffer().clone();
        let all: String = (0..30)
            .map(|y| (0..110).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("destination picker"), "overlay title missing:\n{all}");
        for b in ["Stamp", "Save", "Cancel"] {
            assert!(all.contains(b), "button {b} missing:\n{all}");
        }
        assert!(all.contains("sda"), "device row renders:\n{all}");
        assert!(
            st.hits
                .rows
                .iter()
                .any(|r| r.kind == crate::tui::buttons::RowKind::PickDevice),
            "no PickDevice hits registered"
        );
    }

    /// Kyo 2026-12-21: the profile switcher has buttons + clickable rows.
    #[test]
    fn switcher_renders_buttons_and_rows() {
        let mut st = State::new(None);
        st.menu = None;
        st.switcher = Some(crate::tui::state::Switch {
            entries: vec![
                crate::profile::ProfileEntry {
                    name: "default".into(),
                    path: "/tmp/keel-tui-test/profile.yaml".into(),
                    is_default: true,
                },
                crate::profile::ProfileEntry {
                    name: "laptop".into(),
                    path: "/tmp/keel-tui-test/profiles/laptop.yaml".into(),
                    is_default: false,
                },
            ],
            sel: 0,
            scroll: 0,
        });
        let mut term = Terminal::new(TestBackend::new(110, 30)).unwrap();
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let buf = term.backend().buffer().clone();
        let all: String = (0..30)
            .map(|y| (0..110).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("profile switcher"), "overlay title missing:\n{all}");
        for b in ["Load", "Cancel"] {
            assert!(all.contains(b), "button {b} missing:\n{all}");
        }
        assert!(all.contains("laptop"), "profile row renders:\n{all}");
        assert!(
            st.hits
                .rows
                .iter()
                .any(|r| r.kind == crate::tui::buttons::RowKind::ProfileEntry),
            "no ProfileEntry hits registered"
        );
    }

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
