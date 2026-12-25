//! The overlay key layers of the run loop — one function per overlay,
//! all following the swallow-first idiom: while an overlay is open it
//! owns EVERY key (q/Esc close the overlay instead of quitting, `q`
//! types as a letter where the overlay is a text input). Each function
//! returns `true` when it consumed the event; the caller (`run_loop` in
//! `mod.rs`) `continue`s in that case. Order matters — it mirrors the
//! original dispatch chain exactly (dialog → menu → picker → switcher →
//! prompts → field editor → restore overlays).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use keel_core::profile;
use crate::tui::dialogs;
use crate::tui::field_editor::apply_field_edit;
use crate::tui::fields::{FieldId, field_value, visible_fields};
use crate::tui::menu;
use crate::tui::profile_save::save_profile_named;
use crate::tui::profiles::{
    create_profile_named, picker_stamp, switch_to_profile, valid_profile_name,
};
use crate::tui::restoretab::{
    restore_begin_confirm, restore_begin_target_edit, restore_down, restore_prompt_submit,
    restore_reload_day, restore_toggle, restore_toggle_baremetal, restore_up,
};
use crate::tui::restoretab::browse::{
    browse_back, browse_down, browse_enter, browse_open_files, browse_refresh, browse_up,
    restore_begin_browse, restore_browse_close,
};
use crate::tui::restoretab::disks::{
    disk_close, disk_down, disk_enter, disk_up, open_disk_picker,
};
use crate::tui::restoretab::scanpicker::{
    restore_find_backups, scan_close, scan_down, scan_enter, scan_rescan, scan_up,
};
use crate::tui::srcdrill::{
    apply_src_field_edit, apply_src_list_edit, back_from_source, begin_src_edit, drill_into_source,
};
use crate::tui::srcfields::src_fields;
use crate::tui::srcpickers::list_toggle;
use crate::tui::state::{NamePurpose, State};

/// The generic dialog layer — AHEAD of the menu layer (Kyo 15:32): the
/// unsaved-changes guard opens OVER the greeting menu, and a modal that
/// can't receive keys is a trap.
pub(crate) fn key_dialog(st: &mut State, ev: KeyEvent) -> bool {
    if st.dialog.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Up => dialogs::choice_move(st, -1),
        KeyCode::Down => dialogs::choice_move(st, 1),
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            dialogs::choice_activate_current(st)
        }
        KeyCode::Esc => st.dialog = None,
        _ => {}
    }
    true
}

/// TUI rework 2026-12-21: the greeting menu is the root screen — it
/// swallows keys while open, ahead of every other layer.
pub(crate) fn key_menu(st: &mut State, ev: KeyEvent) -> bool {
    if st.menu.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Up => menu::menu_move(st, -1),
        KeyCode::Down => menu::menu_move(st, 1),
        // Some terminals/SSH stacks report Enter as CR/LF.
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            menu::activate_current(st)
        }
        // q/Esc at the root = the Quit entry — but while a run is
        // active the abort modal comes first (inc ⑥: quitting
        // from the menu would SIGPIPE the child mid-run).
        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
            let restore = st.restore_running;
            if st.running || restore {
                dialogs::open_running_guard(st, restore);
            } else {
                menu::activate_quit(st)
            }
        }
        _ => {}
    }
    true
}

/// destination picker layer (#5b) — swallows its own keys first, so
/// q/Esc close the picker instead of quitting.
pub(crate) fn key_picker(st: &mut State, ev: KeyEvent) -> bool {
    if st.picker.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Up => {
            if let Some(p) = st.picker.as_mut() {
                if p.sel > 0 {
                    p.sel -= 1;
                }
                if p.sel < p.scroll {
                    p.scroll = p.sel;
                }
            }
        }
        KeyCode::Down => {
            if let Some(p) = st.picker.as_mut() {
                if p.sel + 1 < p.devices.len() {
                    p.sel += 1;
                }
                // heuristic window (clamped at render), mirrors caps
                if p.sel >= p.scroll + 12 {
                    p.scroll = p.sel;
                }
            }
        }
        // Some terminals/SSH stacks report Enter as CR/LF — accept all.
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            picker_stamp(st)
        }
        // Kyo 2026-12-21: `s` = stamp AND save — the header always promised
        // it, but the catch-all arm used to swallow the key with a hint
        // instead. Save runs only when the stamp succeeded (a failed stamp
        // keeps the picker open).
        KeyCode::Char('s') | KeyCode::Char('S') => {
            picker_stamp(st);
            if st.picker.is_none() {
                crate::tui::profile_save::save_profile(st);
            }
        }
        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
            st.picker = None;
            st.msg = "destination picker closed".into();
        }
        _ => {
            // Never swallow keys silently — the picker used to eat
            // everything, which made `s` look broken while it was open.
            st.msg = "picker open — ↑↓ move · Enter stamps (unsaved, s to save) · Esc/q close".into();
        }
    }
    true
}

