//! P9: the day-scan picker — the automatic discovery scan (or a root
//! that is NOT a day dir itself) yields day dirs (`restore::scan`) and
//! offers them here. The ISO
//! front door: type the backup SSD's mount, pick a day from the results.
//!
//! House pattern: a centered, content-sized overlay that owns its key
//! block (run.rs) — ↑↓ move · Enter loads · `r` rescans · Esc/q closes.
//! Loading goes through the SAME path as the prompt (`restore_load_day`),
//! so a picked day lands with the full selection state.

use std::path::Path;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use keel_core::restore::scan::{scan_backups, FoundDay};
use crate::tui::buttons;
use crate::tui::modals::overlay;
use crate::tui::state::State;

use super::restore_load_day;

/// The open day-scan picker: what was scanned, what was found (newest
/// first — `scan_backups` sorts), and the cursor. `roots` carries every
/// scanned backup root (a single root for the prompt path, ALL discovered
/// roots for the discovery flow — e1); `from_discover` makes `r`
/// re-run the FULL discovery (including the auto-mount phase).
#[derive(Debug, Clone)]
pub(crate) struct RestoreScanPicker {
    pub(crate) roots: Vec<std::path::PathBuf>,
    pub(crate) from_discover: bool,
    pub(crate) days: Vec<FoundDay>,
    pub(crate) sel: usize,
}

/// Scan `root` and open the picker — a path that carries no
/// `manifest.yaml` itself. Zero results (or a failed scan) message the
/// reason; results open the picker.
pub(crate) fn scan_and_offer(st: &mut State, root: &Path) {
    match scan_backups(root) {
        Ok(days) if !days.is_empty() => {
            let n = days.len();
            st.restore_scan = Some(RestoreScanPicker {
                roots: vec![root.to_path_buf()],
                from_discover: false,
                days,
                sel: 0,
            });
            st.restore_prompt = None;
            st.msg = format!("scan found {n} day dir(s) — Enter loads · r rescans · Esc cancels");
        }
        Ok(_) => {
            st.msg = format!(
                "no keel day dirs under {} — type a day dir (the folder with manifest.yaml), or a root that holds days",
                root.display()
            );
        }
        Err(e) => {
            st.msg = format!("day scan failed: {e:#}");
        }
    }
}

/// ↑ on the open picker.
pub(crate) fn scan_up(st: &mut State) {
    if let Some(p) = st.restore_scan.as_mut() {
        p.sel = p.sel.saturating_sub(1);
    }
}

/// ↓ on the open picker (clamped to the last day).
pub(crate) fn scan_down(st: &mut State) {
    if let Some(p) = st.restore_scan.as_mut() {
        if p.sel + 1 < p.days.len() {
            p.sel += 1;
        }
    }
}

/// Enter on the open picker: load the selected day through the prompt's
/// own path. Success closes the picker; a failure (damaged manifest on
/// the picked day) keeps it open with the error in the message.
pub(crate) fn scan_enter(st: &mut State) {
    let Some(day_dir) = st
        .restore_scan
        .as_ref()
        .and_then(|p| p.days.get(p.sel))
        .map(|d| d.day_dir.clone())
    else {
        return;
    };
    let dir = day_dir.to_string_lossy().into_owned();
    if restore_load_day(st, &dir) {
        st.restore_scan = None;
    }
}

