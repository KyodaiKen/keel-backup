//! Mouse event dispatch (TUI rework 2026-12-21): the click half of the
//! "every shortcut becomes a button" directive. Wheel events are already
//! normalized to arrow keys by the run_loop before it gets here; this
//! module owns Down/Up/Drag/Moved against the per-frame hit registry
//! (`State::hits`, rebuilt every frame by `render()`).
//!
//! The interaction contract (Kyo 13:14):
//! * click on a list ROW = SELECT (the screen's cursor moves to it);
//! * click on a BUTTON = sink while held (Down), FIRE on release inside
//!   (Up), RAISE + cancel when the mouse leaves (Moved/Drag outside);
//! * greyed (disabled) buttons are never in the registry — inert.
//!
//! Command firing (`fire_command`) and row selection (`select_row`) are
//! dispatched by command id / row kind — the screens own what they mean.

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use crate::tui::buttons::{RowKind, FrameHits};
use crate::tui::state::State;

/// Mouse button DOWN at (col, row): a button press sinks it; otherwise a
/// list-row click selects that row. A click outside every open overlay's
/// rect is swallowed (the modal contract — Kyo 12-22: "New" fired THROUGH
/// the open source picker).
pub(crate) fn mouse_down(st: &mut State, col: u16, row: u16) {
    if st.hits.click_blocked(col, row) {
        return;
    }
    if let Some(cmd) = st.hits.button_at(col, row) {
        let rect = st
            .hits
            .btns
            .iter()
            .rev()
            .find(|b| b.cmd == cmd)
            .map(|b| b.rect);
        st.hits.pressed = Some(cmd.to_string());
        st.hits.press_rect = rect;
        return;
    }
    if let Some(r) = st.hits.row_at(col, row) {
        let (kind, idx) = (r.kind, r.idx);
        select_row(st, kind, idx);
    }
}

/// eb158ad#C2: a double-click on a plan row fires that row's Enter —
/// the row opens its edit (crossterm reports every press individually on
/// Unix; the run loop detects the second press and calls this). Only the
/// row BODY fires: the checkbox sub-rect (PlanToggle) already toggled on
/// the first click, and re-firing would cancel it out.
pub(crate) fn mouse_double_click(st: &mut State, col: u16, row: u16) {
    if st.hits.click_blocked(col, row) {
        return;
    }
    let plan_row = st
        .hits
        .row_at(col, row)
        .map(|r| r.kind == RowKind::PlanRow)
        .unwrap_or(false);
    if plan_row {
        crate::tui::planview::pv_enter(st);
    }
}

/// Mouse button UP at (col, row): a release INSIDE the pressed button fires
/// its command; anywhere else just cancels the press (raise).
pub(crate) fn mouse_up(st: &mut State, col: u16, row: u16) {
    // A blocked release still clears a sunk press (the overlay may have
    // closed between Down and Up) but never fires the command.
    let blocked = st.hits.click_blocked(col, row);
    let fired = st
        .hits
        .pressed
        .clone()
        .filter(|_| !blocked && st.hits.press_contains(col, row));
    st.hits.release();
    if let Some(cmd) = fired {
        fire_command(st, &cmd);
    }
}

/// Click-to-SELECT on a registered list row: move the owning screen's
/// cursor to the clicked row (and keep it visible). Screens register rows
/// with their kind + index; the cursor field is the screen's own.
pub(crate) fn select_row(st: &mut State, kind: RowKind, idx: usize) {
    match kind {
        RowKind::MenuEntry => crate::tui::menu::menu_select(st, idx),
        RowKind::DialogChoice => crate::tui::dialogs::choice_select(st, idx),
        RowKind::PickDevice => {
            if let Some(p) = st.picker.as_mut() {
                if idx < p.devices.len() {
                    p.sel = idx;
                    p.scroll = p.sel;
                }
            }
        }
        RowKind::ProfileEntry => {
            if let Some(sw) = st.switcher.as_mut() {
                if idx < sw.entries.len() {
                    sw.sel = idx;
                    sw.scroll = sw.sel;
                }
            }
        }
        RowKind::ScanDay => {
            if let Some(sp) = st.restore_scan.as_mut() {
                sp.sel = idx.min(sp.days.len().saturating_sub(1));
            }
        }
        RowKind::DiskEntry => {
            if let Some(dp) = st.restore_disks.as_mut() {
                dp.sel = idx.min(dp.disks.len().saturating_sub(1));
            }
        }
        RowKind::BrowseEntry => {
            if let Some(b) = st.browse.as_mut() {
                b.sel = idx.min(b.entries.len().saturating_sub(1));
            }
        }
        RowKind::PlanRow => crate::tui::planview::pv_select(st, idx),
        RowKind::PlanToggle => crate::tui::planview::pv_click_toggle(st, idx),
        RowKind::RestoreRow => crate::tui::restoretab::restore_select(st, idx),
        RowKind::RestoreToggle => crate::tui::restoretab::restore_click_toggle(st, idx),
        RowKind::OfflineDisk => {
            if let Some(p) = st.offline_picker.as_mut() {
                p.sel = idx.min(p.disks.len().saturating_sub(1));
            }
        }
        RowKind::CandRow => crate::tui::cands::cand_row_select(st, idx),
        RowKind::Tab => {
            // The bar only shows the SCOPE's tabs — idx is its position
            // within that scope; map back to the absolute tab index.
            let vis = crate::tui::state::scope_tabs(st.tab_scope);
            if let Some(&t) = vis.get(idx) {
                st.tab = t;
            }
        }
    }
}