/// profile switcher layer (#18) — same swallow-first pattern.
pub(crate) fn key_switcher(st: &mut State, ev: KeyEvent) -> bool {
    if st.switcher.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Up => {
            if let Some(sw) = st.switcher.as_mut() {
                if sw.sel > 0 {
                    sw.sel -= 1;
                }
                if sw.sel < sw.scroll {
                    sw.scroll = sw.sel;
                }
            }
        }
        KeyCode::Down => {
            if let Some(sw) = st.switcher.as_mut() {
                if let Some(last) = sw.entries.len().checked_sub(1) {
                    if sw.sel < last {
                        sw.sel += 1;
                    }
                }
                if sw.sel >= sw.scroll + 10 {
                    sw.scroll = sw.sel;
                }
            }
        }
        // Some terminals/SSH stacks report Enter as CR/LF — accept all.
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            switch_to_profile(st);
        }
        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
            st.switcher = None;
            st.msg = "profile switcher closed".into();
        }
        _ => {
            st.msg = "switcher open — ↑↓ move · Enter switches · Esc/q close".into();
        }
    }
    true
}

/// new-profile name prompt (#18) — hand-rolled text input, BEFORE the
/// quit handler so Esc cancels the prompt instead of quitting, and `q`
/// types as a letter. Enter/CR/LF are matched before the generic Char
/// arm, so they submit instead of typing.
pub(crate) fn key_name_prompt(st: &mut State, ev: KeyEvent) -> bool {
    if st.name_prompt.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            // Read purpose + buffer first — the match arms below take
            // `&mut st`.
            let purpose = st.name_prompt.as_ref().unwrap().purpose;
            let raw: String = st.name_prompt.as_ref().unwrap().chars.iter().collect();
            match valid_profile_name(&raw) {
                // Invalid name: the prompt stays open with the buffer
                // intact — the message explains why.
                Err(e) => st.msg = e,
                Ok(clean) => {
                    let target = profile::named_path(&clean);
                    match purpose {
                        NamePurpose::NewProfile => {
                            create_profile_named(st, &clean, target);
                        }
                        NamePurpose::SaveAs => save_profile_named(st, target),
                    }
                }
            }
        }
        KeyCode::Esc => {
            let purpose = st.name_prompt.as_ref().map(|np| np.purpose);
            st.name_prompt = None;
            st.msg = match purpose {
                Some(NamePurpose::SaveAs) => {
                    "save cancelled — the profile is still unsaved (s to retry)".into()
                }
                _ => "new profile cancelled".into(),
            };
        }
        KeyCode::Backspace => {
            if let Some(np) = st.name_prompt.as_mut() {
                if np.cursor > 0 {
                    np.chars.remove(np.cursor - 1);
                    np.cursor -= 1;
                }
            }
        }
        KeyCode::Delete => {
            if let Some(np) = st.name_prompt.as_mut() {
                if np.cursor < np.chars.len() {
                    np.chars.remove(np.cursor);
                }
            }
        }
        KeyCode::Left => {
            if let Some(np) = st.name_prompt.as_mut() {
                np.cursor = np.cursor.saturating_sub(1);
            }
        }
        KeyCode::Right => {
            if let Some(np) = st.name_prompt.as_mut() {
                if np.cursor < np.chars.len() {
                    np.cursor += 1;
                }
            }
        }
        KeyCode::Home => {
            if let Some(np) = st.name_prompt.as_mut() {
                np.cursor = 0;
            }
        }
        KeyCode::End => {
            if let Some(np) = st.name_prompt.as_mut() {
                np.cursor = np.chars.len();
            }
        }
        // Generic character LAST: Enter/CR/LF above matched first,
        // so everything else types.
        KeyCode::Char(c) => {
            if let Some(np) = st.name_prompt.as_mut() {
                np.chars.insert(np.cursor.min(np.chars.len()), c);
                np.cursor += 1;
            }
        }
        _ => {}
    }
    true
}