/// `r` on the open picker: re-scan (the SSD may have gained a day since
/// the scan). A discovery picker re-runs the FULL discovery (mounted
/// probe + auto-mount phase — fresh guards are held for the session);
/// a single-root picker re-scans that root. The cursor clamps to the new
/// result.
pub(crate) fn scan_rescan(st: &mut State) {
    let Some(p) = st.restore_scan.as_ref() else { return };
    if p.from_discover {
        match keel_core::restore::discover::discover() {
            Ok((roots, guards, _notes)) => {
                keel_core::restore::discover::hold_guards(guards);
                offer_days(st, roots);
            }
            Err(e) => st.msg = format!("rescan failed: {e:#}"),
        }
        return;
    }
    let roots = p.roots.clone();
    let mut days: Vec<FoundDay> = Vec::new();
    let mut failed: Option<anyhow::Error> = None;
    for root in &roots {
        match scan_backups(root) {
            Ok(mut d) => days.append(&mut d),
            Err(e) => failed = Some(e),
        }
    }
    match failed {
        Some(e) => st.msg = format!("rescan failed: {e:#}"),
        None => {
            days.sort_by(|a, b| {
                let ka = a.completed_utc.as_deref().unwrap_or("");
                let kb = b.completed_utc.as_deref().unwrap_or("");
                kb.cmp(ka).then_with(|| a.day_dir.cmp(&b.day_dir))
            });
            if days.is_empty() {
                st.restore_scan = None;
                st.msg = "rescan: no keel day dirs under the root(s) anymore".into();
            } else if let Some(p) = st.restore_scan.as_mut() {
                p.days = days;
                p.sel = p.sel.min(p.days.len() - 1);
                st.msg = "rescanned — day list refreshed".into();
            }
        }
    }
}

/// e1 (Kyo, 2026-12-19): `f` on the restore tab — FIND the backup roots
/// (mounted probe + root-only auto-mount of unmounted backup-device
/// partitions) and open the picker with every day dir found. The
/// auto-mount guards are held for the TUI's lifetime (normal quit tears
/// them down; signal/SIGKILL leaks fall to the next run's startup
/// sweep — Q③ posture). Zero days: message, no picker.
pub(crate) fn restore_find_backups(st: &mut State) {
    if st.restore_running {
        st.msg = "restore already running — Ctrl+C (or q) twice to interrupt".into();
        return;
    }
    st.msg = "searching for backup roots (mounted probe + auto-mount)…".into();
    match keel_core::restore::discover::discover() {
        Ok((roots, guards, _notes)) => {
            keel_core::restore::discover::hold_guards(guards);
            offer_days(st, roots);
        }
        Err(e) => {
            // Inc ④: a failed discovery lands on the same friendly
            // "connect + mount" panel (the reason rides in the msg line).
            st.restore_no_source = true;
            st.msg = format!("backup discovery failed: {e:#}");
        }
    }
}

/// Inc ④ (Kyo 12-21): restore mode is DAY-FIRST. Entering the mode from
/// the menu runs the discovery IMMEDIATELY — days found → the picker
/// opens on top; nothing found → the restore tab renders the friendly
/// "connect + mount the backup source" panel (`restore_no_source`).
/// A restore already running, or a day already loaded, keeps its state
/// untouched (no re-scan under the user's feet).
pub(crate) fn restore_enter_mode(st: &mut State) {
    if st.restore_running {
        return;
    }
    let day_loaded = st
        .restore
        .as_ref()
        .map(|rd| !rd.day.day_dir.as_os_str().is_empty())
        .unwrap_or(false);
    if day_loaded {
        st.restore_no_source = false;
        return;
    }
    restore_find_backups(st);
}

/// Flatten the discovered roots' days into the picker (newest first —
/// `discover_in` sorts per root AND by newest day; the flatten re-sorts
/// globally so interleaved roots interleave correctly). Zero days keeps
/// the prompt/message path (no empty picker).
fn offer_days(st: &mut State, roots: Vec<keel_core::restore::discover::DiscoveredRoot>) {
    let root_paths: Vec<std::path::PathBuf> = roots.iter().map(|r| r.root.clone()).collect();
    let mut days: Vec<FoundDay> = Vec::new();
    for r in &roots {
        days.extend(r.days.iter().cloned());
    }
    days.sort_by(|a, b| {
        let ka = a.completed_utc.as_deref().unwrap_or("");
        let kb = b.completed_utc.as_deref().unwrap_or("");
        kb.cmp(ka).then_with(|| a.day_dir.cmp(&b.day_dir))
    });
    if days.is_empty() {
        // Inc ④: the friendly "connect + mount" panel takes over the tab.
        st.restore_no_source = true;
        st.msg = "no keel day dirs found — connect the backup drive and press r (or d) to search again".into();
        return;
    }
    st.restore_no_source = false;
    let n = days.len();
    st.restore_scan = Some(RestoreScanPicker {
        roots: root_paths,
        from_discover: true,
        days,
        sel: 0,
    });
    st.restore_prompt = None;
    st.msg = format!("discovery found {n} day dir(s) — Enter loads · r rescans · Esc cancels");
}

