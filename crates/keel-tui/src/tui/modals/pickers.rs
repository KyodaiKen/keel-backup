//! The selection overlays: the destination picker
//! ([`render_picker`], #5b) and the profile switcher
//! ([`render_switcher`], #18) — buttons + click-to-select rows, the
//! "buttons everywhere" contract — plus [`cand_kind`], the candidate-kind
//! name for the picker preview line. Split out of the monolithic
//! tui/modals.rs (refactor phase 1, 2026-12-25).

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use keel_core::detect;
use keel_core::engine::human;
use keel_core::profile::DestinationCandidate;
use crate::tui::profiles::cand_desc;
use crate::tui::buttons::{self, BtnSpec};
use super::overlay;
use crate::tui::state::State;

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
                keel_core::detect::BlockDev {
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
                keel_core::detect::BlockDev {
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
                keel_core::profile::ProfileEntry {
                    name: "default".into(),
                    path: "/tmp/keel-tui-test/profile.yaml".into(),
                    is_default: true,
                },
                keel_core::profile::ProfileEntry {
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

}