/// settings field editor (#18 Inc 4b + 4c) — swallows its own keys:
/// list mode navigates, edit mode types. Before the quit handler so
/// `q` closes the editor instead of quitting, and Esc steps back
/// instead of quitting.
pub(crate) fn key_field_editor(st: &mut State, ev: KeyEvent) -> bool {
    if st.field_editor.is_none() {
        return false;
    }
    // Excludes builder (Inc 4e): CRUD list + add/edit prompt with
    // live normalization. Swallows every key while open.
    let in_excl = st
        .field_editor
        .as_ref()
        .map(|fe| fe.excl_edit.is_some())
        .unwrap_or(false);
    if in_excl {
        crate::tui::excl::excl_key(st, ev.code);
        return true;
    }
    // Candidate builder (#5): CRUD list for destination.candidates.
    // Swallows every key while open — same idiom as the excludes one.
    let in_cand = st
        .field_editor
        .as_ref()
        .map(|fe| fe.cand_edit.is_some())
        .unwrap_or(false);
    if in_cand {
        crate::tui::cands::cand_key(st, ev.code);
        return true;
    }
    // List-mode picker (Inc 4d): ↑↓ move, space toggles (multi) /
    // picks (single), Enter applies, Esc cancels. Swallows every
    // key while open — `q` must not close the editor mid-pick.
    let in_list = st
        .field_editor
        .as_ref()
        .map(|fe| fe.list_edit.is_some())
        .unwrap_or(false);
    if in_list {
        match ev.code {
            KeyCode::Up => {
                if let Some(fe) = st.field_editor.as_mut() {
                    if let Some(le) = &mut fe.list_edit {
                        le.sel = le.sel.saturating_sub(1);
                    }
                }
            }
            KeyCode::Down => {
                if let Some(fe) = st.field_editor.as_mut() {
                    if let Some(le) = &mut fe.list_edit {
                        if le.sel + 1 < le.options.len() {
                            le.sel += 1;
                        }
                    }
                }
            }
            KeyCode::Char(' ') => {
                let multi = st
                    .field_editor
                    .as_ref()
                    .and_then(|fe| fe.list_edit.as_ref())
                    .map(|le| le.multi)
                    .unwrap_or(false);
                if multi {
                    if let Some(fe) = st.field_editor.as_mut() {
                        if let Some(le) = &mut fe.list_edit {
                            list_toggle(le, le.sel);
                        }
                    }
                } else {
                    // single mode: space = pick the highlighted row.
                    apply_src_list_edit(st);
                }
            }
            KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                apply_src_list_edit(st);
            }
            KeyCode::Esc => {
                if let Some(fe) = st.field_editor.as_mut() {
                    fe.list_edit = None;
                }
                st.msg = "pick cancelled".into();
            }
            _ => {}
        }
        return true;
    }
    // Input mode covers BOTH editors: static field (4b) and source
    // field (4c) share the same chars buffer.
    let editing = st
        .field_editor
        .as_ref()
        .map(|fe| fe.editing.is_some() || fe.src_editing.is_some())
        .unwrap_or(false);
    if editing {
        match ev.code {
            KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                // Static field vs source field — each applies its own way.
                let is_src = st
                    .field_editor
                    .as_ref()
                    .map(|fe| fe.src_editing.is_some())
                    .unwrap_or(false);
                if is_src {
                    apply_src_field_edit(st);
                } else {
                    apply_field_edit(st);
                }
            }
            KeyCode::Esc => {
                if let Some(fe) = st.field_editor.as_mut() {
                    fe.editing = None;
                    fe.src_editing = None;
                    fe.chars.clear();
                    fe.cursor = 0;
                }
                st.msg = "edit cancelled".into();
            }
            KeyCode::Backspace => {
                if let Some(fe) = st.field_editor.as_mut() {
                    if fe.cursor > 0 {
                        fe.chars.remove(fe.cursor - 1);
                        fe.cursor -= 1;
                    }
                }
            }
            KeyCode::Delete => {
                if let Some(fe) = st.field_editor.as_mut() {
                    if fe.cursor < fe.chars.len() {
                        fe.chars.remove(fe.cursor);
                    }
                }
            }
            KeyCode::Left => {
                if let Some(fe) = st.field_editor.as_mut() {
                    fe.cursor = fe.cursor.saturating_sub(1);
                }
            }
            KeyCode::Right => {
                if let Some(fe) = st.field_editor.as_mut() {
                    if fe.cursor < fe.chars.len() {
                        fe.cursor += 1;
                    }
                }
            }
            KeyCode::Home => {
                if let Some(fe) = st.field_editor.as_mut() {
                    fe.cursor = 0;
                }
            }
            KeyCode::End => {
                if let Some(fe) = st.field_editor.as_mut() {
                    fe.cursor = fe.chars.len();
                }
            }
            // Generic character LAST: Enter/CR/LF above matched first,
            // so everything else types.
            KeyCode::Char(c) => {
                if let Some(fe) = st.field_editor.as_mut() {
                    fe.chars.insert(fe.cursor.min(fe.chars.len()), c);
                    fe.cursor += 1;
                }
            }
            _ => {}
        }
    } else {
        match ev.code {
            KeyCode::Up => {
                if let Some(fe) = st.field_editor.as_mut() {
                    if fe.sel > 0 {
                        fe.sel -= 1;
                    }
                    if fe.sel < fe.scroll {
                        fe.scroll = fe.sel;
                    }
                }
            }
            KeyCode::Down => {
                // Clamp to the last selectable row: the drilled
                // source's fields, or the main list's fields +
                // source rows (the borg fields are hidden without a
                // borg method).
                let last = match (
                    st.profile.as_ref(),
                    st.field_editor.as_ref().and_then(|fe| fe.drill),
                ) {
                    (Some((_, p)), Some(idx)) => p
                        .sources
                        .get(idx)
                        .map(|s| src_fields(s).len())
                        .unwrap_or(0),
                    (Some((_, p)), None) => visible_fields(p).len() + p.sources.len(),
                    (None, _) => 0,
                };
                if let Some(fe) = st.field_editor.as_mut() {
                    if last > 0 && fe.sel + 1 < last {
                        fe.sel += 1;
                    }
                    if fe.sel >= fe.scroll + 10 {
                        fe.scroll = fe.sel;
                    }
                }
            }
            KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                let drilling = st
                    .field_editor
                    .as_ref()
                    .map(|fe| fe.drill.is_some())
                    .unwrap_or(false);
                if drilling {
                    // Drill-down list: Enter edits the source field.
                    begin_src_edit(st);
                } else {
                    // Main list: sel < nfields edits a static
                    // field; past that, drill into the source row.
                    let nfields = st
                        .profile
                        .as_ref()
                        .map(|(_, p)| visible_fields(p).len())
                        .unwrap_or(0);
                    let sel = st.field_editor.as_ref().map(|fe| fe.sel).unwrap_or(0);
                    if sel < nfields {
                        // Start editing: prefill with the current
                        // value (owned snapshot first — the
                        // plan-borrow pattern).
                        let stage_val = st
                            .field_editor
                            .as_ref()
                            .and_then(|fe| fe.borg_stage.clone());
                        let prefill: Option<(FieldId, String)> = st
                            .profile
                            .as_ref()
                            .and_then(|(_, p)| {
                                let fields = visible_fields(p);
                                let f = fields.get(sel.min(fields.len().saturating_sub(1)))?;
                                Some((f.id, field_value(f.id, p, stage_val.as_ref())))
                            });
                        match prefill {
                            Some((id, val)) => {
                                if id == FieldId::Candidates {
                                    // #5: not a text field — Enter
                                    // opens the candidate builder.
                                    crate::tui::cands::open_cand_builder(st);
                                } else if let Some(fe) = st.field_editor.as_mut() {
                                    fe.editing = Some(id);
                                    fe.chars = val.chars().collect();
                                    fe.cursor = fe.chars.len();
                                }
                            }
                            None => {
                                st.msg = "no profile loaded — nothing to edit".into();
                                st.field_editor = None;
                            }
                        }
                    } else {
                        drill_into_source(st, sel - nfields);
                    }
                }
            }
            KeyCode::Esc => {
                let drilling = st
                    .field_editor
                    .as_ref()
                    .map(|fe| fe.drill.is_some())
                    .unwrap_or(false);
                if drilling {
                    back_from_source(st);
                } else {
                    st.field_editor = None;
                    st.msg = "settings editor closed".into();
                }
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => {
                st.field_editor = None;
                st.msg = "settings editor closed".into();
            }
            // Save/reload FROM WITHIN the editor (Kyo 2026-12-17 #4:
            // the apply line and the editor footer both say "[s]
            // saves, [r] reloads" — but the editor swallowed every
            // key, so the promised keys did nothing and the edit
            // looked lost). s writes to disk, the editor stays open;
            // r reloads from disk (reload() closes the editor —
            // existing semantics: the loaded fields belong to the
            // profile being replaced).
            KeyCode::Char('s') | KeyCode::Char('S') => {
                if !st.running {
                    crate::tui::profile_save::save_profile(st);
                }
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                if !st.running {
                    st.reload();
                }
            }
            _ => {}
        }
    }
    true
}

