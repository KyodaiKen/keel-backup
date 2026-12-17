//! Overlay renderers: device picker, profile switcher, name prompt,
//! field editor and list picker boxes.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;
use crate::detect;
use crate::engine::human;
use crate::profile::DestinationCandidate;
use crate::tui::excl::normalize_excludes;
use crate::tui::fields::{FIELDS, field_value, visible_fields};
use crate::tui::profiles::cand_desc;
use crate::tui::srcfields::{source_kind, source_label, src_def, src_field_value, src_fields};
use crate::tui::state::{FieldEditor, NamePurpose, State};

/// The destination picker overlay (#5b): every physical disk with its
/// partitions indented, fs UUID/label, mount point, removable/dm flags —
/// and a live preview of what Enter would stamp.
pub(crate) fn render_picker(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(pick) = &st.picker else { return };
    let w = area.width.saturating_sub(4).clamp(40, 84);
    let h = area.height.saturating_sub(4).clamp(8, (pick.devices.len() as u16) + 7);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " choose destination  —  ↑↓ move · Enter stamps (s to save) · Esc/q cancel ",
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    for (row, d) in pick.devices.iter().enumerate() {
        let sel = row == pick.sel;
        let dim = if sel { Color::White } else { Color::DarkGray };
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if sel { "▸  " } else { "   " },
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
    let dev = &pick.devices[pick.sel.min(pick.devices.len().saturating_sub(1))];
    let preview = match detect::candidate_for(dev, &pick.devices) {
        Some(c) => format!(" Enter → stamp `kind: {}` ({}) into the profile", cand_kind(&c), cand_desc(&c)),
        None => " Enter → nothing stable to stamp here (no fs UUID)".to_string(),
    };
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(preview, Style::default().fg(Color::Cyan)));

    // Keep the selection visible inside the inner box.
    let inner_h = (h as usize).saturating_sub(4);
    let n = lines.len();
    let offset = pick
        .scroll
        .min(n.saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(" destination picker ")
                    .border_style(Style::default().fg(Color::Yellow)),
            )
            .scroll((offset as u16, 0)),
        parea,
    );
}

/// Profile switcher overlay (#18): the available profiles, the active one
/// marked, Enter loads the selection.
pub(crate) fn render_switcher(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(sw) = &st.switcher else { return };
    let w = area.width.saturating_sub(4).clamp(40, 84);
    let h = area.height.saturating_sub(4).clamp(6, (sw.entries.len() as u16) + 6);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let active_path = st.profile.as_ref().map(|(pp, _)| pp.clone());
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " switch profile  —  ↑↓ move · Enter switches · Esc/q cancel ",
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    for (row, e) in sw.entries.iter().enumerate() {
        let sel = row == sw.sel;
        let is_active = active_path.as_ref() == Some(&e.path);
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if sel { "▸  " } else { "   " },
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
    lines.push(Line::styled(
        " Enter loads the selected profile (save/discard unsaved changes first)",
        Style::default().fg(Color::Cyan),
    ));

    let inner_h = (h as usize).saturating_sub(4);
    let n = lines.len();
    let offset = sw
        .scroll
        .min(n.saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(" profile switcher ")
                    .border_style(Style::default().fg(Color::Yellow)),
            )
            .scroll((offset as u16, 0)),
        parea,
    );
}

/// New-profile name prompt (#18): a centered box with the typed buffer and
/// an inverted block at the cursor. Hand-rolled input — keel adds no deps.
pub(crate) fn render_name_prompt(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(np) = &st.name_prompt else { return };
    let w = area.width.saturating_sub(4).clamp(40, 84);
    let h = 9u16;
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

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
    lines.push(Line::styled(
        "  name: ASCII letters, digits, - _ .  (one path component, no ..)",
        Style::default().fg(Color::DarkGray),
    ));
    let hint = match np.purpose {
        NamePurpose::NewProfile => {
            "  seeds from this host's detection — s saves it, r reloads discards"
        }
        NamePurpose::SaveAs => {
            "  writes the unsaved profile under profiles/<name>.yaml — Esc keeps it unsaved"
        }
    };
    lines.push(Line::styled(hint, Style::default().fg(Color::Cyan)));

    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .title(format!(" {} ", np.title))
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        parea,
    );
}

