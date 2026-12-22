//! Generic modal dialog (TUI rework 2026-12-21): the small pop-up the
//! concept reserves for confirmations and the ESC-semantics guard
//! ("running process OR unsaved profile changes → pick abort / discard /
//! go back"). Choices are rows (click-to-select) AND buttons (click-to-
//! fire) — same contract as every other list in the rework.
//!
//! Command vocabulary (dispatched by `mouse::fire_command` / the key
//! layer in `run.rs`): `close`, `menu`, `quit` — anything else answers
//! with an honest "not wired yet" message instead of dying silently.

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use crate::tui::buttons::{button_width, wrap_buttons, BtnSpec};
use crate::tui::modals::overlay;
use crate::tui::state::State;

/// One choice row: label + the command it fires.
#[derive(Debug, Clone)]
pub(crate) struct DialogChoice {
    pub(crate) label: String,
    pub(crate) cmd: String,
}

/// The open dialog (None = closed). `sel` is the cursor; Enter / the
/// Select button / a click-release on a choice button fires it.
#[derive(Debug, Clone)]
pub(crate) struct DialogState {
    pub(crate) title: String,
    pub(crate) body: Vec<String>,
    pub(crate) choices: Vec<DialogChoice>,
    pub(crate) sel: usize,
}

impl DialogState {
    pub(crate) fn new<S: Into<String>>(title: &str, body: &[String], choices: Vec<DialogChoice>) -> Self {
        DialogState {
            title: title.into(),
            body: body.to_vec(),
            choices,
            sel: 0,
        }
    }

    /// Build from &str slices (the common call shape).
    pub(crate) fn confirm<S: AsRef<str>>(title: &str, body: &[S], choices: &[(&str, &str)]) -> Self {
        DialogState {
            title: title.into(),
            body: body.iter().map(|s| s.as_ref().to_string()).collect(),
            choices: choices
                .iter()
                .map(|(label, cmd)| DialogChoice {
                    label: (*label).into(),
                    cmd: (*cmd).into(),
                })
                .collect(),
            sel: 0,
        }
    }
}

/// Open a dialog (replaces any open one).
pub(crate) fn open(st: &mut State, d: DialogState) {
    st.dialog = Some(d);
}

/// Inc ⑥ (concept: "running process → small modal pops up until
/// dismissed"): the abort guard every exit path raises while a run is
/// active (q/Esc on mode screens, the Back buttons, the menu's Quit).
/// Replaces the old double-press status message with real buttons.
///
/// The concept also lists "go back" among the choices — NOT shipped:
/// the greeting menu would hide the live run strip AND offer a
/// second-run entry, and truly leaving the TUI kills the child (its
/// stdout pipe dies with the UI — the restore's SIGPIPE lesson). The
/// three concept choices are the union of BOTH guards: this one owns
/// "abort the process", the unsaved-changes guard owns "discard the
/// changes"; "cancel" stays put.
pub(crate) fn open_running_guard(st: &mut State, restore: bool) {
    let (title, body, abort_label) = if restore {
        (
            "Restore running",
            vec![
                "The restore child is writing to the target disk.".to_string(),
                "Interrupting stops it — files written so far stay as they are.".to_string(),
            ],
            "Interrupt restore",
        )
    } else {
        (
            "Backup running",
            vec![
                "The backup run is in flight.".to_string(),
                "Aborting signals it to clean up the in-flight snapshots (the elevated child does this itself; an in-process run exits keel).".to_string(),
            ],
            "Abort backup",
        )
    };
    open(
        st,
        DialogState::confirm(
            &title,
            &body,
            &[
                (abort_label, "run:abort"),
                ("Cancel — keep the run going", "close"),
            ],
        ),
    );
}

/// Click-to-select / keyboard cursor move on the choice rows.
pub(crate) fn choice_select(st: &mut State, idx: usize) {
    if let Some(d) = st.dialog.as_mut() {
        if idx < d.choices.len() {
            d.sel = idx;
        }
    }
}

/// Keyboard cursor move (clamped).
pub(crate) fn choice_move(st: &mut State, delta: isize) {
    if let Some(d) = st.dialog.as_mut() {
        let n = d.choices.len() as isize;
        if n == 0 {
            return;
        }
        d.sel = (d.sel as isize + delta).clamp(0, n - 1) as usize;
    }
}

/// Fire the choice under the cursor.
pub(crate) fn choice_activate_current(st: &mut State) {
    let idx = st.dialog.as_ref().map(|d| d.sel).unwrap_or(usize::MAX);
    choice_activate_index(st, idx);
}

