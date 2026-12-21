//! The greeting menu (TUI rework 2026-12-21, concept §Greeting menu):
//! the ROOT screen — shown at startup in ALL environments (installed /
//! live ISO / portable) and reachable again via ESC from any idle mode
//! screen (wrong-entry recovery).
//!
//! Entries are re-evaluated at EVERY display (the Install→Uninstall swap
//! happens live). Install greys out on a live environment (conservative:
//! only positive persistence evidence would enable it — best-effort
//! detection lands with the install increment). Navigation clues at the
//! bottom are real CLICKABLE BUTTONS (the concept's big directive), and
//! every entry row is click-to-select (mouse contract).

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use crate::tui::buttons::{button_width, wrap_buttons, BtnSpec};
use crate::tui::modals::overlay;
use crate::tui::state::{scope_tabs, State, TabScope};

/// Where `keel install` puts the binary (concept entry 1).
pub(crate) const BIN_PATH: &str = "/usr/local/bin/keel";
/// The .desktop id — deliberately unmistakable (OBS flatpak-shadowing
/// lesson, 2026-12-10: a generic id got shadowed by a Flatpak export).
pub(crate) const DESKTOP_ID: &str = "dev.keel.KeelBackup";

/// The user .desktop entry path (None only when $HOME is unset).
pub(crate) fn desktop_path() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|h| {
        std::path::PathBuf::from(h)
            .join(".local/share/applications")
            .join(format!("{DESKTOP_ID}.desktop"))
    })
}

/// What's on disk, right now — drives which entries exist (Uninstall only
/// when BOTH pieces are there, Repair only when exactly ONE is).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallState {
    Installed,
    /// Exactly one of binary / .desktop detected.
    Partial,
    Missing,
}

pub(crate) fn install_state() -> InstallState {
    let bin = std::path::Path::new(BIN_PATH).exists();
    let desk = desktop_path().map(|p| p.exists()).unwrap_or(false);
    match (bin, desk) {
        (true, true) => InstallState::Installed,
        (true, false) | (false, true) => InstallState::Partial,
        (false, false) => InstallState::Missing,
    }
}

/// One menu row: the action id, its label, a hint line, and whether it's
/// currently actionable (greyed entries stay visible but inert — the
/// concept shows Install greyed with the live-environment reason).
#[derive(Debug, Clone)]
pub(crate) struct MenuEntry {
    pub(crate) cmd: String,
    pub(crate) label: String,
    pub(crate) hint: String,
    pub(crate) enabled: bool,
}

/// The greeting menu state: entries + cursor + first visible content line
/// (the hint lines made entries multi-line, so the modal scrolls on tiny
/// terminals). Rebuilt fresh every time it opens (`MenuState::new` re-
/// probes install state — the concept requires re-evaluation at EVERY
/// display).
#[derive(Debug, Clone)]
pub(crate) struct MenuState {
    pub(crate) entries: Vec<MenuEntry>,
    pub(crate) sel: usize,
    pub(crate) scroll: usize,
}