/// Settings field editor overlay (#18 Inc 4b): the field list grouped by
/// section, or — in edit mode — the value input with a block cursor (same
/// windowing idiom as the name prompt).
pub(crate) fn render_field_editor(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(fe) = &st.field_editor else { return };
    let Some((_, prof)) = &st.profile else { return };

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
        let h = 8u16;
        let parea = ratatui::layout::Rect {
            x: area.x + area.width.saturating_sub(w) / 2,
            y: area.y + area.height.saturating_sub(h) / 2,
            width: w,
            height: h,
        };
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
        lines.push(Line::styled(format!("  {hint}"), Style::default().fg(Color::DarkGray)));
        f.render_widget(
            Paragraph::new(lines).block(
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(" edit value ")
                    .border_style(Style::default().fg(Color::Cyan)),
            ),
            parea,
        );
        return;
    }

    // ---- list-mode picker (Inc 4d) ---------------------------------------
    if fe.list_edit.is_some() {
        render_list_picker(f, fe, area);
        return;
    }

    // ---- excludes builder (Inc 4e) ----------------------------------------
    if fe.excl_edit.is_some() {
        render_excl_builder(f, fe, area);
        return;
    }

    // ---- candidate builder (#5) ------------------------------------------
    if fe.cand_edit.is_some() {
        render_cand_builder(f, fe, area);
        return;
    }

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
                if sel { "▸  " } else { "   " },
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
        let fields = visible_fields(prof);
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
            let val = field_value(fd.id, prof, fe.borg_stage.as_ref());
            let unset = val.is_empty();
            let val_shown = if unset { "(unset)".to_string() } else { val };
            let mut spans: Vec<Span> = Vec::new();
            spans.push(Span::styled(
                if sel { "▸  " } else { "   " },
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
                    if sel { "▸  " } else { "   " },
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
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(title)
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .scroll((offset as u16, 0)),
        parea,
    );
}