/// Fire choice `idx` — the command vocabulary lives here (single place).
pub(crate) fn choice_activate_index(st: &mut State, idx: usize) {
    let Some(choice) = st.dialog.as_ref().and_then(|d| d.choices.get(idx)) else {
        return;
    };
    let cmd = choice.cmd.clone();
    match cmd.as_str() {
        "close" => st.dialog = None,
        "menu" => {
            st.dialog = None;
            crate::tui::menu::open(st);
        }
        "quit" => {
            st.dialog = None;
            st.quit_requested = true;
        }
        // ③: the Remove-profile confirm's destructive choice (the dialog
        // closes itself inside pv_remove_yes).
        "pv:rm-yes" => crate::tui::planview::pv_remove_yes(st),
        // Inc ⑥: the abort modal's Abort button. run_loop picks the flag
        // up at the top of the loop — the interrupt functions need the
        // Arc<Mutex<State>>, which only run.rs holds (the mouse path has
        // no access to it).
        "run:abort" => {
            st.dialog = None;
            st.pending_abort = true;
        }
        // B2/Q (Kyo 2026-12-22): the tool-check gate's "Start anyway" —
        // the override. `preflight_ok` makes the run-start path skip the
        // gate; the stashed `y` rides the confirm-overlay stash pattern
        // (mouse.rs `yes`): the mouse-Up arm turns it into a synthetic
        // KeyEvent so the existing start path (spawn / elevation, which
        // needs `shared` + LoopAction) runs. The KEYBOARD path has no
        // consumer — the run loop clears a stale stash at the top of
        // every iteration, and the user just presses `y` again (the gate
        // is now skipped).
        "pf:go" => {
            st.dialog = None;
            st.preflight_ok = true;
            st.pending_confirm_click = Some(KeyCode::Char('y'));
        }
        // Inc ⑤: the install/uninstall/repair confirms arm the op; the
        // elevation happens via LoopAction::Elevate at the top of
        // run_loop, the op itself after `sudo -v` succeeded.
        "install:go" | "repair:go" => {
            st.dialog = None;
            st.pending_install = Some(crate::tui::install::InstallOp::Install);
            st.install_elevate = true;
        }
        "uninstall:keep" | "uninstall:purge" => {
            let purge = cmd == "uninstall:purge";
            st.dialog = None;
            st.pending_install = Some(crate::tui::install::InstallOp::Uninstall { purge });
            st.install_elevate = true;
        }
        // The unsaved-changes guard (Kyo 15:32): `save:<then>` writes the
        // profile, `discard:<then>` reloads it; `then` = "menu" (ESC from
        // the view) or "quit" (the greeting menu's Quit entry).
        cmd if cmd.starts_with("save:") => {
            let then = &cmd["save:".len()..];
            crate::tui::profile_save::save_profile(st);
            if st.name_prompt.is_some() {
                // A completely new profile needs a name first — the prompt
                // owns the screen from here; the menu (if any) would
                // swallow its keys.
                st.dialog = None;
                st.menu = None;
                return;
            }
            if st.profile_dirty {
                // The save failed (its message says why) — the dialog
                // stays so the user can cancel or retry.
                return;
            }
            st.dialog = None;
            if then == "quit" {
                st.quit_requested = true;
            } else {
                crate::tui::menu::open(st);
            }
        }
        cmd if cmd.starts_with("discard:") => {
            let then = &cmd["discard:".len()..];
            st.pv_edit = None;
            st.reload();
            st.dialog = None;
            if then == "quit" {
                st.quit_requested = true;
            } else {
                crate::tui::menu::open(st);
            }
        }
        other => st.msg = format!("dialog action `{other}` — not wired yet"),
    }
}

