//! The offline source picker UI: picker state, the open/close/rescan/move
//! actions, the error dialog, the centered overlay render, and the key
//! layer. Split out of the monolithic offline.rs (refactor phase 1,
//! 2026-12-25).


use crossterm::event::KeyCode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use keel_core::engine::human;
use crate::tui::buttons;
use crate::tui::modals::overlay;
use crate::tui::state::State;

use super::disks::{fetch_source_disks, filter_mounted_disks, OfflineSource};
use super::mount::mount_and_remap;

/// The open offline source picker: candidate disks (lsblk order) +
/// the cursor.
#[derive(Debug, Clone)]
pub(crate) struct OfflineSourcePicker {
    pub(crate) disks: Vec<OfflineSource>,
    pub(crate) sel: usize,
    /// The live-env reason that opened the picker (shown in the header).
    pub(crate) reason: String,
}

/// `y` on the start confirm in a LIVE env (with no offline source yet):
/// enumerate unmounted filesystem partitions and open the picker.
pub(crate) fn open_source_picker(st: &mut State) {
    match fetch_source_disks() {
        Ok(disks) if !disks.is_empty() => {
            let (disks, skipped) = filter_mounted_disks(disks);
            if disks.is_empty() {
                st.msg = format!(
                    "{} already mounted as an offline source — nothing else to pick; cancel (esc/q) to stay on it",
                    skipped.join(", ")
                );
                return;
            }
            let reason = crate::tui::restoretab::disks::live_env_reason()
                .unwrap_or_else(|| "live environment".into());
            let n = disks.len();
            st.offline_picker = Some(OfflineSourcePicker { disks, sel: 0, reason });
            st.msg = format!(
                "live environment detected — pick the disk to back up ({n} found){}; Enter mounts its filesystem ro + remaps the plan",
                if skipped.is_empty() {
                    String::new()
                } else {
                    format!(" — {} already mounted, cancel stays on it", skipped.join(", "))
                }
            );
        }
        Ok(_) => {
            st.msg = "no unmounted filesystem partitions found — mount the installed system's partition first (or its root is already mounted)".into();
        }
        Err(e) => {
            st.msg = format!("offline source scan failed: {e:#}");
            offline_err_dialog(
                st,
                "offline source scan failed",
                &e,
                "No disk was scanned — the picker stays closed; retry (y) or mount the source's partition manually.",
            );
        }
    }
}

pub(crate) fn offline_up(st: &mut State) {
    if let Some(p) = st.offline_picker.as_mut() {
        if p.sel > 0 {
            p.sel -= 1;
        }
    }
}

pub(crate) fn offline_down(st: &mut State) {
    if let Some(p) = st.offline_picker.as_mut() {
        p.sel = (p.sel + 1).min(p.disks.len().saturating_sub(1));
    }
}

/// `r`: re-run the partition scan (the cursor clamps to the new list).
pub(crate) fn offline_rescan(st: &mut State) {
    match fetch_source_disks() {
        Ok(disks) if !disks.is_empty() => {
            let (disks, skipped) = filter_mounted_disks(disks);
            if disks.is_empty() {
                st.msg = format!(
                    "rescan: {} already mounted as an offline source — the list is unchanged",
                    skipped.join(", ")
                );
                return;
            }
            let n = disks.len();
            if let Some(p) = st.offline_picker.as_mut() {
                p.sel = p.sel.min(n.saturating_sub(1));
                p.disks = disks;
            }
            st.msg = format!(
                "rescanned — {n} disk(s){}",
                if skipped.is_empty() {
                    String::new()
                } else {
                    format!(" ({} already mounted — not listed)", skipped.join(", "))
                }
            );
        }
        Ok(_) => st.msg = "rescan found no unmounted partitions — the list is unchanged".into(),
        Err(e) => {
            st.msg = format!("rescan failed: {e:#}");
            offline_err_dialog(
                st,
                "rescan failed",
                &e,
                "The picker stays open with the previous list — retry (r) or cancel (esc/q).",
            );
        }
    }
}

