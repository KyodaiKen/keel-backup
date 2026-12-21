//! Terminal lifecycle: `run_app` sets up raw mode / alt screen and
//! drives `run_loop` (input -> events -> redraw) until quit.

use std::io::{self, Stdout};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use anyhow::{Context, Result};
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use crate::profile;
use crate::tui::dialogs;
use crate::tui::events::{elevate_auth, finish_run, interrupt_restore, interrupt_run, spawn_elevated_run, spawn_run, start_restore};
use crate::tui::menu;
use crate::tui::mouse::{mouse_down, mouse_up};
use crate::tui::field_editor::apply_field_edit;
use crate::tui::fields::{FieldId, field_value, visible_fields};
use crate::tui::planview::{pv_key, PvMode};
use crate::tui::profile_save::{save_profile, save_profile_named};
use crate::tui::profiles::{create_profile_named, open_picker, open_switcher, picker_stamp, seed_suggested, switch_to_profile, valid_profile_name};
use crate::tui::render::render;
use crate::tui::restoretab::{
    open_restore_day_prompt, restore_begin_confirm, restore_begin_target_edit, restore_confirm_key,
    restore_down, restore_prompt_submit, restore_reload_day,
    restore_spawn_inputs, restore_toggle, restore_toggle_baremetal, restore_up,
    write_selection_file, ConfirmKeyResult,
};
use crate::tui::restoretab::browse::{
    browse_back, browse_down, browse_enter, browse_refresh, browse_up, restore_begin_browse,
    restore_browse_close,
};
use crate::tui::restoretab::disks::{
    disk_close, disk_down, disk_enter, disk_up, open_disk_picker,
};
use crate::tui::restoretab::scanpicker::{
    restore_find_backups, scan_close, scan_down, scan_enter, scan_rescan, scan_up,
};
use crate::tui::srcdrill::{apply_src_field_edit, apply_src_list_edit, back_from_source, begin_src_edit, drill_into_source};
use crate::tui::srcfields::src_fields;
use crate::tui::srcpickers::list_toggle;
use crate::tui::state::{NamePrompt, NamePurpose, State, TabScope};

/// What ended the event loop: the user quit, or they confirmed a run while
/// unprivileged and the terminal needs to be free for `sudo -v` (#11).
pub(crate) enum LoopAction {
    Quit,
    Elevate,
}