/// Esc/q on the open picker: close it (the loaded day, if any, stays;
/// `r`/`d` re-run the automatic scan).
pub(crate) fn scan_close(st: &mut State) {
    st.restore_scan = None;
    st.msg = "day scan closed — press r (or d) to search again".into();
}

// ---- rendering ---------------------------------------------------------------

/// The open day-scan picker — centered, content-sized box (house pattern:
/// NOT a full-area box; `Block::style` restyles cells, it does not erase
/// what is underneath). Each day gets two lines: the metadata line and a
/// dim full path (nothing gets cut off — Kyo, 2026-12-17). A list taller
/// than the window scrolls around the cursor.
pub(crate) fn render_scan_picker(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    // Cloned (not borrowed) so the overlay-rect registration can take
    // `&mut st.hits` (Kyo 12-22: every modal swallows clicks outside its rect).
    let Some(p) = st.restore_scan.clone() else { return; };
    let w = area.width.saturating_sub(4).clamp(60, 110);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        format!(
            " {} day dir(s) under {} ",
            p.days.len(),
            if p.roots.len() == 1 {
                p.roots[0].display().to_string()
            } else {
                format!("{} root(s)", p.roots.len())
            }
        ),
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    let dim = Style::default().fg(Color::DarkGray);
    let sel_style = Style::default().bg(Color::Blue).fg(Color::White);
    for (i, d) in p.days.iter().enumerate() {
        let sel = i == p.sel;
        let mut base = if sel { sel_style } else { Style::default() };
        let state = match d.complete {
            Some(true) => "complete".to_string(),
            Some(false) => "INCOMPLETE".to_string(),
            None => "manifest unreadable".to_string(),
        };
        let sources = match d.source_count {
            Some(n) => format!("{n} source(s)"),
            None => "? sources".to_string(),
        };
        let meta = format!(
            " {:>2}. {} · {} · {} · {}",
            i + 1,
            d.completed_utc.as_deref().unwrap_or("?"),
            d.host.as_deref().unwrap_or("?"),
            state,
            sources
        );
        lines.push(Line::styled(meta, base));
        base = if sel { sel_style } else { dim };
        lines.push(Line::styled(format!("     {}", d.day_dir.display()), base));
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        " ↑↓ move · click a day to select",
        dim,
    ));

    // Bug 3b1e608-5 (Kyo): buttons, not just a hint line — the picker's
    // actions get real buttons (keys keep working in parallel). One row
    // fits the minimum width: 20 + 14 + 17 + 2×2 gaps = 55 ≤ 60.
    let btns = vec![
        buttons::BtnSpec::new("scan:load", "Load day", None).with_hint(" (enter)"),
        buttons::BtnSpec::new("scan:rescan", "Rescan", Some('r')),
        buttons::BtnSpec::new("scan:close", "Close", None).with_hint(" (esc/q)"),
    ];
    let bar_h = 3u16;

    // Window around the cursor when the list is taller than the box.
    let h = (lines.len() as u16 + bar_h + 2)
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
    // Border (2) + button bar; scroll so the selected day stays visible
    // (the selection sits at 2 + sel*2 within the content).
    let content_h = h.saturating_sub(2 + bar_h) as usize;
    let sel_line = 2 + p.sel.saturating_mul(2); // header line + blank + 2/day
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
            .title(" day scan ")
            .border_style(Style::default().fg(Color::Yellow)),
        visible,
        true,
        (0, 0),
    );

    // Day rows register as ScanDay (click-to-select — the contract's
    // SELECT half; both lines of a day hit-test together)…
    for i in 0..p.days.len() {
        let vis_idx = (1 + i * 2).saturating_sub(start);
        if vis_idx < content_h {
            crate::tui::mouse::register(
                &mut st.hits,
                buttons::RowKind::ScanDay,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("keel-scanpick-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn day(root: &Path, rel: &str, host: &str, completed: &str) -> std::path::PathBuf {
        let d = root.join(rel);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("manifest.yaml"),
            format!(
                "host: {host}\ncompleted_utc: {completed}\ncomplete: true\nentries:\n- name: root\n  source: /\n  category: os\n  kind: tree\n  methods: []\n"
            ),
        )
        .unwrap();
        d
    }

    /// Bug 3b1e608-5: the `scan:` button vocabulary — inert while the
    /// picker is closed, closes it when open (scan_close is hermetic;
    /// the load/rescan paths are covered by their own tests + field).
    #[test]
    fn scan_button_commands_are_guarded() {
        let root = fixture("btn");
        day(&root, "backups/2026-12-01/box", "box", "2026-12-01T10:00:00Z");
        let mut st = State::new(None);
        // Inert when the picker is closed.
        crate::tui::mouse::fire_command(&mut st, "scan:close");
        assert!(st.restore_scan.is_none());
        scan_and_offer(&mut st, &root);
        assert!(st.restore_scan.is_some());
        crate::tui::mouse::fire_command(&mut st, "scan:close");
        assert!(st.restore_scan.is_none(), "scan:close closes the picker");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn scan_and_offer_opens_the_picker() {
        let root = fixture("open");
        day(&root, "backups/2026-12-01/box", "box", "2026-12-01T10:00:00Z");
        day(&root, "backups/2026-12-02/box", "box", "2026-12-02T10:00:00Z");
        let mut st = State::new(None);
        st.restore_prompt = Some(super::super::RestorePrompt {
            title: "t".into(),
            chars: vec![],
            cursor: 0,
            purpose: super::super::RestorePurpose::Target(0),
        });
        scan_and_offer(&mut st, &root);
        let p = st.restore_scan.as_ref().expect("picker open");
        assert_eq!(p.days.len(), 2);
        assert_eq!(p.sel, 0);
        assert!(st.restore_prompt.is_none(), "prompt closes when the picker opens");
        assert!(st.msg.contains("2 day dir(s)"), "{}", st.msg);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn scan_and_offer_no_days_keeps_prompt_and_messages() {
        let root = fixture("empty");
        std::fs::create_dir_all(root.join("some/other/stuff")).unwrap();
        let mut st = State::new(None);
        st.restore_prompt = Some(super::super::RestorePrompt {
            title: "t".into(),
            chars: vec![],
            cursor: 0,
            purpose: super::super::RestorePurpose::Target(0),
        });
        scan_and_offer(&mut st, &root);
        assert!(st.restore_scan.is_none());
        assert!(st.restore_prompt.is_some(), "prompt stays open");
        assert!(st.msg.contains("no keel day dirs"), "{}", st.msg);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn cursor_moves_clamp_and_enter_loads() {
        let root = fixture("enter");
        let older = day(&root, "backups/2026-12-01/box", "box", "2026-12-01T10:00:00Z");
        day(&root, "backups/2026-12-02/box", "box", "2026-12-02T10:00:00Z");
        let mut st = State::new(None);
        scan_and_offer(&mut st, &root);
        scan_down(&mut st);
        assert_eq!(st.restore_scan.as_ref().unwrap().sel, 1);
        scan_down(&mut st);
        assert_eq!(st.restore_scan.as_ref().unwrap().sel, 1, "clamped at the end");
        scan_up(&mut st);
        scan_up(&mut st);
        assert_eq!(st.restore_scan.as_ref().unwrap().sel, 0, "clamped at the start");
        // Enter on the NEWEST (sel 0) loads that day and closes the picker.
        scan_enter(&mut st);
        assert!(st.restore_scan.is_none());
        let rd = st.restore.as_ref().expect("day loaded");
        assert_eq!(rd.day.day_dir, root.join("backups/2026-12-02/box"));
        assert_eq!(rd.day.host, "box");
        assert!(older.is_dir());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn enter_on_a_broken_day_keeps_the_picker_open() {
        let root = fixture("broken");
        let d = day(&root, "backups/2026-12-02/box", "box", "2026-12-02T10:00:00Z");
        std::fs::write(d.join("manifest.yaml"), "host: [not yaml").unwrap();
        let mut st = State::new(None);
        scan_and_offer(&mut st, &root);
        assert_eq!(st.restore_scan.as_ref().unwrap().days.len(), 1, "broken manifest still lists");
        scan_enter(&mut st);
        assert!(st.restore_scan.is_some(), "picker stays open on a failed load");
        assert!(st.restore.is_none());
        assert!(st.msg.contains("not a keel day dir") || st.msg.contains("parsing"), "{}", st.msg);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rescan_refreshes_and_clamps() {
        let root = fixture("rescan");
        day(&root, "backups/2026-12-02/box", "box", "2026-12-02T10:00:00Z");
        let mut st = State::new(None);
        scan_and_offer(&mut st, &root);
        scan_down(&mut st); // no-op (one day)
        // a new day lands on the SSD
        day(&root, "backups/2026-12-03/box", "box", "2026-12-03T10:00:00Z");
        scan_rescan(&mut st);
        let p = st.restore_scan.as_ref().unwrap();
        assert_eq!(p.days.len(), 2);
        assert_eq!(p.days[0].completed_utc.as_deref(), Some("2026-12-03T10:00:00Z"));
        assert_eq!(p.sel, 0, "sel clamps into the new list");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn close_clears_the_picker() {
        let root = fixture("close");
        day(&root, "backups/2026-12-02/box", "box", "2026-12-02T10:00:00Z");
        let mut st = State::new(None);
        scan_and_offer(&mut st, &root);
        scan_close(&mut st);
        assert!(st.restore_scan.is_none());
        // Inc ④: the retry key is now `r` (re-runs discovery).
        assert!(st.msg.contains("press r"), "{}", st.msg);
        std::fs::remove_dir_all(&root).ok();
    }

    /// e1: the discovery picker flattens multiple roots, sorts globally
    /// newest-first, and marks itself from_discover (so `r` re-runs the
    /// full discovery instead of re-scanning one root).
    #[test]
    fn offer_days_flattens_multi_root_and_sorts() {
        use keel_core::restore::discover::DiscoveredRoot;
        let a = fixture("discA");
        let b = fixture("discB");
        let mk = |root: &Path, rel: &str, completed: &str| keel_core::restore::scan::FoundDay {
            day_dir: root.join(rel),
            host: Some("box".into()),
            completed_utc: Some(completed.into()),
            complete: Some(true),
            source_count: Some(1),
        };
        let roots = vec![
            DiscoveredRoot { root: a.clone(), days: vec![mk(&a, "backups/2026-12-17/box", "2026-12-17T10:00:00Z")], auto_mounted: false },
            DiscoveredRoot { root: b.clone(), days: vec![mk(&b, "backups/2026-12-18/box", "2026-12-18T10:00:00Z")], auto_mounted: true },
        ];
        let mut st = State::new(None);
        offer_days(&mut st, roots);
        let p = st.restore_scan.as_ref().expect("picker open");
        assert_eq!(p.days.len(), 2);
        assert_eq!(p.days[0].completed_utc.as_deref(), Some("2026-12-18T10:00:00Z"), "global newest-first across roots");
        assert_eq!(p.roots.len(), 2);
        assert!(p.from_discover);
        assert!(st.msg.contains("discovery found 2"), "{}", st.msg);
        std::fs::remove_dir_all(&a).ok();
        std::fs::remove_dir_all(&b).ok();
    }

    /// e1: zero discovered days → no picker, actionable message.
    #[test]
    fn offer_days_zero_keeps_no_picker() {
        let mut st = State::new(None);
        offer_days(&mut st, vec![]);
        assert!(st.restore_scan.is_none());
        assert!(st.msg.contains("no keel day dirs"), "{}", st.msg);
    }
}