/// P8 8e: the restore tab's text input (target edit / ERASE arming)
/// swallows keys first — same layer idiom as the picker.
pub(crate) fn key_restore_prompt(st: &mut State, ev: KeyEvent) -> bool {
    if st.restore_prompt.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            restore_prompt_submit(st);
        }
        KeyCode::Esc => {
            st.restore_prompt = None;
            st.msg = "cancelled".into();
        }
        KeyCode::Backspace => {
            if let Some(p) = st.restore_prompt.as_mut() {
                if p.cursor > 0 {
                    p.chars.remove(p.cursor - 1);
                    p.cursor -= 1;
                }
            }
        }
        KeyCode::Delete => {
            if let Some(p) = st.restore_prompt.as_mut() {
                if p.cursor < p.chars.len() {
                    p.chars.remove(p.cursor);
                }
            }
        }
        KeyCode::Left => {
            if let Some(p) = st.restore_prompt.as_mut() {
                p.cursor = p.cursor.saturating_sub(1);
            }
        }
        KeyCode::Right => {
            if let Some(p) = st.restore_prompt.as_mut() {
                p.cursor = (p.cursor + 1).min(p.chars.len());
            }
        }
        KeyCode::Home => {
            if let Some(p) = st.restore_prompt.as_mut() {
                p.cursor = 0;
            }
        }
        KeyCode::End => {
            if let Some(p) = st.restore_prompt.as_mut() {
                p.cursor = p.chars.len();
            }
        }
        // Generic character LAST: Enter/CR/LF above matched first.
        KeyCode::Char(c) => {
            if let Some(p) = st.restore_prompt.as_mut() {
                p.chars.insert(p.cursor.min(p.chars.len()), c);
                p.cursor += 1;
            }
        }
        _ => {}
    }
    true
}