impl MenuState {
    pub(crate) fn new() -> Self {
        let live = crate::tui::restoretab::disks::live_env_reason();
        let install = install_state();

        let mut entries = Vec::new();

        // 1. Install — greyed on live (conservative default; the hint says
        //    why). Already-installed systems get the re-copy framing.
        let (enabled, hint) = match &live {
            Some(reason) => (
                false,
                format!("live environment — installation won't be persistent ({reason})"),
            ),
            None => (
                true,
                match install {
                    InstallState::Installed => "re-copies the binary + regenerates the .desktop entry (asks for root)".to_string(),
                    InstallState::Partial => "re-copies / re-generates the missing piece (asks for root)".to_string(),
                    InstallState::Missing => "copies keel to /usr/local/bin + creates the app-drawer entry (asks for root)".to_string(),
                },
            ),
        };
        entries.push(MenuEntry {
            cmd: "install".into(),
            label: "Install Keel on my system".into(),
            hint,
            enabled,
        });

        // 2-5. The standing entries (always available).
        entries.push(MenuEntry {
            cmd: "manage".into(),
            label: "Manage backup plans".into(),
            hint: "list, create, edit and remove plans".into(),
            enabled: true,
        });
        entries.push(MenuEntry {
            cmd: "start".into(),
            label: "Start a Backup based on a plan".into(),
            hint: "pick a plan and run it".into(),
            enabled: true,
        });
        entries.push(MenuEntry {
            cmd: "restore".into(),
            label: "Restore a backup".into(),
            hint: "connect the backup media — day picker first".into(),
            enabled: true,
        });
        entries.push(MenuEntry {
            cmd: "browse".into(),
            label: "Browse through a backup".into(),
            hint: "pick a day and browse the files (btrfs-send days may need temporary-restore room)".into(),
            enabled: true,
        });

        // 6. Uninstall — ONLY when both pieces are detected.
        if install == InstallState::Installed {
            entries.push(MenuEntry {
                cmd: "uninstall".into(),
                label: "Uninstall Keel from my system".into(),
                hint: "removes binary + .desktop and refreshes the app drawer".into(),
                enabled: true,
            });
        }

        // 7. Repair — shown when exactly ONE of binary/.desktop is there.
        if install == InstallState::Partial {
            entries.push(MenuEntry {
                cmd: "repair".into(),
                label: "Repair Keel installation".into(),
                hint: "re-copies / re-generates the missing piece".into(),
                enabled: true,
            });
        }

        // 8. Quit — always.
        entries.push(MenuEntry {
            cmd: "quit".into(),
            label: "Quit".into(),
            hint: "exit keel".into(),
            enabled: true,
        });

        MenuState { entries, sel: 0, scroll: 0 }
    }
}

/// Open (or re-open) the greeting menu — fresh probe every time.
pub(crate) fn open(st: &mut State) {
    st.menu = Some(MenuState::new());
}

/// Kyo 1aaca6d#B1: the offline source picker opens when the menu's
/// Manage/Start entries fire in a LIVE environment — and only when no
/// offline source is mounted yet (re-entering a mode keeps the mount).
/// The startup open was retired: it covered the greeting menu with keys
/// going to the invisible picker underneath.
fn maybe_open_offline_source(st: &mut State) {
    if st.offline_mount.is_none()
        && crate::tui::restoretab::disks::live_env_reason().is_some()
    {
        crate::tui::offline::open_source_picker(st);
    }
}

/// Click-to-select: move the cursor to entry `idx` (no action).
pub(crate) fn menu_select(st: &mut State, idx: usize) {
    if let Some(m) = st.menu.as_mut() {
        if idx < m.entries.len() {
            m.sel = idx;
        }
    }
}

/// Keyboard cursor move (clamped at both ends).
pub(crate) fn menu_move(st: &mut State, delta: isize) {
    if let Some(m) = st.menu.as_mut() {
        let n = m.entries.len() as isize;
        if n == 0 {
            return;
        }
        m.sel = (m.sel as isize + delta).clamp(0, n - 1) as usize;
    }
}

/// Fire the entry under the cursor (Enter / the Select button).
pub(crate) fn activate_current(st: &mut State) {
    let idx = st.menu.as_ref().map(|m| m.sel).unwrap_or(usize::MAX);
    activate_index(st, idx);
}

/// Fire the Quit entry (the menu's Quit button / q / Esc at the root).
pub(crate) fn activate_quit(st: &mut State) {
    let idx = st
        .menu
        .as_ref()
        .and_then(|m| m.entries.iter().position(|e| e.cmd == "quit"));
    match idx {
        Some(i) => activate_index(st, i),
        // No menu open (defensive) — quit anyway.
        None => st.quit_requested = true,
    }
}