/// Fire a button command. The command vocabulary grows with the screens
/// (menu entries, plan actions, restore actions, dialogs…); this is the
/// single mouse→action entry point — keyboard paths keep their own handlers
/// (keys stay working in parallel, per the concept).
pub(crate) fn fire_command(st: &mut State, cmd: &str) {
    // Greeting menu (menu.rs) + dialogs (dialogs.rs) command vocabularies.
    if cmd == "menu:quit" {
        crate::tui::menu::activate_quit(st);
        return;
    }
    if cmd == "menu:enter" {
        crate::tui::menu::activate_current(st);
        return;
    }
    if let Some(i) = cmd.strip_prefix("menu:") {
        crate::tui::menu::activate_index(st, i.parse().unwrap_or(usize::MAX));
        return;
    }
    if let Some(i) = cmd.strip_prefix("choice:") {
        crate::tui::dialogs::choice_activate_index(st, i.parse().unwrap_or(usize::MAX));
        return;
    }
    // Bug 3b1e608-5: the scan picker's OWN buttons fire while the
    // picker (an overlay) owns the screen — the `rst:` block below would
    // block them. Guarded by the picker being open.
    if let Some(verb) = cmd.strip_prefix("scan:") {
        if st.restore_scan.is_none() {
            return;
        }
        match verb {
            "load" => crate::tui::restoretab::scanpicker::scan_enter(st),
            "rescan" => crate::tui::restoretab::scanpicker::scan_rescan(st),
            "close" => crate::tui::restoretab::scanpicker::scan_close(st),
            _ => {}
        }
        return;
    }
    // Bug 3b1e608-2: the offline source picker's OWN buttons fire while
    // the picker owns the screen (same guard shape as the scan: block).
    if let Some(verb) = cmd.strip_prefix("off:") {
        if st.offline_picker.is_none() {
            return;
        }
        match verb {
            "mount" => crate::tui::offline::offline_pick_enter(st),
            "rescan" => crate::tui::offline::offline_rescan(st),
            "cancel" => crate::tui::offline::offline_close(st),
            _ => {}
        }
        return;
    }
    // Kyo 2026-12-21: the destination picker's OWN buttons fire while it
    // is open (same guard shape as the scan:/off: blocks); rows click-select
    // via PickDevice. `save` only runs when the stamp SUCCEEDED — a failed
    // stamp (nothing stable to stamp) keeps the picker open and must not
    // silently save the untouched profile.
    if let Some(verb) = cmd.strip_prefix("pick:") {
        if st.picker.is_none() {
            return;
        }
        match verb {
            "stamp" => crate::tui::profiles::picker_stamp(st),
            "save" => {
                crate::tui::profiles::picker_stamp(st);
                if st.picker.is_none() {
                    crate::tui::profile_save::save_profile(st);
                }
            }
            "cancel" => {
                st.picker = None;
                st.msg = "destination picker closed".into();
            }
            _ => {}
        }
        return;
    }
    // Kyo 2026-12-21: the profile switcher's OWN buttons fire while it is
    // open (same guard shape); rows click-select via ProfileEntry.
    if let Some(verb) = cmd.strip_prefix("sw:") {
        if st.switcher.is_none() {
            return;
        }
        match verb {
            "load" => crate::tui::profiles::switch_to_profile(st),
            "cancel" => {
                st.switcher = None;
                st.msg = "profile switcher closed".into();
            }
            _ => {}
        }
        return;
    }
    // eb158ad#B2: the bare-metal disk picker's OWN buttons fire while it
    // is open (same guard shape as the scan:/off: blocks); rows click-select
    // via DiskEntry.
    if let Some(verb) = cmd.strip_prefix("disk:") {
        if st.restore_disks.is_none() {
            return;
        }
        match verb {
            "pick" => crate::tui::restoretab::disks::disk_enter(st),
            "cancel" => crate::tui::restoretab::disks::disk_close(st),
            _ => {}
        }
        return;
    }
    // eb158ad#B5: the candidate builder's OWN buttons fire while the
    // builder modal is open (same guard shape as the scan:/off: blocks) —
    // they map straight onto the builder's keyboard vocabulary.
    if let Some(verb) = cmd.strip_prefix("cand:") {
        let open = st
            .field_editor
            .as_ref()
            .and_then(|fe| fe.cand_edit.as_ref())
            .is_some();
        if !open {
            return;
        }
        match verb {
            "add" => crate::tui::cands::cand_key(st, KeyCode::Char('a')),
            "edit" => crate::tui::cands::cand_key(st, KeyCode::Char('e')),
            "remove" => crate::tui::cands::cand_key(st, KeyCode::Char('d')),
            "apply" => crate::tui::cands::cand_key(st, KeyCode::Enter),
            "cancel" => crate::tui::cands::cand_key(st, KeyCode::Esc),
            "keep" => crate::tui::cands::cand_key(st, KeyCode::Enter),
            "discard" => crate::tui::cands::cand_key(st, KeyCode::Esc),
            "kind" => crate::tui::cands::cand_key(st, KeyCode::Right),
            _ => {}
        }
        return;
    }
    // eb158ad#B1: the browse overlay's OWN buttons fire while it is open
    // (same guard shape as the scan:/off: blocks) — they map onto the
    // overlay's keyboard vocabulary; rows click-select via BrowseEntry.
    if let Some(verb) = cmd.strip_prefix("browse:") {
        if st.browse.is_none() {
            return;
        }
        match verb {
            "open" => {
                if let Some(b) = st.browse.as_mut() {
                    crate::tui::restoretab::browse::browse_enter(b);
                }
            }
            "up" => {
                let at_root = st.browse.as_ref().map(|b| b.depth == 0).unwrap_or(true);
                if at_root {
                    crate::tui::restoretab::browse::restore_browse_close(st);
                } else if let Some(b) = st.browse.as_mut() {
                    crate::tui::restoretab::browse::browse_back(b);
                }
            }
            "refresh" => {
                if let Some(b) = st.browse.as_mut() {
                    crate::tui::restoretab::browse::browse_refresh(b);
                }
            }
            "files" => crate::tui::restoretab::browse::browse_open_files(st),
            "close" => crate::tui::restoretab::browse::restore_browse_close(st),
            _ => {}
        }
        return;
    }
    // Kyo df2315e#B4: the restore text prompt's OWN buttons (ERASE arming
    // + target override). Unlike the confirm overlay these need no
    // stashed keys — submit/close are plain state functions.
    if let Some(verb) = cmd.strip_prefix("rp:") {
        if st.restore_prompt.is_none() {
            return;
        }
        match verb {
            "enter" => crate::tui::restoretab::restore_prompt_submit(st),
            "cancel" => {
                st.restore_prompt = None;
                st.msg = "prompt closed".into();
            }
            _ => {}
        }
        return;
    }
    // Kyo 1aaca6d#B3: the confirm overlay's OWN buttons. They stash the
    // key they mirror — the run loop feeds it through the existing
    // confirm decision path (spawning/elevation needs `shared` +
    // LoopAction::Elevate, unreachable from here). The `rstc:` prefix is
    // deliberate: `rst:` refuses to fire under an open overlay (and
    // `restore_confirm` counts as open), while "rstc:" does not match
    // the "rst:" prefix, so there is no collision.
    if let Some(verb) = cmd.strip_prefix("rstc:") {
        if st.restore_confirm.is_none() {
            return;
        }
        match verb {
            "yes" => st.pending_confirm_click = Some(crossterm::event::KeyCode::Char('y')),
            "noroot" => st.pending_confirm_click = Some(crossterm::event::KeyCode::Char('s')),
            "cancel" => st.pending_confirm_click = Some(crossterm::event::KeyCode::Char('n')),
            _ => {}
        }
        return;
    }
    // Restore tab (inc ④ + Kyo 17:05 "buttons everywhere") — the `rst:`
    // vocabulary mirrors the restore tab's keyboard arms; row-level keys
    // (↑↓/space/t) stay keyboard-only. Buttons UNDER an open overlay must
    // never fire (the overlay owns the screen).
    if let Some(verb) = cmd.strip_prefix("rst:") {
        if crate::tui::render::overlays_open(st) {
            return;
        }
        match verb {
            "back" => crate::tui::planview::pv_back(st),
            "find" => {
                if !st.restore_running {
                    crate::tui::restoretab::scanpicker::restore_find_backups(st);
                }
            }
            "day" | "another" => {
                if !st.restore_running {
                    // Bug 3b1e608-1 (Kyo): the day-dir TEXT PROMPT is retired
                    // — the automatic scan is the best method. Both commands
                    // run the discovery scan (same as `r`/`d`).
                    crate::tui::restoretab::scanpicker::restore_find_backups(st);
                }
            }
            "browse" => {
                if !st.restore_running {
                    crate::tui::restoretab::browse::restore_begin_browse(st);
                }
            }
            "bm" => {
                if !st.restore_running {
                    crate::tui::restoretab::restore_toggle_baremetal(st);
                }
            }
            // Kyo 1aaca6d#B4: always visible + working — turn bare-metal
            // ON if it was off, clear any stuck target (the abort case)
            // and reopen the picker (the ERASE prompt + confirm still
            // guard the actual wipe).
            "change-disk" => {
                if !st.restore_running {
                    st.restore_baremetal = true;
                    st.restore_baremetal_disk = None;
                    st.restore_baremetal_armed = false;
                    // Kyo 12-22#B3: change-disk pick just applies the disk.
                    crate::tui::restoretab::disks::open_disk_picker(st, false);
                }
            }
            "start" => {
                if !st.restore_running {
                    if st.restore_baremetal && st.restore_baremetal_disk.is_none() {
                        // Kyo 12-22#B3: START-path picker — pick opens ERASE.
                        crate::tui::restoretab::disks::open_disk_picker(st, true);
                    } else if st.restore_baremetal && !st.restore_baremetal_armed {
                        // Kyo df2315e#B5: ERASE arming on the START path.
                        crate::tui::restoretab::disks::open_erase_prompt(st);
                    } else {
                        crate::tui::restoretab::restore_begin_confirm(st);
                    }
                }
            }
            _ => {}
        }
        return;
    }
    // The consolidated plan+options view (planview.rs) — the same verbs
    // the keyboard arms in run.rs own; the !running guards mirror them.
    match cmd {
        "pv:edit" => {
            if !st.running {
                crate::tui::planview::pv_enter(st);
            }
        }
        "pv:save" => {
            if !st.running {
                crate::tui::profile_save::save_profile(st);
            }
        }
        "pv:reload" => {
            if !st.running {
                let dirty = st.profile_dirty;
                st.pv_edit = None;
                st.reload();
                st.msg = if dirty {
                    "profile reloaded — unsaved changes discarded".into()
                } else {
                    "profile reloaded".into()
                };
            }
        }
        "pv:switch" => {
            if !st.running {
                crate::tui::profiles::open_switcher(st);
            }
        }
        "pv:new" => {
            if !st.running && st.name_prompt.is_none() {
                st.name_prompt = Some(crate::tui::state::NamePrompt {
                    title: "new profile".into(),
                    chars: Vec::new(),
                    cursor: 0,
                    purpose: crate::tui::state::NamePurpose::NewProfile,
                });
            }
        }
        "pv:dest" => {
            if !st.running {
                crate::tui::profiles::open_picker(st);
            }
        }
        // eb158ad#B3: the offline source picker (mirrors `o` in a live
        // environment / with an offline source mounted).
        "pv:source" => crate::tui::offline::open_source_picker(st),
        "pv:run" => crate::tui::planview::pv_run(st),
        "pv:remove" => crate::tui::planview::pv_remove_confirm(st),
        // Kyo 15:32: [Back (ESC)] — the way back to the greeting menu
        // (same unsaved-changes guard as the ESC key).
        "pv:back" => crate::tui::planview::pv_back(st),
        // Narrow terminals: the page switch button (mirrors `v`).
        "pv:page" => crate::tui::planview::pv_toggle_page(st),
        // Anything else (future screens' commands) says so honestly
        // instead of dying silently.
        other => st.msg = format!("button `{other}` — not wired yet"),
    }
}

/// The rect a renderer should register for a full-width list row at
/// (x, y) — the screens call this per visible row.
pub(crate) fn row_rect(x: u16, y: u16, w: u16) -> Rect {
    Rect { x, y, width: w, height: 1 }
}

/// Convenience for renderers: register a row hit (kind + index at a rect).
pub(crate) fn register(hits: &mut FrameHits, kind: RowKind, idx: usize, rect: Rect) {
    hits.rows.push(crate::tui::buttons::HitRow { kind, idx, rect });
}
