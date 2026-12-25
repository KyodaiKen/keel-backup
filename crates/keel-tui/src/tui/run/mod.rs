//! Terminal lifecycle: `run_app` sets up raw mode / alt screen and
//! drives `run_loop` (input -> events -> redraw) until quit. The
//! event-loop body lives here; the per-overlay key blocks (dialog,
//! menu, picker, switcher, prompts, field editor, restore overlays)
//! are separate `layers` functions — one file each would have been
//! noise, they share the swallow-first idiom and live in `layers.rs`.

use std::io::{self, Stdout};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use anyhow::{Context, Result};
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use keel_core::profile;
use crate::tui::dialogs;
use crate::tui::events::{elevate_auth, finish_run, interrupt_restore, interrupt_run, spawn_elevated_run, spawn_run, start_restore};
use crate::tui::mouse::{mouse_double_click, mouse_down, mouse_up};
use crate::tui::planview::{pv_back, pv_key, PvMode};
use crate::tui::profile_save::save_profile;
use crate::tui::profiles::{open_picker, open_switcher, seed_suggested};
use crate::tui::render::render;
use crate::tui::state::{NamePrompt, NamePurpose, State, TabScope};

mod layers;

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

    // eb158ad#B3: LIVE environment (live USB / container) — the auto-seed
    // above describes the LIVE root, which is exactly what an offline
    // backup must NOT capture (its GPT source even fails to build on an
    // overlay root → invalid plan → `b` dead-ended). The offline source
    // picker therefore has to run before anything useful — but NOT here:
    // Kyo 1aaca6d#B1 found the startup open covered the greeting menu
    // (keys went to the invisible picker underneath). It now opens when
    // the menu's Manage/Start entries fire (menu.rs `maybe_open_offline_
    // source`) and via the `y` start-confirm path below. The seed itself
    // stays — mount_and_remap decides re-seed vs remap.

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
                keel_core::restore::discover::teardown_held();
                return Err(e);
            }
        };

        match action {
            LoopAction::Quit => {
                keel_core::restore::discover::teardown_held();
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
    // eb158ad#C2: double-click detection — the last press's spot + time.
    // crossterm has no DoubleClick event kind on Unix; every press
    // arrives individually, so the second one is synthesized here.
    let mut last_click: Option<(u16, u16, std::time::Instant)> = None;
    loop {
        // B2/Q: `pending_confirm_click` lives ONLY within one mouse-Up
        // iteration — the confirm-overlay / tool-check buttons stash their
        // mirrored key and the Up arm consumes it via a synthetic
        // KeyEvent. A stash that survives to the next iteration is stale
        // (the KEYBOARD path activated the dialog choice — it has no
        // consumer) and would fire an unintended `y` on the next mouse
        // click anywhere — clear it here, before any event is read.
        shared.lock().expect("state lock").pending_confirm_click = None;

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
        // Read AND clear in one breath. A flag that stays set re-arms the
        // interrupt forever: every path below `continue`s straight back to
        // the top, so the loop would SIGINT the child and SPAWN A WATCHDOG
        // THREAD on every pass — with no draw/poll/sleep in between, a
        // tight loop at 100% CPU on one core (bug 3b1e608-6, Kyo's abort
        // field test; latent since inc ⑥ — the Abort button was never
        // fired until then).
        let abort = {
            let mut st = shared.lock().expect("state lock");
            let a = st.pending_abort;
            st.pending_abort = false;
            a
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
                keel_core::engine::cleanup::kill_tracked_children();
                let _ = keel_core::engine::cleanup::delete_all_tracked();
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
                        // eb158ad#C2: a second press on the SAME spot within
                        // the double-click window = double-click — the row
                        // then opens its edit (the row BODY only; the
                        // checkbox sub-rect already toggled on the first
                        // press and must not cancel itself out).
                        let now = std::time::Instant::now();
                        let double = last_click
                            .map(|(c, r, t)| {
                                c == col
                                    && r == row
                                    && now.duration_since(t) <= std::time::Duration::from_millis(500)
                            })
                            .unwrap_or(false);
                        last_click = Some((col, row, now));
                        mouse_down(&mut st, col, row);
                        if double {
                            mouse_double_click(&mut st, col, row);
                        }
                        continue;
                    }
                    MouseEventKind::Up(_) => {
                        mouse_up(&mut st, col, row);
                        // Kyo 1aaca6d#B3: a confirm-overlay button click
                        // stashed its mirrored key — feed it through the
                        // existing confirm decision path below (spawn /
                        // elevation needs `shared` + LoopAction, which the
                        // mouse arm cannot reach).
                        match st.pending_confirm_click.take() {
                            Some(code) => KeyEvent::new(code, KeyModifiers::NONE),
                            None => continue,
                        }
                    }
                    MouseEventKind::Drag(_) | MouseEventKind::Moved => {
                        // Leaving the pressed button cancels the click
                        // (it raises again) — the contract's mouse-out rule.
                        if st.hits.pressed.is_some() && !st.hits.press_contains(col, row) {
                            st.hits.release();
                        }
                        // Hover highlight follows the cursor (button_at
                        // only hit-tests ENABLED buttons — greyed ones
                        // never highlight). Outside every open overlay's
                        // rect: no hover (nothing behind a modal may light
                        // up — Kyo 12-22 click-through).
                        st.hits.hover = if st.hits.click_blocked(col, row) {
                            None
                        } else {
                            st.hits.button_at(col, row).map(str::to_string)
                        };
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

        // Overlay key layers (swallow-first, in the original order) —
        // each returns true when it consumed the event.
        if layers::key_dialog(&mut st, ev)
            || layers::key_offline(&mut st, ev)
            || layers::key_menu(&mut st, ev)
            || layers::key_picker(&mut st, ev)
            || layers::key_switcher(&mut st, ev)
            || layers::key_name_prompt(&mut st, ev)
            || layers::key_field_editor(&mut st, ev)
            || layers::key_restore_prompt(&mut st, ev)
            || layers::key_restore_scan(&mut st, ev)
            || layers::key_restore_disks(&mut st, ev)
            || layers::key_browse(&mut st, ev)
        {
            continue;
        }

        // P8 8e.2: the restore confirm overlay — needs `shared` (spawn)
        // and LoopAction::Elevate, so it stays in the loop body.
        if st.restore_confirm.is_some() {
            use crate::tui::restoretab::{
                restore_confirm_key, restore_spawn_inputs, write_selection_file, ConfirmKeyResult,
            };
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
        if layers::key_restore_tab(&mut st, ev) {
            continue;
        }

        // TUI rework 2026-12-21: ESC from an idle mode screen returns to
        // the greeting menu (concept: wrong-entry recovery) — through
        // pv_back, so unsaved profile changes raise the save/discard/
        // cancel modal first (Kyo 15:32) and a running process raises the
        // abort modal (inc ⑥). `q` keeps the existing quit-guard flow.
        if ev.code == KeyCode::Esc && !st.running && !st.restore_running {
            pv_back(&mut st);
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
                    // Bug 3b1e608-2: in a LIVE environment the plan's tree
                    // sources point at the LIVE system — the offline source
                    // picker must run first (mount ro + remap) unless an
                    // offline source is already mounted. The picker sits on
                    // top of the confirm layer (key_offline + render).
                    // B2/Q: it runs BEFORE the root check / tool gate — the
                    // remap swaps the methods (btrfs → squashfs/tar), so the
                    // gate must see the FINAL plan. Side effect (accepted):
                    // a non-root live user now sees the picker first and the
                    // mount fails with mount(8)'s reason — the old order
                    // elevated and ran the UNREMAPMED plan (backing up the
                    // live system), which was the worse bug.
                    if st.offline_mount.is_none()
                        && crate::tui::restoretab::disks::live_env_reason().is_some()
                    {
                        crate::tui::offline::open_source_picker(&mut st);
                        continue;
                    }
                    // B2/Q (Kyo 2026-12-22): the tool preflight gate — normal
                    // live ISOs ship no borg/mksquashfs, and the per-method
                    // runtime gates only surface that mid-run. The gate checks
                    // every tool the plan's methods need (which + smoke test)
                    // and opens the verdict dialog on anything missing;
                    // "Start anyway" overrides (pf:go). The per-method gates
                    // stay as the last line of defence.
                    if !st.preflight_ok {
                        match crate::tui::preflight::gate(&mut st) {
                            crate::tui::preflight::Gate::Ready => {}
                            crate::tui::preflight::Gate::Dialog => continue,
                        }
                    }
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
            // eb158ad#B4: `D` moved to the plan view (Remove — the (⬆D)
            // button shortcut); here only `d` stays (Dest picker).
            KeyCode::Char('d') => {
                if !st.running {
                    open_picker(&mut st);
                }
            }
            KeyCode::Char('o') | KeyCode::Char('O') => {
                if !st.running {
                    // eb158ad#B3: in a live environment (or with an offline
                    // source already mounted) `o` opens the offline source
                    // picker instead of seeding from the LIVE root — the
                    // seed would describe the wrong machine. The new
                    // [Source] button mirrors the key.
                    if st.offline_mount.is_some()
                        || crate::tui::restoretab::disks::live_env_reason().is_some()
                    {
                        crate::tui::offline::open_source_picker(&mut st);
                    } else {
                        seed_suggested(&mut st);
                    }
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
                    keel_core::engine::cleanup::kill_tracked_children();
                    let _ = keel_core::engine::cleanup::delete_all_tracked();
                    return Ok(LoopAction::Quit);
                }
                drop(st);
                return Ok(LoopAction::Quit);
            }
            _ => {}
        }
    }
}