/// P9: the day-scan picker swallows its own keys — ↑↓ move · Enter
/// loads · r rescans · Esc/q closes (house pattern: the overlay owns
/// its key block). Sits above the browse/confirm layers: it only ever
/// opens from the discovery scan (`d`/`r`/rst:another).
pub(crate) fn key_restore_scan(st: &mut State, ev: KeyEvent) -> bool {
    if st.restore_scan.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Up => scan_up(st),
        KeyCode::Down => scan_down(st),
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => scan_enter(st),
        KeyCode::Char('r') | KeyCode::Char('R') => scan_rescan(st),
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => scan_close(st),
        _ => {}
    }
    true
}

/// Stage (g): the bare-metal disk picker swallows its own keys —
/// ↑↓ move · Enter picks (opens the ERASE prompt) · Esc/q closes.
/// Sits above the browse/confirm layers like the scan picker.
pub(crate) fn key_restore_disks(st: &mut State, ev: KeyEvent) -> bool {
    if st.restore_disks.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Up => disk_up(st),
        KeyCode::Down => disk_down(st),
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => disk_enter(st),
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => disk_close(st),
        _ => {}
    }
    true
}

/// Bug 3b1e608-2: the offline source picker (live env) swallows its own
/// keys — ↑↓ move · Enter mounts + remaps · r rescans · Esc/q closes.
/// The state machine lives in tui::offline; this is the chain delegate.
pub(crate) fn key_offline(st: &mut State, ev: KeyEvent) -> bool {
    crate::tui::offline::key_offline(st, ev)
}