/// Fire entry `idx`. Disabled entries answer with their hint instead of
/// acting (the greyed Install on a live ISO explains itself).
pub(crate) fn activate_index(st: &mut State, idx: usize) {
    let Some(entry) = st.menu.as_ref().and_then(|m| m.entries.get(idx)) else {
        return;
    };
    if !entry.enabled {
        st.msg = format!("unavailable — {}", entry.hint);
        return;
    }
    // Clone what the action needs before mutating state.
    let cmd = entry.cmd.clone();
    match cmd.as_str() {
        // Inc ⑤: confirm dialog OVER the menu (render.rs draws the dialog
        // on top); the chosen button arms `pending_install` +
        // `install_elevate` (dialogs.rs vocab) — run_loop then hands the
        // terminal to `sudo -v` and performs the op after auth.
        "install" => crate::tui::install::confirm_install(st, false),
        "repair" => crate::tui::install::confirm_install(st, true),
        "uninstall" => crate::tui::install::confirm_uninstall(st),
        // Kyo 14:14: the selection also scopes the tab bar — only the
        // tabs relevant to the chosen flow show from here on.
        "manage" => {
            st.menu = None;
            st.tab_scope = TabScope::Plans;
            // ③ (concept 2026-12-21): manage lands directly in the
            // consolidated plan+options view in Manage mode — no switcher
            // first ([Switch (p)] is a button/`p` inside the view).
            st.pv_mode = crate::tui::planview::PvMode::Manage;
            st.tab = 1;
            // Kyo 1aaca6d#B1: the offline source picker opens HERE in a
            // live environment (not at startup — that covered the greeting
            // menu). Both plan flows need the source mounted first.
            maybe_open_offline_source(st);
        }
        "start" => {
            st.menu = None;
            st.tab_scope = TabScope::Backup;
            // ③: start lands in the SAME view in Run mode — the ▶ Run
            // action lives right there (confirm + elevation on the log).
            st.pv_mode = crate::tui::planview::PvMode::Run;
            st.tab = 1;
            maybe_open_offline_source(st);
        }
        "restore" => {
            st.menu = None;
            st.tab_scope = TabScope::Restore;
            st.tab = scope_tabs(TabScope::Restore)[0];
            // Inc ④ (Kyo 12-21): DAY-FIRST — entering the mode runs the
            // discovery immediately: days found → picker opens; nothing
            // found → the friendly "connect + mount" panel on the tab.
            crate::tui::restoretab::scanpicker::restore_enter_mode(st);
        }
        "browse" => {
            st.menu = None;
            st.tab_scope = TabScope::Restore;
            st.tab = scope_tabs(TabScope::Restore)[0];
            st.msg = "connect the backup media, pick a day — Browse opens the file view".into();
            // Inc ④: same day-first entry as Restore.
            crate::tui::restoretab::scanpicker::restore_enter_mode(st);
        }
        "quit" => {
            // Inc ⑥: while a run is active the abort modal guards the
            // menu's Quit too (quitting would SIGPIPE the child mid-run).
            let restore = st.restore_running;
            if st.running || restore {
                crate::tui::dialogs::open_running_guard(st, restore);
                return;
            }
            // Unsaved-changes guard (Kyo 15:32): the menu's Quit must not
            // bypass the same modal the ESC path shows — quitting used to
            // drop unsaved edits silently (quit_requested skipped every
            // guard). The dialog opens OVER the menu; its save/discard
            // choices quit, Cancel stays.
            if st.profile_dirty && st.profile_edited {
                crate::tui::planview::pv_esc_guard(st, "quit");
            } else {
                st.menu = None;
                st.quit_requested = true;
            }
        }
        other => st.msg = format!("menu action `{other}` unknown"),
    }
}

