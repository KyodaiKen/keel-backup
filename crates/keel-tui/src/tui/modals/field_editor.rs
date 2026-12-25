//! The settings field editor ([`render_field_editor`], #18 Inc 4b) and
//! its embedded sub-overlays: the list-mode picker box
//! ([`render_list_picker`], Inc 4d) and the excludes builder
//! ([`render_excl_builder`], Inc 4e). Split out of the monolithic
//! tui/modals.rs (refactor phase 1, 2026-12-25).

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use crate::tui::excl::normalize_excludes;
use crate::tui::fields::{FIELDS, field_value, visible_fields};
use crate::tui::render::{hint_lines, hint_lines_white};
use crate::tui::srcfields::{source_kind, source_label, src_def, src_field_value, src_fields};
use super::overlay;
use crate::tui::state::{FieldEditor, State};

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