/// P8 8e.3: the borg browse overlay swallows its own keys — and
/// q/Esc/Ctrl+C CLOSE + unmount here, so no quit path can ever fall
/// through to the global handlers with a FUSE mount still up.
pub(crate) fn key_browse(st: &mut State, ev: KeyEvent) -> bool {
    if st.browse.is_none() {
        return false;
    }
    let is_ctrl_c = ev.code == KeyCode::Char('c')
        && ev.modifiers.contains(KeyModifiers::CONTROL);
    if is_ctrl_c || matches!(ev.code, KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc) {
        restore_browse_close(st);
        return true;
    }
    match ev.code {
        KeyCode::Up => { if let Some(b) = st.browse.as_mut() { browse_up(b); } }
        KeyCode::Down => { if let Some(b) = st.browse.as_mut() { browse_down(b); } }
        // Some terminals/SSH stacks report Enter as CR/LF — accept all.
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            if let Some(b) = st.browse.as_mut() { browse_enter(b); }
        }
        KeyCode::Backspace => {
            let at_root = st.browse.as_ref().map(|b| b.depth == 0).unwrap_or(true);
            if at_root {
                restore_browse_close(st);
            } else if let Some(b) = st.browse.as_mut() {
                browse_back(b);
            }
        }
        KeyCode::Char('r') | KeyCode::Char('R') => {
            if let Some(b) = st.browse.as_mut() { browse_refresh(b); }
        }
        // eb158ad#B1: the [Files] button's key — open the system's file
        // manager at the current browse path.
        KeyCode::Char('f') | KeyCode::Char('F') => {
            browse_open_files(st);
        }
        _ => {}
    }
    true
}

/// P8 8e: restore-tab keys (tab 4 after #05 removed the profile tab).
/// Consumed keys stop here; the rest (1-4, q, s, Ctrl+C …) fall
/// through to the global match. P8 8e.2: while a restore child runs
/// the tab is a spectator — its output streams to the backup tab.
/// Inc ⑥: q/Esc fall through to the global abort modal; every other
/// key stays swallowed.
pub(crate) fn key_restore_tab(st: &mut State, ev: KeyEvent) -> bool {
    if st.tab != 3 {
        return false;
    }
    if st.restore_running
        && !matches!(
            ev.code,
            KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc
        )
    {
        st.msg = "restore running — q/Esc opens the abort dialog".into();
        return true;
    }
    let handled = match ev.code {
        KeyCode::Up => { restore_up(st); true }
        KeyCode::Down => { restore_down(st); true }
        KeyCode::Char(' ') | KeyCode::Char('x') | KeyCode::Char('X') => {
            restore_toggle(st);
            true
        }
        // ③: `m` retired — the restore tab's Method rows are
        // radio checkboxes now (space/x picks the active method).
        KeyCode::Char('t') | KeyCode::Char('T') => {
            restore_begin_target_edit(st);
            true
        }
        KeyCode::Char('d') | KeyCode::Char('D') => {
            // Bug 3b1e608-1: `d` now runs the AUTOMATIC scan (the day-dir
            // text prompt is retired — "the automatic scan is the best
            // method", Kyo). Same action as `r` without a day loaded.
            crate::tui::restoretab::scanpicker::restore_find_backups(st);
            true
        }
        // Inc ④: `r` is context-aware — with a day loaded it
        // reloads it; without one it RE-RUNS the discovery (the
        // retry key of the "connect + mount" panel, and the
        // replacement for the retired `f` key).
        KeyCode::Char('r') | KeyCode::Char('R') => {
            let day_loaded = st
                .restore
                .as_ref()
                .map(|rd| !rd.day.day_dir.as_os_str().is_empty())
                .unwrap_or(false);
            if day_loaded {
                restore_reload_day(st);
            } else {
                restore_find_backups(st);
            }
            true
        }
        // P8 8e.3: browse the ACTIVE borg archive of the source row
        // under the cursor (mount + drillable overlay).
        KeyCode::Char('b') | KeyCode::Char('B') => {
            restore_begin_browse(st);
            true
        }
        // Stage (g): bare-metal mode toggle. `b` stays browse —
        // E is the mode key (forced on in a live env).
        KeyCode::Char('E') => {
            restore_toggle_baremetal(st);
            true
        }
        // Inc ④ (Kyo 12-21): the `f` key is RETIRED — entering
        // restore mode runs the discovery automatically and `r`
        // re-runs it (see above); no dedicated find key needed.
        // Some terminals/SSH stacks report Enter as CR/LF — accept all.
        // Stage (g): in bare-metal mode with no disk picked yet,
        // Enter opens the disk picker instead of the confirm.
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            if st.restore_baremetal {
                if st.restore_baremetal_disk.is_none() {
                    // Kyo 12-22#B3: START-path picker — a pick leads
                    // straight into the ERASE prompt.
                    open_disk_picker(st, true);
                } else if !st.restore_baremetal_armed {
                    // Kyo df2315e#B5: the ERASE arming belongs to the START
                    // path — picking/changing the disk never opens it.
                    crate::tui::restoretab::disks::open_erase_prompt(st);
                } else {
                    restore_begin_confirm(st);
                }
            } else {
                restore_begin_confirm(st);
            }
            true
        }
        // Kyo 1aaca6d#B4: `C` ALWAYS works — it turns bare-metal ON if it
        // was off, clears any stuck target (the abort case) and reopens
        // the picker. (eb158ad#Q1 history: it used to be refused outside
        // bare-metal mode; Kyo wants the button visible AND working in all
        // states.) 't'/'T' is the per-source target edit, 'd'/'D' the day
        // scan — hence 'C'.
        KeyCode::Char('C') => {
            st.restore_baremetal = true;
            st.restore_baremetal_disk = None;
            st.restore_baremetal_armed = false;
            open_disk_picker(st, false);
            true
        }
        _ => false,
    };
    handled
}