/// Render the greeting menu as a full-screen-rooted modal: banner title,
/// entry rows (click-to-select), and the button bar below (the concept's
/// "navigation clues = real clickable buttons").
///
/// Kyo 14:14: each entry's description gets its OWN word-wrapped line
/// under the label (never truncated), so entries are multi-line blocks —
/// the row hit-rect covers the whole block, and the modal scrolls on tiny
/// terminals (the cursor entry is always kept visible).
pub(crate) fn render_menu(f: &mut Frame, st: &mut State, area: Rect) {
    let Some(m) = st.menu.as_ref() else { return };

    // Button bar: Select (fires the cursor entry) + Quit. Flex-wrapped.
    let btns = vec![
        BtnSpec::new("menu:enter", "Select", None).with_hint(" (enter)"),
        BtnSpec::new("menu:quit", "Quit", Some('q')),
    ];
    let inner_w = area.width.saturating_sub(8).clamp(40, 94);
    let widths: Vec<u16> = btns.iter().map(|b| button_width(&b.text())).collect();
    let bar_rows = wrap_buttons(&widths, inner_w).len().max(1);
    let bar_h = (bar_rows as u16) * 3 + bar_rows.saturating_sub(1) as u16;

    // Per-entry content: the label line + the word-wrapped hint lines.
    let hint_w = (inner_w as usize).saturating_sub(4).max(8); // 4-col indent
    let hint_lines: Vec<Vec<String>> = m
        .entries
        .iter()
        .map(|e| {
            if e.hint.is_empty() {
                Vec::new()
            } else {
                crate::tui::render::wrap(&e.hint, hint_w)
            }
        })
        .collect();
    let block_lines: Vec<usize> = hint_lines.iter().map(|h| h.len() + 1).collect();
    let content_h: usize = block_lines.iter().sum();

    // Scroll window: the selected entry's block must be fully visible.
    let mw = inner_w + 2;
    let max_mh = area.height.saturating_sub(2);
    let want_mh = content_h as u16 + 1 + bar_h + 2;
    let mh = want_mh.min(max_mh).max(5);
    let visible_h = (mh as usize).saturating_sub(2 + 1 + bar_h as usize);
    let mut scroll = m.scroll.min(content_h.saturating_sub(1));
    let mut sel_start = 0;
    for (i, &bl) in block_lines.iter().enumerate() {
        if i == m.sel {
            break;
        }
        sel_start += bl;
    }
    let sel_end = sel_start + block_lines.get(m.sel).copied().unwrap_or(1) - 1;
    if sel_start < scroll {
        scroll = sel_start;
    }
    if visible_h > 0 && sel_end >= scroll + visible_h {
        scroll = sel_end + 1 - visible_h;
    }
    scroll = scroll.min(content_h.saturating_sub(visible_h.max(1)));

    let parea = Rect {
        x: area.x + area.width.saturating_sub(mw) / 2,
        y: area.y + area.height.saturating_sub(mh) / 2,
        width: mw,
        height: mh,
    };
    if parea.width < 10 || parea.height < 5 {
        return; // terminal too small — nothing sane to draw
    }

    // Content lines: label (marker + selection style) + hint lines
    // (indented, white — Kyo 12-17: hints readable, never DarkGray).
    let maxw = (mw - 4) as usize; // borders + marker slack
    let mut lines: Vec<Line> = Vec::new();
    for (i, e) in m.entries.iter().enumerate() {
        let marker = if i == m.sel { " > " } else { "   " };
        let mut label = format!("{marker}{}", e.label);
        if label.chars().count() > maxw {
            label = label.chars().take(maxw.saturating_sub(1)).collect::<String>() + "…";
        }
        let label_style = if !e.enabled {
            Style::default().fg(Color::DarkGray)
        } else if i == m.sel {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD)
        };
        lines.push(Line::from(Span::styled(label, label_style)));
        let hint_style = if !e.enabled {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().fg(Color::White)
        };
        for h in &hint_lines[i] {
            lines.push(Line::from(Span::styled(format!("    {h}"), hint_style)));
        }
    }

    // Persist the scroll window (last use of the `m` borrow is above —
    // NLL lets this mutable borrow through here).
    if let Some(mm) = st.menu.as_mut() {
        mm.scroll = scroll;
    }

    let block = Block::bordered().title(format!(
        " KEEL BACKUP SUITE {} ",
        env!("CARGO_PKG_VERSION")
    ));
    overlay(f, parea, block, lines, false, (0, scroll as u16));

    // Register the entry rows (click-to-select) — each row covers its
    // WHOLE block (label + hints), clipped to the visible window.
    let mut abs = 0;
    for (i, &bl) in block_lines.iter().enumerate() {
        let start = abs;
        let end = abs + bl;
        abs = end;
        if end <= scroll || start >= scroll + visible_h {
            continue; // fully outside the window
        }
        let top = start.max(scroll) - scroll;
        let bottom = end.min(scroll + visible_h) - scroll;
        crate::tui::mouse::register(
            &mut st.hits,
            crate::tui::buttons::RowKind::MenuEntry,
            i,
            Rect {
                x: parea.x + 1,
                y: parea.y + 1 + top as u16,
                width: mw - 2,
                height: (bottom - top) as u16,
            },
        );
    }

    // Button bar inside the modal (it clears its own rows — transparency
    // rule), positioned below the (possibly scrolled) content window.
    let pressed = st.hits.pressed.clone();
    let hover = st.hits.hover.clone();
    crate::tui::buttons::draw_button_bar(
        f,
        &mut st.hits,
        Rect {
            x: parea.x + 1,
            y: parea.y + mh - bar_h - 1,
            width: mw - 2,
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

    #[test]
    fn entry_order_and_quit_always_present() {
        let m = MenuState::new();
        assert_eq!(m.entries.first().unwrap().cmd, "install");
        assert_eq!(m.entries.last().unwrap().cmd, "quit");
        let cmds: Vec<&str> = m.entries.iter().map(|e| e.cmd.as_str()).collect();
        // The standing five come in concept order.
        assert_eq!(
            &cmds[..5],
            ["install", "manage", "start", "restore", "browse"]
        );
        // Uninstall/Repair are conditional — at most one shows at a time
        // on THIS machine (both-or-one detection is exclusive by
        // construction: Installed ⇒ uninstall only, Partial ⇒ repair only).
        assert!(cmds.contains(&"quit"));
        let uninstall = cmds.iter().filter(|c| **c == "uninstall").count();
        let repair = cmds.iter().filter(|c| **c == "repair").count();
        assert!(uninstall + repair <= 1, "uninstall/repair are mutually exclusive: {cmds:?}");
    }

    #[test]
    fn install_state_matches_disk() {
        let s = install_state();
        let bin = std::path::Path::new(BIN_PATH).exists();
        let desk = desktop_path().map(|p| p.exists()).unwrap_or(false);
        let expect = match (bin, desk) {
            (true, true) => InstallState::Installed,
            (true, false) | (false, true) => InstallState::Partial,
            (false, false) => InstallState::Missing,
        };
        assert_eq!(s, expect);
    }

    #[test]
    fn menu_move_clamps() {
        let mut st = State::new(None);
        st.menu = Some(MenuState::new());
        let n = st.menu.as_ref().unwrap().entries.len();
        menu_move(&mut st, -(n as isize) - 5);
        assert_eq!(st.menu.as_ref().unwrap().sel, 0);
        menu_move(&mut st, (n as isize) + 5);
        assert_eq!(st.menu.as_ref().unwrap().sel, n - 1);
        menu_select(&mut st, 2);
        assert_eq!(st.menu.as_ref().unwrap().sel, 2);
        menu_select(&mut st, usize::MAX);
        assert_eq!(st.menu.as_ref().unwrap().sel, 2, "OOB select is a no-op");
    }

    #[test]
    fn quit_entry_sets_flag_and_closes_menu() {
        let mut st = State::new(None);
        st.menu = Some(MenuState::new());
        activate_quit(&mut st);
        assert!(st.quit_requested);
        assert!(st.menu.is_none());
    }

    /// Kyo 15:32: the menu's Quit must not bypass the unsaved-changes
    /// guard — dirty+edited opens the save/discard/cancel modal (over the
    /// menu); Cancel stays. Quitting with unsaved edits silently is gone.
    #[test]
    fn quit_entry_opens_the_guard_when_dirty() {
        let mut st = State::new(None);
        st.menu = Some(MenuState::new());
        st.profile_dirty = true;
        st.profile_edited = true;
        activate_quit(&mut st);
        assert!(!st.quit_requested, "the guard must hold the quit");
        assert!(st.menu.is_some(), "the dialog opens OVER the menu");
        let d = st.dialog.as_ref().expect("the guard dialog opens");
        let cmds: Vec<&str> = d.choices.iter().map(|c| c.cmd.as_str()).collect();
        assert_eq!(cmds, vec!["save:quit", "discard:quit", "close"]);
        // Cancel → stay at the menu.
        crate::tui::dialogs::choice_activate_index(&mut st, 2);
        assert!(st.dialog.is_none());
        assert!(!st.quit_requested);
        assert!(st.menu.is_some());
    }

    #[test]
    fn start_entry_lands_on_plan_tab() {
        let mut st = State::new(None);
        st.menu = Some(MenuState::new());
        let idx = st
            .menu
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .position(|e| e.cmd == "start")
            .unwrap();
        activate_index(&mut st, idx);
        assert!(st.menu.is_none());
        // ③: start lands in the consolidated view in RUN mode.
        assert_eq!(st.tab, 1);
        assert_eq!(st.pv_mode, crate::tui::planview::PvMode::Run);
        // Kyo 14:14: the selection scopes the tab bar.
        assert_eq!(st.tab_scope, TabScope::Backup);
        assert_eq!(scope_tabs(st.tab_scope), &[1, 2]);
    }

    #[test]
    fn manage_entry_lands_on_the_view_in_manage_mode() {
        let mut st = State::new(None);
        st.menu = Some(MenuState::new());
        let idx = st
            .menu
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .position(|e| e.cmd == "manage")
            .unwrap();
        activate_index(&mut st, idx);
        assert!(st.menu.is_none());
        assert_eq!(st.tab, 1);
        assert_eq!(st.pv_mode, crate::tui::planview::PvMode::Manage);
        assert_eq!(st.tab_scope, TabScope::Plans);
    }

    #[test]
    fn hints_render_as_wrapped_lines_not_truncated() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut st = State::new(None);
        // A deliberately long hint that a one-line layout would truncate.
        st.menu = Some(MenuState {
            entries: vec![MenuEntry {
                cmd: "browse".into(),
                label: "Browse through a backup".into(),
                hint: "pick a day and browse the files — btrfs-send days may need a temporary restore, so make sure there is room on the target device".into(),
                enabled: true,
            }],
            sel: 0,
            scroll: 0,
        });
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let buf = term.backend().buffer();
        let all: String = buf.content().iter().map(|c| c.symbol()).collect::<Vec<_>>().concat();
        // No ellipsis truncation anywhere…
        assert!(!all.contains('…'), "hints must wrap, not truncate");
        // …and the hint tail lands on its own wrapped line.
        assert!(all.contains("target device"), "wrapped hint tail missing");
        // The row hit-rect covers the whole multi-line block.
        let row = st.hits.rows.iter().find(|r| matches!(r.kind, crate::tui::buttons::RowKind::MenuEntry)).unwrap();
        assert!(row.rect.height >= 2, "multi-line block, got height {}", row.rect.height);
    }

    #[test]
    fn menu_open_clears_the_background() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        // Kyo 14:14: with the menu up, NOTHING behind it — no tab bar,
        // no panel content, no footer.
        let mut st = State::new(None);
        st.menu = Some(MenuState::new());
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let buf = term.backend().buffer();
        let all: String = buf.content().iter().map(|c| c.symbol()).collect::<Vec<_>>().concat();
        assert!(!all.contains("capabilities"), "tab bar must not bleed through");
        // ("backup plan" would false-positive on the "Manage backup
        // plans" entry — use panel-only text.)
        assert!(!all.contains("no profile found"), "panel content must not bleed through");
        assert!(!all.contains("keys: 1-4"), "footer must not bleed through");
        assert!(all.contains("KEEL BACKUP SUITE"), "menu itself present");
    }

    #[test]
    fn button_corners_use_edge_characters() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        // Kyo 14:14: the right corners used to be clipped off (the top/
        // bottom lines were one char too wide). Every drawn button must
        // carry all four corners at its registered rect edges.
        let mut st = State::new(None);
        st.menu = Some(MenuState::new());
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let buf = term.backend().buffer();
        let quit = st.hits.btns.iter().find(|b| b.cmd == "menu:quit").expect("quit button registered");
        let r = quit.rect;
        let sym = |x: u16, y: u16| buf[(x, y)].symbol().to_string();
        assert_eq!(sym(r.x, r.y), "┌", "top-left corner");
        assert_eq!(sym(r.x + r.width - 1, r.y), "┐", "top-right corner");
        assert_eq!(sym(r.x, r.y + r.height - 1), "└", "bottom-left corner");
        assert_eq!(sym(r.x + r.width - 1, r.y + r.height - 1), "┘", "bottom-right corner");
        // No background fill on the interior (Kyo: coherent outlines).
        let inner = &buf[(r.x + 1, r.y + 1)];
        assert_eq!(inner.bg, ratatui::style::Color::Reset, "button interior must not be filled");
    }

    #[test]
    fn menu_renders_all_entries_banner_and_buttons() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut st = State::new(None);
        st.menu = Some(MenuState::new());
        // On a live/overlay machine (the devenv container IS one — the
        // overlay root trips live_env_reason) Install greys out; select an
        // ENABLED entry so the highlight assertion is machine-independent.
        let enabled_idx = st
            .menu
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .position(|e| e.enabled)
            .unwrap_or(0);
        menu_select(&mut st, enabled_idx);
        let expected: Vec<String> = st.menu.as_ref().unwrap().entries.iter().map(|e| e.label.clone()).collect();
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let buf = term.backend().buffer();
        let all: String = buf.content().iter().map(|c| c.symbol()).collect::<Vec<_>>().concat();
        // Every entry label on screen…
        for label in &expected {
            assert!(all.contains(label.as_str()), "entry `{label}` missing from the buffer");
        }
        // …the banner…
        assert!(all.contains("KEEL BACKUP SUITE"), "banner missing");
        // …and the nav buttons (the concept's clickable clues).
        assert!(all.contains("Select"), "Select button missing");
        assert!(all.contains("Quit"), "Quit button missing");
        // The cursor entry is highlighted (cyan bg somewhere on its row).
        let cyan_cells = buf
            .content()
            .iter()
            .filter(|c| c.bg == ratatui::style::Color::Cyan)
            .count();
        assert!(cyan_cells > 0, "the selected entry must carry the cyan highlight");
        // Hit registry: every entry row + both buttons registered.
        assert_eq!(st.hits.rows.iter().filter(|r| matches!(r.kind, crate::tui::buttons::RowKind::MenuEntry)).count(), expected.len());
        assert!(st.hits.btns.iter().any(|b| b.cmd == "menu:enter"));
        assert!(st.hits.btns.iter().any(|b| b.cmd == "menu:quit"));
    }

    #[test]
    fn disabled_entry_answers_with_hint() {
        let mut st = State::new(None);
        st.menu = Some(MenuState {
            entries: vec![MenuEntry {
                cmd: "install".into(),
                label: "Install Keel on my system".into(),
                hint: "live environment".into(),
                enabled: false,
            }],
            sel: 0,
            scroll: 0,
        });
        activate_current(&mut st);
        assert!(st.msg.contains("live environment"), "got: {}", st.msg);
        assert!(!st.quit_requested);
    }

    /// Inc ⑥: the menu's Quit entry raises the abort modal while a run
    /// is active — quitting from the menu would SIGPIPE the child.
    #[test]
    fn quit_entry_raises_the_abort_modal_during_a_run() {
        let mut st = State::new(None);
        open(&mut st);
        st.running = true;
        let idx = st
            .menu
            .as_ref()
            .unwrap()
            .entries
            .iter()
            .position(|e| e.cmd == "quit")
            .unwrap();
        activate_index(&mut st, idx);
        assert!(!st.quit_requested, "quit must not fire while running");
        let d = st.dialog.as_ref().expect("abort modal");
        assert_eq!(d.title, "Backup running");
        assert_eq!(d.choices[0].cmd, "run:abort");
    }
}