/// Esc/q: close the picker. The start confirm stays armed — `y` reopens
/// the picker, `n`/Esc cancels the start.
pub(crate) fn offline_close(st: &mut State) {
    st.offline_picker = None;
    st.msg = "offline source picker closed — y reopens it, n cancels the start".into();
}

/// Kyo 2026-12-22: an error during an overlay operation must surface as a
/// modal ON TOP of the open overlay — a status-bar line under the picker
/// is easy to miss. The dialog registers its rect with the click guard
/// like every other modal; OK (or Esc) closes it and the overlay
/// underneath stays open, as the message promises.
fn offline_err_dialog(st: &mut State, title: &str, e: &anyhow::Error, hint: &str) {
    let mut body: Vec<String> = crate::tui::render::wrap(&format!("{e:#}"), 84);
    body.push(String::new());
    body.push(hint.to_string());
    crate::tui::dialogs::open(
        st,
        crate::tui::dialogs::DialogState::confirm(title, &body, &[("OK", "close")]),
    );
}

/// Enter: mount the picked partition read-only, remap the plan's tree
/// sources onto it, rebuild the plan. The mount guard is held ONLY after
/// a successful rebuild — any failure tears the mount down (guard drop)
/// and the picker stays open with the reason in the message.
pub(crate) fn offline_pick_enter(st: &mut State) {
    let Some(c) = st
        .offline_picker
        .as_ref()
        .and_then(|p| p.disks.get(p.sel))
        .cloned()
    else {
        return;
    };
    match mount_and_remap(st, &c) {
        Ok(warn) => {
            st.offline_picker = None;
            // Read the record back (the persistent "offline mode is on"
            // state — the fields are what a future status indicator shows).
            if let Some(m) = st.offline_mount.as_ref() {
                let esp_note = m.esp.as_ref().map(|e| {
                    format!(
                        " · ESP {} captured from {}{}",
                        e.dev.display(),
                        e.mnt.display(),
                        e.live.as_deref()
                            .map(|l| format!(" (live {l})"))
                            .unwrap_or_default()
                    )
                });
                st.msg = format!(
                    "offline source {} mounted at {} — plan rebuilt against the offline source (see the plan tab); y starts the backup{}{}",
                    m.dev.display(),
                    m.mnt.display(),
                    esp_note.unwrap_or_default(),
                    warn.map(|w| format!(" · {w}")).unwrap_or_default()
                );
            }
        }
        Err(e) => {
            st.msg = format!("offline source failed: {e:#} — picker stays open");
            offline_err_dialog(
                st,
                "offline source failed",
                &e,
                "The picker stays open — fix the problem, pick another disk, or cancel (esc/q).",
            );
        }
    }
}