pub fn run_app(profile_ref: Option<String>) -> Result<()> {
    // TUI rework 2026-12-21 (Kyo 15:22 crash report): a panic used to skip
    // the teardown below and leave the terminal in RAW MODE + MOUSE
    // CAPTURE — every mouse event then printed as escape-sequence text and
    // Ctrl-C was ignored (ISIG off). The hook restores the terminal FIRST,
    // then lets the previous hook print the panic — a crash can never brick
    // the console again.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::event::DisableMouseCapture,
        );
        let _ = crossterm::terminal::disable_raw_mode();
        // Show the cursor again (crossterm 0.28 has no ShowCursor command —
        // the escape is all it ever was).
        use std::io::Write;
        let _ = write!(std::io::stdout(), "\x1b[?25h");
        prev_hook(info);
    }));

    let shared = Arc::new(Mutex::new(State::new(profile_ref.clone())));

    // Onboarding (#14): a truly fresh machine — no default profile AND no
    // named profiles — gets a starting profile seeded from detection
    // automatically: in memory only, never written (the quit guard + `s`
    // protect it). A machine that already has profiles (even named ones the
    // default lookup doesn't load, or a broken profile) is left alone: an
    // explicit --profile that's missing is the user's to fix, and a profile
    // that exists but fails to parse must surface its error.
    if profile_ref.is_none() && !profile::has_any() {
        let mut guard = shared.lock().expect("state lock");
        seed_suggested(&mut guard);
    }

    loop {
        enable_raw_mode().context("enabling raw mode (is this a terminal?)")?;
        let mut stdout: Stdout = io::stdout();
        // TUI rework 2026-12-21: mouse capture is ON for the whole session
        // (the concept's big directive — every shortcut becomes a clickable
        // button). Teardown below releases it with the alternate screen.
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
        let backend = CrosstermBackend::new(stdout);
        let mut term = Terminal::new(backend)?;

        let result = run_loop(&mut term, &shared);

        let _ = term.show_cursor();
        execute!(term.backend_mut(), LeaveAlternateScreen, DisableMouseCapture)?;
        disable_raw_mode()?;
        let action = match result {
            Ok(a) => a,
            Err(e) => {
                // Q③: the TUI's normal-exit teardown for the e1 discovery
                // auto-mounts (held guards). Signal/SIGKILL leaks fall to
                // the next restore run's startup sweep.
                crate::restore::discover::teardown_held();
                return Err(e);
            }
        };

        match action {
            LoopAction::Quit => {
                crate::restore::discover::teardown_held();
                return Ok(());
            }
            LoopAction::Elevate => {
                // #11: the terminal is free — `sudo -v` gets a clean password
                // prompt (no raw mode, no alt screen). On success, re-enter
                // the loop and auto-start the elevated run (no second
                // confirmation). The State survives the teardown, so nothing
                // is lost. On failure, elevate_auth already logged the
                // reason — the loop just re-enters with the note visible.
                //
                // 8e.2: the elevation may be for a RESTORE (the selection
                // file is stashed in `pending_restore_elevated`) — run_loop
                // checks that FIRST, so pending_elevated (the backup run)
                // must stay clear while a restore payload is pending.
                if elevate_auth(&shared) {
                    let mut st = shared.lock().expect("state lock");
                    // pending_elevated is the BACKUP-run flag — only set it
                    // when neither a restore payload nor an install op is
                    // waiting (both are handled by run_loop themselves).
                    if st.pending_restore_elevated.is_none() && st.pending_install.is_none() {
                        st.pending_elevated = true;
                    }
                } else {
                    // Auth failed — drop the restore payload and the install
                    // op (the reason is already in the log via fail_log).
                    let mut st = shared.lock().expect("state lock");
                    st.pending_restore_elevated = None;
                    st.pending_install = None;
                }
            }
        }
    }
}