#[cfg(test)]
mod tests {
    use super::*;

    /// eb158ad#Q1: in bare-metal mode with a target already picked (the
    /// post-abort case), `C` clears the stuck disk so the picker can be
    /// re-run for a DIFFERENT target. The clear is hermetic; whether the
    /// picker re-opens depends on the host's lsblk, so we only assert the
    /// clear + that we did NOT take the "mode is off" refusal branch.
    #[test]
    fn c_key_clears_a_picked_target_disk() {
        let mut st = State::new(None);
        st.menu = None;
        st.tab = 3;
        st.restore_baremetal = true;
        st.restore_baremetal_disk = Some(std::path::PathBuf::from("/dev/sda"));
        let ev = KeyEvent::new(KeyCode::Char('C'), KeyModifiers::NONE);
        assert!(key_restore_tab(&mut st, ev), "C is consumed");
        assert!(
            st.restore_baremetal_disk.is_none(),
            "stuck target cleared for re-pick"
        );
        assert!(
            !st.msg.contains("bare-metal mode is off"),
            "did not take the refusal branch: {}",
            st.msg
        );
    }

    /// Kyo 1aaca6d#B4: `C` no longer refuses outside bare-metal mode —
    /// it turns bare-metal ON, clears the target and reopens the picker.
    /// The picker-open itself depends on the host's lsblk (same hermetic
    /// line as `c_key_clears_a_picked_target_disk`), so we assert the
    /// flags + that the old refusal branch is gone.
    #[test]
    fn c_key_enables_baremetal_and_opens_picker() {
        let mut st = State::new(None);
        st.menu = None;
        st.tab = 3;
        st.restore_baremetal = false;
        let ev = KeyEvent::new(KeyCode::Char('C'), KeyModifiers::NONE);
        assert!(key_restore_tab(&mut st, ev), "C is consumed");
        assert!(st.restore_baremetal, "bare-metal turned on");
        assert!(
            st.restore_baremetal_disk.is_none(),
            "target cleared for re-pick"
        );
        assert!(
            !st.msg.contains("bare-metal mode is off"),
            "old refusal branch gone: {}",
            st.msg
        );
    }
}
