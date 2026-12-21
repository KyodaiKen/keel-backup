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

use crate::tui::buttons::{button_text, button_width, wrap_buttons, BtnSpec};
use crate::tui::modals::overlay;
use crate::tui::state::State;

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

/// The greeting menu state: entries + cursor. Rebuilt fresh every time it
/// opens (`MenuState::new` re-probes install state — the concept requires
/// re-evaluation at EVERY display).
#[derive(Debug, Clone)]
pub(crate) struct MenuState {
    pub(crate) entries: Vec<MenuEntry>,
    pub(crate) sel: usize,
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

        MenuState { entries, sel: 0 }
    }
}

/// Open (or re-open) the greeting menu — fresh probe every time.
pub(crate) fn open(st: &mut State) {
    st.menu = Some(MenuState::new());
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
    let (cmd, label) = (entry.cmd.clone(), entry.label.clone());
    match cmd.as_str() {
        // Install/uninstall/repair semantics land with the install
        // increment (root ask, .desktop generation, drawer refresh, the
        // also-remove-profiles checkbox). Until then: honest, not silent.
        "install" | "uninstall" | "repair" => {
            st.msg = format!(
                "`{label}` — install/uninstall/repair semantics land in a later increment"
            );
        }
        "manage" => {
            st.menu = None;
            crate::tui::profiles::open_switcher(st);
        }
        "start" => {
            st.menu = None;
            st.tab = 1; // the plan tab: pick + run
        }
        "restore" => {
            st.menu = None;
            st.tab = 3;
        }
        "browse" => {
            st.menu = None;
            st.tab = 3;
            st.msg = "connect the backup media, pick a day — Browse opens the file view".into();
        }
        "quit" => {
            st.menu = None;
            st.quit_requested = true;
        }
        other => st.msg = format!("menu action `{other}` unknown"),
    }
}

/// Render the greeting menu as a full-screen-rooted modal: banner title,
/// entry rows (click-to-select), and the button bar below (the concept's
/// "navigation clues = real clickable buttons").
pub(crate) fn render_menu(f: &mut Frame, st: &mut State, area: Rect) {
    let Some(m) = st.menu.as_ref() else { return };
    let n = m.entries.len();

    // Button bar: Select (fires the cursor entry) + Quit. Flex-wrapped.
    let btns = vec![
        BtnSpec::new("menu:enter", "Select", None),
        BtnSpec::new("menu:quit", "Quit", Some('q')),
    ];
    let inner_w = area.width.saturating_sub(8).clamp(40, 94);
    let widths: Vec<u16> = btns
        .iter()
        .map(|b| button_width(&button_text(&b.label, b.key)))
        .collect();
    let bar_rows = wrap_buttons(&widths, inner_w).len().max(1);
    let bar_h = (bar_rows as u16) * 3 + bar_rows.saturating_sub(1) as u16;

    // Modal: borders (2) + entries + gap + button bar.
    let mw = inner_w + 2;
    let mh = n as u16 + 1 + bar_h + 2;
    let parea = Rect {
        x: area.x + area.width.saturating_sub(mw) / 2,
        y: area.y + area.height.saturating_sub(mh) / 2,
        width: mw,
        height: mh,
    };
    if parea.width < 10 || parea.height < 5 {
        return; // terminal too small — nothing sane to draw
    }

    // Entry rows: marker + label + hint, truncated to the inner width
    // (no wrap — the registered row rects are one line each).
    let maxw = (mw - 4) as usize; // borders + marker slack
    let lines: Vec<Line> = m
        .entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let marker = if i == m.sel { " ▸ " } else { "   " };
            let mut text = format!("{}{}  — {}", marker, e.label, e.hint);
            if text.chars().count() > maxw {
                text = text.chars().take(maxw.saturating_sub(1)).collect::<String>() + "…";
            }
            let style = if !e.enabled {
                Style::default().fg(Color::DarkGray)
            } else if i == m.sel {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Line::from(Span::styled(text, style))
        })
        .collect();

    let block = Block::bordered().title(format!(
        " KEEL BACKUP SUITE {} ",
        env!("CARGO_PKG_VERSION")
    ));
    overlay(f, parea, block, lines, false, (0, 0));

    // Register the entry rows (click-to-select), then draw the button bar
    // inside the modal (it clears its own rows — transparency rule).
    for (i, _) in m.entries.iter().enumerate() {
        crate::tui::mouse::register(
            &mut st.hits,
            crate::tui::buttons::RowKind::MenuEntry,
            i,
            Rect {
                x: parea.x + 1,
                y: parea.y + 1 + i as u16,
                width: mw - 2,
                height: 1,
            },
        );
    }
    let pressed = st.hits.pressed.clone();
    let hover = st.hits.hover.clone();
    crate::tui::buttons::draw_button_bar(
        f,
        &mut st.hits,
        Rect {
            x: parea.x + 1,
            y: parea.y + 1 + n as u16 + 1,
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
        assert_eq!(st.tab, 1);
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
        });
        activate_current(&mut st);
        assert!(st.msg.contains("live environment"), "got: {}", st.msg);
        assert!(!st.quit_requested);
    }
}