pub(crate) fn run_loop(
    term: &mut Terminal<CrosstermBackend<Stdout>>,
    shared: &Arc<Mutex<State>>,
) -> Result<LoopAction> {
    loop {
        // Inc ⑤: the menu armed an install/uninstall/repair — hand the
        // terminal back to run_app for a clean `sudo -v` prompt (no raw
        // mode, no alt screen). Checked FIRST: the op must not run while
        // any other elevation flow is in flight.
        let want_install_elevate = {
            let mut st = shared.lock().expect("state lock");
            let w = st.install_elevate;
            st.install_elevate = false;
            w
        };
        if want_install_elevate {
            return Ok(LoopAction::Elevate);
        }

        // P8 8e.2: `sudo -v` succeeded for a RESTORE — spawn the elevated
        // restore child (the selection file was written before the terminal
        // went to sudo). Checked BEFORE pending_elevated: run_app only sets
        // pending_elevated when no restore payload is pending.
        let restore_payload = {
            let mut st = shared.lock().expect("state lock");
            st.pending_restore_elevated.take()
        };
        if let Some((day_dir, sel_file, disk)) = restore_payload {
            start_restore(shared.clone(), day_dir, sel_file, true, disk);
            continue;
        }

        // Inc ⑤: `sudo -v` succeeded for an install/uninstall/repair —
        // perform it NOW. Outside the state lock: the ops spawn sudo
        // children and touch the filesystem; holding the lock across that
        // would stall the whole UI (the loop is single-threaded anyway,
        // but the lock discipline stays honest). Afterwards: result into
        // the status bar + the menu re-opens with a fresh probe (the
        // Install/Uninstall/Repair entries re-evaluate on every open).
        let install_op = {
            let mut st = shared.lock().expect("state lock");
            st.pending_install.take()
        };
        if let Some(op) = install_op {
            let msg = crate::tui::install::perform(&op);
            let mut st = shared.lock().expect("state lock");
            st.msg = msg;
            crate::tui::menu::open(&mut st);
            continue;
        }

        // Inc ⑥: the abort modal's Abort button fired — interrupt the
        // running process (same semantics as the old double-press, now
        // button-driven). Restore: the child gets the interrupt and the
        // TUI STAYS (P8 8e.2: a running restore is interrupted, never
        // abandoned — quitting would SIGPIPE it). Backup: elevated child
        // → SIGINT (its handler deletes in-flight snapshots, exits 130);
        // in-process → kill the tracked engine children FIRST (they hold
        // the snapshots open — deleting under them fails EBUSY), delete
        // the tracked snapshots, then QUIT (the run thread lives in this
        // process — there is no staying after an in-process abort).
        let abort = {
            let st = shared.lock().expect("state lock");
            st.pending_abort
        };
        if abort {
            let restore_running = shared.lock().expect("state lock").restore_running;
            let backup_running = shared.lock().expect("state lock").running;
            if restore_running {
                interrupt_restore(shared);
                continue;
            }
            if backup_running {
                let elevated = shared.lock().expect("state lock").run_pid.is_some();
                if elevated {
                    interrupt_run(shared);
                    continue;
                }
                crate::engine::cleanup::kill_tracked_children();
                let _ = crate::engine::cleanup::delete_all_tracked();
                return Ok(LoopAction::Quit);
            }
            // The run finished between the modal and the click — nothing
            // to abort; say so instead of failing silently.
            let mut st = shared.lock().expect("state lock");
            st.msg = "the run already finished — nothing to abort".into();
            continue;
        }

        // #11: `sudo -v` succeeded and run_app re-entered the loop — start
        // the elevated run now (no second confirmation).
        let want_elevated = {
            let mut st = shared.lock().expect("state lock");
            let w = st.pending_elevated;
            st.pending_elevated = false;
            w
        };
        if want_elevated {
            if let Err(e) = spawn_elevated_run(shared.clone()) {
                let r: anyhow::Result<()> = Err(e);
                let mut st = shared.lock().expect("state lock");
                finish_run(&mut st, &r);
            }
            continue;
        }

        // Deferred exit flag — checked EVERY iteration, not just on events:
        // a poll-timeout `continue` skips the event dispatch below, so a
        // menu/dialog "Quit" with an idle terminal would otherwise hang the
        // loop drawing forever (the pty smoke test caught exactly that).
        if shared.lock().expect("state lock").quit_requested {
            return Ok(LoopAction::Quit);
        }

        term.draw(|f| render(f, &mut shared.lock().expect("state lock")))?;

        if !event::poll(Duration::from_millis(60))? {
            continue;
        }
        // TUI rework 2026-12-21 (mouse layer): wheel events become the
        // arrow keys the dispatch below already handles (the terminal's
        // own wheel→arrow translation is GONE while mouse capture is on —
        // this is the only wheel path now). Click/drag/move events drive
        // the button sink/raise + row-select registry and never reach the
        // key dispatch.
        let ev: KeyEvent = match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Press => k,
            Event::Mouse(m) => {
                let (col, row) = (m.column, m.row);
                let mut st = shared.lock().expect("state lock");
                match m.kind {
                    MouseEventKind::ScrollUp => KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
                    MouseEventKind::ScrollDown => KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
                    MouseEventKind::Down(_) => {
                        mouse_down(&mut st, col, row);
                        continue;
                    }
                    MouseEventKind::Up(_) => {
                        mouse_up(&mut st, col, row);
                        continue;
                    }
                    MouseEventKind::Drag(_) | MouseEventKind::Moved => {
                        // Leaving the pressed button cancels the click
                        // (it raises again) — the contract's mouse-out rule.
                        if st.hits.pressed.is_some() && !st.hits.press_contains(col, row) {
                            st.hits.release();
                        }
                        // Hover highlight follows the cursor (button_at
                        // only hit-tests ENABLED buttons — greyed ones
                        // never highlight).
                        st.hits.hover = st.hits.button_at(col, row).map(str::to_string);
                        continue;
                    }
                    _ => continue,
                }
            }
            _ => continue,
        };

        let mut st = shared.lock().expect("state lock");

        // Deferred exit flag: the menu/dialog "Quit" (the mouse path can't
        // return a LoopAction) — honoured here, top of every iteration.
        if st.quit_requested {
            return Ok(LoopAction::Quit);
        }

        // The generic dialog layer — same swallow-first pattern. AHEAD of
        // the menu layer (Kyo 15:32): the unsaved-changes guard opens OVER
        // the greeting menu, and a modal that can't receive keys is a trap.
        if st.dialog.is_some() {
            match ev.code {
                KeyCode::Up => dialogs::choice_move(&mut st, -1),
                KeyCode::Down => dialogs::choice_move(&mut st, 1),
                KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                    dialogs::choice_activate_current(&mut st)
                }
                KeyCode::Esc => st.dialog = None,
                _ => {}
            }
            continue;
        }

        // TUI rework 2026-12-21: the greeting menu is the root screen —
        // it swallows keys while open, ahead of every other layer.
        if st.menu.is_some() {
            match ev.code {
                KeyCode::Up => menu::menu_move(&mut st, -1),
                KeyCode::Down => menu::menu_move(&mut st, 1),
                // Some terminals/SSH stacks report Enter as CR/LF.
                KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                    menu::activate_current(&mut st)
                }
                // q/Esc at the root = the Quit entry — but while a run is
                // active the abort modal comes first (inc ⑥: quitting
                // from the menu would SIGPIPE the child mid-run).
                KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                    let restore = st.restore_running;
                    if st.running || restore {
                        dialogs::open_running_guard(&mut st, restore);
                    } else {
                        menu::activate_quit(&mut st)
                    }
                }
                _ => {}
            }
            continue;
        }

        // destination picker layer (#5b) — swallows its own keys first, so
        // q/Esc close the picker instead of quitting.
        if st.picker.is_some() {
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
                    picker_stamp(&mut st)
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
            continue;
        }

        // profile switcher layer (#18) — same swallow-first pattern.
        if st.switcher.is_some() {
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
                    switch_to_profile(&mut st);
                }
                KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                    st.switcher = None;
                    st.msg = "profile switcher closed".into();
                }
                _ => {
                    st.msg = "switcher open — ↑↓ move · Enter switches · Esc/q close".into();
                }
            }
            continue;
        }

        // new-profile name prompt (#18) — hand-rolled text input, BEFORE the
        // quit handler so Esc cancels the prompt instead of quitting, and `q`
        // types as a letter. Enter/CR/LF are matched before the generic Char
        // arm, so they submit instead of typing.
        if st.name_prompt.is_some() {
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
                                    create_profile_named(&mut st, &clean, target);
                                }
                                NamePurpose::SaveAs => save_profile_named(&mut st, target),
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
            continue;
        }

        // settings field editor (#18 Inc 4b + 4c) — swallows its own keys:
        // list mode navigates, edit mode types. Before the quit handler so
        // `q` closes the editor instead of quitting, and Esc steps back
        // instead of quitting.
        if st.field_editor.is_some() {
            // Excludes builder (Inc 4e): CRUD list + add/edit prompt with
            // live normalization. Swallows every key while open.
            let in_excl = st
                .field_editor
                .as_ref()
                .map(|fe| fe.excl_edit.is_some())
                .unwrap_or(false);
            if in_excl {
                crate::tui::excl::excl_key(&mut st, ev.code);
                continue;
            }
            // Candidate builder (#5): CRUD list for destination.candidates.
            // Swallows every key while open — same idiom as the excludes one.
            let in_cand = st
                .field_editor
                .as_ref()
                .map(|fe| fe.cand_edit.is_some())
                .unwrap_or(false);
            if in_cand {
                crate::tui::cands::cand_key(&mut st, ev.code);
                continue;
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
                            apply_src_list_edit(&mut st);
                        }
                    }
                    KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                        apply_src_list_edit(&mut st);
                    }
                    KeyCode::Esc => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            fe.list_edit = None;
                        }
                        st.msg = "pick cancelled".into();
                    }
                    _ => {}
                }
                continue;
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
                            apply_src_field_edit(&mut st);
                        } else {
                            apply_field_edit(&mut st);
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
                            begin_src_edit(&mut st);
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
                                            crate::tui::cands::open_cand_builder(&mut st);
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
                                drill_into_source(&mut st, sel - nfields);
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
                            back_from_source(&mut st);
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
                            save_profile(&mut st);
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
            continue;
        }

        // P8 8e: the restore tab's text input (day-dir prompt / target
        // edit) swallows keys first — same layer idiom as the picker.
        if st.restore_prompt.is_some() {
            match ev.code {
                KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                    restore_prompt_submit(&mut st);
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
            continue;
        }

        // P9: the day-scan picker swallows its own keys — ↑↓ move ·
        // Enter loads · r rescans · Esc/q closes (house pattern: the
        // overlay owns its key block). Sits above the browse/confirm
        // layers: it only ever opens from the day-dir prompt.
        if st.restore_scan.is_some() {
            match ev.code {
                KeyCode::Up => scan_up(&mut st),
                KeyCode::Down => scan_down(&mut st),
                KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => scan_enter(&mut st),
                KeyCode::Char('r') | KeyCode::Char('R') => scan_rescan(&mut st),
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => scan_close(&mut st),
                _ => {}
            }
            continue;
        }

        // Stage (g): the bare-metal disk picker swallows its own keys —
        // ↑↓ move · Enter picks (opens the ERASE prompt) · Esc/q closes.
        // Sits above the browse/confirm layers like the scan picker.
        if st.restore_disks.is_some() {
            match ev.code {
                KeyCode::Up => disk_up(&mut st),
                KeyCode::Down => disk_down(&mut st),
                KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => disk_enter(&mut st),
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => disk_close(&mut st),
                _ => {}
            }
            continue;
        }

        // P8 8e.3: the borg browse overlay swallows its own keys — and
        // q/Esc/Ctrl+C CLOSE + unmount here, so no quit path can ever fall
        // through to the global handlers with a FUSE mount still up.
        if st.browse.is_some() {
            let is_ctrl_c = ev.code == KeyCode::Char('c')
                && ev.modifiers.contains(crossterm::event::KeyModifiers::CONTROL);
            if is_ctrl_c || matches!(ev.code, KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc) {
                restore_browse_close(&mut st);
                continue;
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
                        restore_browse_close(&mut st);
                    } else if let Some(b) = st.browse.as_mut() {
                        browse_back(b);
                    }
                }
                KeyCode::Char('r') | KeyCode::Char('R') => {
                    if let Some(b) = st.browse.as_mut() { browse_refresh(b); }
                }
                _ => {}
            }
            continue;
        }

        // P8 8e.2: the restore confirm overlay — swallows its own keys
        // (house pattern). y = start (elevating via `sudo -v` first when
        // root is on the table), s = start unprivileged, n/Esc = cancel
        // (consent-abort: nothing ran).
        if st.restore_confirm.is_some() {
            let action = restore_confirm_key(&mut st, ev.code);
            if let ConfirmKeyResult::Stay = action {
                continue;
            }
            let Some((day_dir, sel)) = restore_spawn_inputs(&st) else {
                st.msg = "no day loaded — press d first".into();
                st.restore_confirm = None;
                continue;
            };
            let sel_file = match write_selection_file(sel) {
                Ok(f) => f,
                Err(e) => {
                    st.msg = format!("selection file: {e:#}");
                    continue;
                }
            };
            // Stage (g): the bare-metal target disk rides along (None =
            // normal restore — the child gets no --baremetal arg).
            let disk = st.restore_baremetal_disk.clone();
            st.restore_confirm = None;
            if matches!(action, ConfirmKeyResult::Elevate) {
                // Root is on the table: hand the terminal to `sudo -v`
                // (clean prompt), then run_loop re-enters and spawns the
                // elevated child from the stashed payload.
                st.pending_restore_elevated = Some((day_dir, sel_file, disk));
                drop(st);
                return Ok(LoopAction::Elevate);
            }
            let shared_c = shared.clone();
            drop(st);
            start_restore(shared_c, day_dir, sel_file, false, disk);
            continue;
        }

        // TUI rework ③ (concept 2026-12-21): the consolidated plan+options
        // view owns the keys on tab 1 — navigation, inline editing, the
        // source/method toggles, and the view-local s/r/p/n/d arms. The
        // inline prompt (when open) swallows EVERY key. Everything else
        // (1-4, q, Esc, o, Ctrl+C …) falls through to the global match.
        if st.tab == 1 && !st.confirm_start && pv_key(&mut st, ev.code) {
            continue;
        }

        // P8 8e: restore-tab keys (tab 4 after #05 removed the profile
        // tab). Consumed keys stop here; the rest (1-4, q, s, Ctrl+C …)
        // fall through to the global match.
        if st.tab == 3 {
            // P8 8e.2: while a restore child runs the tab is a spectator —
            // its output streams to the backup tab. Inc ⑥: q/Esc fall
            // through to the global abort modal; every other key stays
            // swallowed.
            if st.restore_running
                && !matches!(
                    ev.code,
                    KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc
                )
            {
                st.msg = "restore running — q/Esc opens the abort dialog".into();
                continue;
            }
            let handled = match ev.code {
                KeyCode::Up => { restore_up(&mut st); true }
                KeyCode::Down => { restore_down(&mut st); true }
                KeyCode::Char(' ') | KeyCode::Char('x') | KeyCode::Char('X') => {
                    restore_toggle(&mut st);
                    true
                }
                // ③: `m` retired — the restore tab's Method rows are
                // radio checkboxes now (space/x picks the active method).
                KeyCode::Char('t') | KeyCode::Char('T') => {
                    restore_begin_target_edit(&mut st);
                    true
                }
                KeyCode::Char('d') | KeyCode::Char('D') => {
                    open_restore_day_prompt(&mut st);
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
                        restore_reload_day(&mut st);
                    } else {
                        restore_find_backups(&mut st);
                    }
                    true
                }
                // P8 8e.3: browse the ACTIVE borg archive of the source row
                // under the cursor (mount + drillable overlay).
                KeyCode::Char('b') | KeyCode::Char('B') => {
                    restore_begin_browse(&mut st);
                    true
                }
                // Stage (g): bare-metal mode toggle. `b` stays browse —
                // E is the mode key (forced on in a live env).
                KeyCode::Char('E') => {
                    restore_toggle_baremetal(&mut st);
                    true
                }
                // Inc ④ (Kyo 12-21): the `f` key is RETIRED — entering
                // restore mode runs the discovery automatically and `r`
                // re-runs it (see above); no dedicated find key needed.
                // Some terminals/SSH stacks report Enter as CR/LF — accept all.
                // Stage (g): in bare-metal mode with no disk picked yet,
                // Enter opens the disk picker instead of the confirm.
                KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                    if st.restore_baremetal && st.restore_baremetal_disk.is_none() {
                        open_disk_picker(&mut st);
                    } else {
                        restore_begin_confirm(&mut st);
                    }
                    true
                }
                _ => false,
            };
            if handled {
                continue;
            }
        }

        // TUI rework 2026-12-21: ESC from an idle mode screen returns to
        // the greeting menu (concept: wrong-entry recovery) — through
        // pv_back, so unsaved profile changes raise the save/discard/
        // cancel modal first (Kyo 15:32) and a running process raises the
        // abort modal (inc ⑥). `q` keeps the existing quit-guard flow.
        if ev.code == KeyCode::Esc && !st.running && !st.restore_running {
            crate::tui::planview::pv_back(&mut st);
            continue;
        }

        // quit handling
        if ev.code == KeyCode::Char('q') || ev.code == KeyCode::Esc {
            // Inc ⑥ (concept: "running process → small modal pops up until
            // dismissed"): EVERY exit path while a run is active raises the
            // abort modal — real buttons replace the old double-press status
            // message; the interrupt itself happens at the top of the loop
            // (`pending_abort`), keeping the P8 8e.2 lessons (a running
            // child is interrupted, never abandoned; in-process aborts
            // clean up the tracked snapshots before quitting).
            let restore = st.restore_running;
            if st.restore_running || st.running {
                dialogs::open_running_guard(&mut st, restore);
                continue;
            }
            // Unsaved-profile guard (Kyo 2026-12-19): reachable whenever the
            // user made a real EDIT (destination stamp, source toggle,
            // settings editor…) without pressing `s` — never lose a change
            // silently. Seeding alone does NOT nag: a restore-only user
            // quits with `q` immediately (the seeded profile regenerates
            // from detection via `o`/`keel suggest` — nothing is lost).
            if !st.running && st.profile_dirty && st.profile_edited && !st.quit_confirm {
                st.quit_confirm = true;
                st.msg = "unsaved profile changes — press s to save, or q again to discard and quit".into();
                continue;
            }
            if !st.running || st.quit_confirm {
                if st.running {
                    // Thread keeps running in the background; we just leave the UI.
                }
                drop(st);
                return Ok(LoopAction::Quit);
            }
            st.quit_confirm = false;
            continue;
        }
        // Any key cancels a pending arm — EXCEPT Ctrl+C itself: the
        // unsaved-changes arming must survive Ctrl+C, or the second
        // Ctrl+C re-arms instead of firing (8e.2 smoke caught exactly
        // that). (Inc ⑥: the running-process double-press is gone — the
        // abort modal owns that flow now.)
        let is_ctrl_c = ev.code == KeyCode::Char('c')
            && ev.modifiers.contains(crossterm::event::KeyModifiers::CONTROL);
        if !is_ctrl_c {
            st.quit_confirm = false;
        }

        // confirmation layer
        if st.confirm_start {
            match ev.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    if !st.is_root {
                        // #11: the run needs root — don't spawn one that would
                        // just fail the root check; hand the terminal to
                        // `sudo -v` instead. The child re-reads the profile
                        // from disk, so unsaved edits would be silently
                        // ignored — guard, same philosophy as the quit guard.
                        if st.profile_dirty {
                            // Close the confirm layer too — while it's open it
                            // swallows `s`, so the user couldn't save from here.
                            st.confirm_start = false;
                            st.msg = "save (s) or discard profile changes before elevating — the elevated run reads the saved profile".into();
                            continue;
                        }
                        return Ok(LoopAction::Elevate);
                    }
                    let shared_c = shared.clone();
                    drop(st);
                    spawn_run(shared_c)?;
                    continue;
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    st.confirm_start = false;
                    st.msg = "start cancelled".into();
                    continue;
                }
                _ => continue,
            }
        }

        match ev.code {
            // Kyo 14:14: number keys + ←/→/Tab cycle within the VISIBLE
            // (scoped) tab set — the menu selection decides which tabs
            // exist; `st.tab` stays an absolute index.
            KeyCode::Char(c @ '1'..='4') => {
                let vis = crate::tui::state::scope_tabs(st.tab_scope);
                let n = (c as u8 - b'0') as usize;
                if let Some(&t) = vis.get(n - 1) {
                    st.tab = t;
                }
            }
            KeyCode::Left | KeyCode::BackTab => {
                let vis = crate::tui::state::scope_tabs(st.tab_scope);
                let pos = vis.iter().position(|&i| i == st.tab).unwrap_or(0);
                st.tab = vis[(pos + vis.len() - 1) % vis.len()];
            }
            KeyCode::Right | KeyCode::Tab => {
                let vis = crate::tui::state::scope_tabs(st.tab_scope);
                let pos = vis.iter().position(|&i| i == st.tab).unwrap_or(0);
                st.tab = vis[(pos + 1) % vis.len()];
            }

            KeyCode::Char('i') | KeyCode::Char('I') => {
                st.cap_show_hidden = !st.cap_show_hidden;
                st.cap_sel = 0;
                st.cap_scroll = 0;
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                if !st.running {
                    let dirty = st.profile_dirty;
                    st.reload();
                    st.msg = if dirty {
                        "profile reloaded — unsaved changes discarded".into()
                    } else {
                        "profile reloaded".into()
                    };
                }
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                if !st.running {
                    open_picker(&mut st);
                }
            }
            KeyCode::Char('o') | KeyCode::Char('O') => {
                if !st.running {
                    seed_suggested(&mut st);
                }
            }
            // Profile switcher (#18): list + load another profile.
            KeyCode::Char('p') | KeyCode::Char('P') => {
                if !st.running {
                    open_switcher(&mut st);
                }
            }
            // New named profile (#18): type a name, seed from detection.
            KeyCode::Char('n') | KeyCode::Char('N') => {
                if !st.running && st.name_prompt.is_none() {
                    st.name_prompt = Some(NamePrompt {
                        title: "new profile".into(),
                        chars: Vec::new(),
                        cursor: 0,
                        purpose: NamePurpose::NewProfile,
                    });
                }
            }
            // ③ (concept 2026-12-21): `e` opens the consolidated
            // plan+options view in Manage mode — the field editor merged
            // into it (the inline prompt replaced the modal's edit mode).
            KeyCode::Char('e') | KeyCode::Char('E') => {
                if !st.running {
                    st.pv_mode = PvMode::Manage;
                    st.tab_scope = TabScope::Plans;
                    st.tab = 1;
                }
            }
            // space/x on tab 1 is consumed by planview::pv_key (the view
            // layer above) — no global arm needed.
            KeyCode::Char('s') | KeyCode::Char('S') => {
                if !st.running {
                    save_profile(&mut st);
                }
            }
            KeyCode::Up => {
                if st.tab == 0 {
                    if st.cap_sel > 0 {
                        st.cap_sel -= 1;
                    }
                    if st.cap_sel < st.cap_scroll {
                        st.cap_scroll = st.cap_sel;
                    }
                } else if st.tab == 2 {
                    if st.log_scroll == usize::MAX {
                        // was following the bottom → step one line up from
                        // the last full page (log_bottom = what the last
                        // draw computed; the view height is only known there).
                        st.log_scroll = st.log_bottom.saturating_sub(1);
                    } else {
                        st.log_scroll = st.log_scroll.saturating_sub(1);
                    }
                }
            }
            KeyCode::Down => {
                if st.tab == 0 {
                    let vis = st.visible_cap_idx();
                    if st.cap_sel + 1 < vis.len() {
                        st.cap_sel += 1;
                    }
                    let inner_h = 30; // good enough heuristic; clamped at render
                    if st.cap_sel >= st.cap_scroll + inner_h {
                        st.cap_scroll = st.cap_sel;
                    }
                } else if st.tab == 2 {
                    // Kyo 2026-12-19 (mouse-scroll bug): Down steps ONE
                    // line, exactly like Up — it must NOT jump to the
                    // bottom. The terminal translates mouse-wheel down
                    // into Down arrows, and the old `usize::MAX`
                    // follow-bottom made every wheel-click snap to the
                    // last line ("scrolling up works normally" — the
                    // asymmetry WAS the bug). Follow-bottom re-arms only
                    // when a step actually reaches the bottom page
                    // (log_bottom = the last full page offset, from the
                    // previous draw).
                    if st.log_scroll != usize::MAX {
                        let next = st.log_scroll + 1;
                        st.log_scroll = if next >= st.log_bottom {
                            usize::MAX
                        } else {
                            next
                        };
                    }
                }
            }
            KeyCode::Enter => {
                if st.tab == 2 && !st.running {
                    st.confirm_start = true;
                }
            }
            KeyCode::Char('c') if ev.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => {
                // P8 8e.2: same as q/Esc — interrupt the restore, don't
                // abandon it (see the quit-handling comment above).
                if st.restore_running {
                    if !st.quit_confirm {
                        st.quit_confirm = true;
                        st.msg = "interrupt the running restore? press Ctrl+C again to confirm".into();
                        continue;
                    }
                    st.quit_confirm = false;
                    drop(st);
                    interrupt_restore(shared);
                    continue;
                }
                if st.running && !st.quit_confirm {
                    st.quit_confirm = true;
                    st.msg = "abort the running backup? press Ctrl+C again to confirm".into();
                    continue;
                }
                // Confirmed abort (#13) — same as the q/Esc path above,
                // including the in-process snapshot cleanup (#6).
                if st.running && st.quit_confirm {
                    let elevated = st.run_pid.is_some();
                    st.quit_confirm = false;
                    drop(st);
                    if elevated {
                        interrupt_run(shared);
                        continue;
                    }
                    // In-process abort — see the q/Esc path above.
                    crate::engine::cleanup::kill_tracked_children();
                    let _ = crate::engine::cleanup::delete_all_tracked();
                    return Ok(LoopAction::Quit);
                }
                drop(st);
                return Ok(LoopAction::Quit);
            }
            _ => {}
        }
    }
}