/// Render the dialog modal: title, body lines, choice rows (click-to-
/// select) + the choice buttons below (click-to-fire).
pub(crate) fn render_dialog(f: &mut Frame, st: &mut State, area: Rect) {
    // Cloned (not borrowed) so the overlay-rect registration can take
    // `&mut st.hits` (Kyo 12-22: every modal swallows clicks outside its
    // rect — the greeting-menu rows behind a dialog stay inert too).
    let Some(d) = st.dialog.clone() else { return };

    let body_lines = d.body.len().max(1);
    let n = d.choices.len();

    // Choice buttons: one per choice, carrying the same `choice:<i>` cmds
    // the row-selection fires (click-release on a button = fire).
    let btns: Vec<BtnSpec> = d
        .choices
        .iter()
        .enumerate()
        .map(|(i, c)| BtnSpec::new(&format!("choice:{i}"), &c.label, None))
        .collect();

    let inner_w = area.width.saturating_sub(8).clamp(40, 94);
    let widths: Vec<u16> = btns
        .iter()
        .map(|b| button_width(&b.text()))
        .collect();

    // Modal height: borders + body + choice rows + gap + button bar. Width:
    // the widest of body/choices, clamped to the screen.
    let content_w = d
        .body
        .iter()
        .map(|s| s.as_str())
        .chain(d.choices.iter().map(|c| c.label.as_str()))
        .map(|s| s.chars().count() as u16 + 4)
        .max()
        .unwrap_or(20)
        .min(inner_w);
    let mw = content_w + 2;
    // The bar draws at `mw - 2` (= content_w) — wrap at THAT width, not the
    // screen-derived inner_w, or bar_h underestimates whenever the modal is
    // narrower than the clamp and the buttons overflow the frame.
    let bar_rows = if widths.is_empty() { 0 } else { wrap_buttons(&widths, content_w).len().max(1) };
    let bar_h = if widths.is_empty() {
        0
    } else {
        (bar_rows as u16) * 3 + bar_rows.saturating_sub(1) as u16
    };
    // Kyo 15:57 field report: the save-warning's buttons rendered BELOW the
    // bottom border. The old formula (`body + 1 + bar_h + 2`) forgot the `n`
    // choice rows AND the bar's +1 padding row. Full stack: top border (1) +
    // body + choices (n) + gap (1) + bar (bar_h + 1) + bottom border (1).
    let mh = 2 + body_lines as u16 + n as u16 + if btns.is_empty() { 0 } else { bar_h + 2 };
    let parea = Rect {
        x: area.x + area.width.saturating_sub(mw) / 2,
        y: area.y + area.height.saturating_sub(mh) / 2,
        width: mw,
        height: mh,
    };
    if parea.width < 10 || parea.height < 5 {
        return;
    }
    // Modal contract (Kyo 12-22): clicks outside the dialog's box are
    // swallowed (the box IS drawn — a degenerate box above never gets here).
    st.hits.overlay_rects.push(parea);

    let maxw = (mw - 4) as usize;
    let mut lines: Vec<Line> = Vec::new();
    for b in &d.body {
        let mut text = format!("  {b}");
        if text.chars().count() > maxw {
            text = text.chars().take(maxw.saturating_sub(1)).collect::<String>() + "…";
        }
        lines.push(Line::from(Span::styled(text, Style::default())));
    }
    for (i, c) in d.choices.iter().enumerate() {
        let marker = if i == d.sel { " > " } else { "   " };
        let mut text = format!("{marker}{}", c.label);
        if text.chars().count() > maxw {
            text = text.chars().take(maxw.saturating_sub(1)).collect::<String>() + "…";
        }
        let style = if i == d.sel {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(text, style)));
    }

    let block = Block::bordered().title(format!(" {} ", d.title));
    overlay(f, parea, block, lines, false, (0, 0));

    // Choice rows register as DialogChoice (click-to-select)…
    for i in 0..n {
        crate::tui::mouse::register(
            &mut st.hits,
            crate::tui::buttons::RowKind::DialogChoice,
            i,
            Rect {
                x: parea.x + 1,
                y: parea.y + 1 + body_lines as u16 + i as u16,
                width: mw - 2,
                height: 1,
            },
        );
    }
    // …and the buttons below fire them (click-release inside).
    if !btns.is_empty() {
        let pressed = st.hits.pressed.clone();
        let hover = st.hits.hover.clone();
        crate::tui::buttons::draw_button_bar(
            f,
            &mut st.hits,
            Rect {
                x: parea.x + 1,
                y: parea.y + 1 + body_lines as u16 + n as u16 + 1,
                width: mw - 2,
                height: bar_h + 1,
            },
            &btns,
            pressed.as_deref(),
            hover.as_deref(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> DialogState {
        DialogState::confirm(
            "Quit?",
            &["A running backup will be aborted."],
            &[("Abort the backup", "abort"), ("Go back", "close")],
        )
    }

    #[test]
    fn choice_select_clamps() {
        let mut st = State::new(None);
        open(&mut st, sample());
        choice_select(&mut st, 1);
        assert_eq!(st.dialog.as_ref().unwrap().sel, 1);
        choice_select(&mut st, usize::MAX);
        assert_eq!(st.dialog.as_ref().unwrap().sel, 1, "OOB is a no-op");
        choice_move(&mut st, 5);
        assert_eq!(st.dialog.as_ref().unwrap().sel, 1);
        choice_move(&mut st, -5);
        assert_eq!(st.dialog.as_ref().unwrap().sel, 0);
    }

    #[test]
    fn close_choice_closes_dialog() {
        let mut st = State::new(None);
        open(&mut st, sample());
        choice_activate_index(&mut st, 1); // "Go back" → close
        assert!(st.dialog.is_none());
        assert!(!st.quit_requested);
    }

    /// Inc ⑥: the abort modal — right title/labels per run kind, and
    /// `run:abort` arms `pending_abort` + closes; Cancel closes, no flag.
    #[test]
    fn running_guard_offers_abort_and_cancel() {
        let mut st = State::new(None);
        open_running_guard(&mut st, false);
        let d = st.dialog.as_ref().unwrap();
        assert_eq!(d.title, "Backup running");
        let cmds: Vec<&str> = d.choices.iter().map(|c| c.cmd.as_str()).collect();
        assert_eq!(cmds, vec!["run:abort", "close"]);
        assert_eq!(d.choices[0].label, "Abort backup");

        open_running_guard(&mut st, true);
        let d = st.dialog.as_ref().unwrap();
        assert_eq!(d.title, "Restore running");
        assert_eq!(d.choices[0].label, "Interrupt restore");

        choice_activate_index(&mut st, 0);
        assert!(st.pending_abort);
        assert!(st.dialog.is_none());

        let mut st2 = State::new(None);
        open_running_guard(&mut st2, false);
        choice_activate_index(&mut st2, 1);
        assert!(st2.dialog.is_none());
        assert!(!st2.pending_abort);
    }

    #[test]
    fn unknown_choice_is_honest() {
        let mut st = State::new(None);
        open(&mut st, sample());
        choice_activate_index(&mut st, 0); // "abort" — not wired yet
        assert!(st.msg.contains("not wired yet"), "got: {}", st.msg);
        assert!(st.dialog.is_some(), "an unknown action keeps the dialog open");
    }

    /// The unsaved-changes guard (Kyo 15:32): `save:<then>` writes the
    /// profile and `discard:<then>` reloads it; both then honour `then`
    /// ("menu" reopens the greeting menu, "quit" requests the exit).
    /// A FAILED save keeps the dialog open (nothing is lost silently).
    #[test]
    fn guard_save_and_discard_choices_finish_and_leave() {
        // A real profile on disk — the save path needs one.
        let dir = std::env::temp_dir().join(format!("keel-tui-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            "name: guardtest\ndestination:\n  mount_point: /mnt/backup\n",
        )
        .unwrap();
        let guard = |then: &str| {
            DialogState::confirm(
                "Unsaved profile changes",
                &["Save, discard, or cancel?"],
                &[
                    ("Save changes", &format!("save:{then}")[..]),
                    ("Discard changes", &format!("discard:{then}")[..]),
                    ("Cancel", "close"),
                ],
            )
        };
        // save:menu — writes, clears dirty, opens the menu.
        let mut st = State::new(Some(pp.display().to_string()));
        st.menu = None;
        st.profile_dirty = true;
        st.profile_edited = true;
        open(&mut st, guard("menu"));
        choice_activate_index(&mut st, 0);
        assert!(!st.profile_dirty, "the save must clear dirty");
        assert!(st.dialog.is_none());
        assert!(st.menu.is_some(), "save:menu reopens the greeting menu");
        // discard:menu — reload clears dirty, opens the menu.
        st.menu = None;
        st.profile_dirty = true;
        st.profile_edited = true;
        open(&mut st, guard("menu"));
        choice_activate_index(&mut st, 1);
        assert!(!st.profile_dirty, "the discard must clear dirty");
        assert!(st.menu.is_some());
        // discard:quit — requests the exit instead.
        st.menu = None;
        st.profile_dirty = true;
        st.profile_edited = true;
        open(&mut st, guard("quit"));
        choice_activate_index(&mut st, 1);
        assert!(st.quit_requested, "discard:quit requests the exit");
        assert!(st.dialog.is_none());
        // A save with no profile loaded FAILS — the dialog stays open and
        // nothing leaves the screen.
        let mut st2 = State::new(None);
        st2.menu = None;
        st2.profile_dirty = true;
        open(&mut st2, guard("menu"));
        choice_activate_index(&mut st2, 0);
        assert!(st2.dialog.is_some(), "a failed save keeps the dialog");
        assert!(st2.menu.is_none(), "a failed save leaves nowhere");
        assert!(!st2.quit_requested);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn menu_choice_reopens_menu() {
        let mut st = State::new(None);
        st.menu = None;
        open(
            &mut st,
            DialogState::confirm("Leave?", &["Go to the greeting menu?"], &[("Menu", "menu")]),
        );
        choice_activate_index(&mut st, 0);
        assert!(st.dialog.is_none());
        assert!(st.menu.is_some());
    }
}