/// The candidate builder box (#5, Kyo 2026-12-17): CRUD list of
/// `destination.candidates` + add/edit prompt with a kind selector — same
/// windowing idiom as the excludes builder.
pub(crate) fn render_cand_builder(f: &mut Frame, fe: &FieldEditor, area: ratatui::layout::Rect) {
    let Some(ce) = &fe.cand_edit else { return };
    const MAXROWS: usize = 8;
    const MAXW: usize = 56;
    let w = area.width.saturating_sub(4).clamp(48, 84);
    // Placeholder counts as one row so the empty list keeps the box height.
    let rows_shown = ce.items.len().min(MAXROWS).max(1);
    let prompt_open = ce.prompt.is_some();
    // title + blank + rows + blank + borders + footer (row mode: 2 lines /
    // prompt mode: kind line + input line + blank + hint = 4)
    let h = (rows_shown + if prompt_open { 10 } else { 7 }) as u16;
    let h = h.clamp(8, 28);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " destination candidates — tried in order ".to_string(),
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    // Window the rows so the cursor stays visible (same idiom as the others).
    let start = ce.sel.saturating_sub(MAXROWS.saturating_sub(1));
    if ce.items.is_empty() {
        lines.push(Line::styled(
            "   (no candidates — a run needs at least one)".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    }
    for (ii, item) in ce.items.iter().enumerate().skip(start).take(rows_shown) {
        let sel = ii == ce.sel && !prompt_open;
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if sel { "▸  " } else { "   " },
            Style::default().fg(Color::Yellow),
        ));
        spans.push(Span::styled(
            format!("{:>2}. ", ii + 1),
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            crate::tui::cands::cand_label(item),
            Style::default().fg(if sel { Color::White } else { Color::Gray }),
        ));
        let mut line = Line::from(spans);
        if sel {
            line = line.style(Style::default().bg(Color::Blue));
        }
        lines.push(line);
    }
    lines.push(Line::from(Span::raw("")));
    if let Some(p) = &ce.prompt {
        // Kind selector line: the current kind stands out, the cycle hint
        // sits next to it.
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled("  kind: ".to_string(), Style::default().fg(Color::DarkGray)));
        for k in [crate::tui::state::CandKind::Uuid, crate::tui::state::CandKind::Path, crate::tui::state::CandKind::Device, crate::tui::state::CandKind::Label] {
            let cur = k == p.kind;
            spans.push(Span::styled(
                format!("{} ", k.name()),
                Style::default().fg(if cur { Color::Yellow } else { Color::DarkGray })
                    .add_modifier(if cur { Modifier::BOLD } else { Modifier::empty() }),
            ));
        }
        spans.push(Span::styled(
            "(←/→ cycle)".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::from(spans));
        // Input line: inverted block at the cursor, long buffers windowed.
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
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "  Enter keeps · Esc discards the input".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        lines.push(Line::styled(
            "  a add · e edit · d delete · Enter applies · Esc cancels".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::styled(
            "  order = trial order: the first mounted/usable candidate wins".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    }
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .title(" candidate builder ")
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        parea,
    );
}

/// The list-mode picker box (Inc 4d): checkbox list (multi) or dropdown
/// (single), same centered-box idiom as the text editor. Row prefixes are
/// equality-width (3-char cursor + 3-char marker) — the alignment rule.
pub(crate) fn render_list_picker(f: &mut Frame, fe: &FieldEditor, area: ratatui::layout::Rect) {
    let Some(le) = &fe.list_edit else { return };
    let label = src_def(le.field).label;
    const MAXOPTS: usize = 12;
    let w = area.width.saturating_sub(4).clamp(40, 76);
    let nshow = le.options.len().min(MAXOPTS);
    let h = ((nshow + 6) as u16).clamp(6, 26); // opts + title + 2 blanks + hint + borders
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
            if sel { "▸  " } else { "   " },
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
    lines.push(Line::styled(
        format!("  {}", le.hint),
        Style::default().fg(Color::DarkGray),
    ));
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .title(format!(" pick {label} "))
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        parea,
    );
}

/// Excludes builder (Inc 4e): the CRUD list of portable `**/name` patterns
/// for a drilled tree source. Row mode lists the working copy with the key
/// footer; the add/edit prompt opens inside the same box, typing into its
/// own buffer, with a live normalization preview (what Enter will store).
pub(crate) fn render_excl_builder(f: &mut Frame, fe: &FieldEditor, area: ratatui::layout::Rect) {
    let Some(ee) = &fe.excl_edit else { return };
    const MAXROWS: usize = 10;
    const MAXW: usize = 56;
    let w = area.width.saturating_sub(4).clamp(48, 80);
    // Placeholder counts as one row so the empty list keeps the box height.
    let rows_shown = ee.items.len().min(MAXROWS).max(1);
    let prompt_open = ee.prompt.is_some();
    // title + blank + rows + blank + borders + (footer hints: 2 row-mode /
    // 4 prompt-mode incl. input line, preview line, blank)
    let h = (rows_shown + if prompt_open { 10 } else { 7 }) as u16;
    let h = h.clamp(8, 28);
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
            if sel { "▸  " } else { "   " },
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
        let typed: String = p.chars.iter().collect();
        let norm = normalize_excludes(&typed);
        let preview = if norm.is_empty() {
            "(nothing — Enter keeps the list as is)".to_string()
        } else {
            norm.join(", ")
        };
        lines.push(Line::styled(
            format!("  → normalized: {preview}"),
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "  Enter keeps · Esc discards the input".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        lines.push(Line::styled(
            "  a add · e edit · d delete · Enter applies · Esc cancels".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::styled(
            "  bare names are promoted to **/name — any depth, all engines".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    }
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .title(" excludes ")
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        parea,
    );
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