/// The open offline source picker — centered, content-sized box (house
/// pattern: NOT a full-area box). Rows: name · fstype · label · size.
/// Buttons: Mount + remap / Rescan / Cancel (keys keep working in
/// parallel — Kyo's buttons-everywhere directive).
pub(crate) fn render_offline_picker(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    let Some(p) = st.offline_picker.as_ref() else { return; };
    let w = area.width.saturating_sub(4).clamp(60, 110);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " LIVE ENVIRONMENT — pick the offline source ",
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::styled(
        format!(" ({})", p.reason),
        Style::default().fg(Color::DarkGray),
    ));
    lines.push(Line::from(Span::raw("")));
    let dim = Style::default().fg(Color::DarkGray);
    let sel_style = Style::default().bg(Color::Blue).fg(Color::White);
    for (i, d) in p.disks.iter().enumerate() {
        let base = if i == p.sel { sel_style } else { Style::default() };
        let size = if d.part.size_bytes > 0 {
            format!(" · {}", human(d.part.size_bytes))
        } else {
            String::new()
        };
        let model = if d.model.is_empty() {
            String::new()
        } else {
            format!(" · {}", d.model)
        };
        // Line 1: the DISK (Kyo 1aaca6d#B2 — rows are disks now).
        lines.push(Line::styled(format!(" {}{}{}", d.disk, size, model), base));
        // Line 2: the partition that will mount (the disk's largest fs).
        let label = if d.part.label.is_empty() {
            String::new()
        } else {
            format!(" \"{}\"", d.part.label)
        };
        let psize = if d.part.size_bytes > 0 {
            format!(" · {}", human(d.part.size_bytes))
        } else {
            String::new()
        };
        lines.push(Line::styled(
            format!(
                "     {} · {}{}{}",
                d.part.dev.display(),
                d.part.fstype,
                label,
                psize
            ),
            if i == p.sel { sel_style } else { dim },
        ));
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        " ↑↓ move · the disk's largest filesystem partition mounts READ-ONLY; tree sources remap onto it",
        dim,
    ));

    // Bug 3b1e608-2: buttons (keys in parallel). One flex row: 18 + 14 +
    // 18 + 2×2 gaps = 54 ≤ 60 min width.
    let btns = vec![
        buttons::BtnSpec::new("off:mount", "Mount", None).with_hint(" (enter)"),
        buttons::BtnSpec::new("off:rescan", "Rescan", Some('r')),
        buttons::BtnSpec::new("off:cancel", "Cancel", None).with_hint(" (esc/q)"),
    ];
    let bar_h = 3u16;

    let h = (lines.len() as u16 + bar_h + 2)
        .min(area.height.saturating_sub(2))
        .max(7);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed
    // while the picker is open — the plan-view buttons behind it (New,
    // Source, …) must not fire through the overlay.
    st.hits.overlay_rects.push(parea);
    let content_h = h.saturating_sub(2 + bar_h) as usize;
    // Rows sit at 3 + i*2 within the content (header, reason, blank).
    let sel_line = 3 + p.sel.saturating_mul(2);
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
            .title(" offline source ")
            .border_style(Style::default().fg(Color::Yellow)),
        visible,
        true,
        (0, 0),
    );

    // Day-style rows register as OfflineDisk (click-to-select; both lines
    // of a partition hit-test together)…
    for i in 0..p.disks.len() {
        let vis_idx = (3 + i * 2).saturating_sub(start);
        if vis_idx < content_h {
            crate::tui::mouse::register(
                &mut st.hits,
                buttons::RowKind::OfflineDisk,
                i,
                ratatui::layout::Rect {
                    x: parea.x + 1,
                    y: parea.y + 1 + vis_idx as u16,
                    width: w.saturating_sub(2),
                    height: 2,
                },
            );
        }
    }
    // …and the buttons below fire them (click-release inside).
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

/// The offline source picker swallows its own keys — ↑↓ move · Enter
/// mounts + remaps · r rescans · Esc/q closes (house pattern: the overlay
/// owns its key block). Sits above the confirm layer: it only ever opens
/// from the start confirm in a live environment.
pub(crate) fn key_offline(st: &mut State, ev: crossterm::event::KeyEvent) -> bool {
    if st.offline_picker.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Up => offline_up(st),
        KeyCode::Down => offline_down(st),
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => offline_pick_enter(st),
        KeyCode::Char('r') | KeyCode::Char('R') => offline_rescan(st),
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => offline_close(st),
        _ => {}
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_core::restore::discover::MountCandidate;
    use crate::tui::state::State;

    #[test]
    fn picker_open_close_roundtrip() {
        // Hermetic: no lsblk/mount here — the state machine only.
        let mut st = State::new(None);
        assert!(st.offline_picker.is_none());
        st.offline_picker = Some(OfflineSourcePicker {
            disks: vec![OfflineSource {
                disk: "sda".into(),
                model: String::new(),
                part: MountCandidate {
                    dev: "/dev/sda2".into(),
                    name: "sda2".into(),
                    fstype: "ext4".into(),
                    label: "root".into(),
                    size_bytes: 1000,
                },
            }],
            sel: 0,
            reason: "test".into(),
        });
        offline_down(&mut st);
        assert_eq!(st.offline_picker.as_ref().unwrap().sel, 0); // clamped: one disk
        // The guarded mouse vocabulary: inert when closed, closes when open.
        crate::tui::mouse::fire_command(&mut st, "off:cancel");
        assert!(st.offline_picker.is_none(), "off:cancel closes the picker");
        crate::tui::mouse::fire_command(&mut st, "off:mount");
        assert!(st.offline_picker.is_none(), "off:mount inert when closed");
    }

}
