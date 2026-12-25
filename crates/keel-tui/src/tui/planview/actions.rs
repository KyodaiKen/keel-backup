//! The view's actions (split pass 2026-12-21 — extracted from the old
//! monolithic planview.rs; behavior unchanged): Back/ESC with the
//! unsaved-changes guard, the Run hand-over, the profile Remove confirm.

use keel_core::profile;
use crate::tui::dialogs::{self, DialogState};
use crate::tui::state::{State, TabScope};

// ---- actions (buttons + menu wiring) ------------------------------------------

/// ESC / [Back (ESC)] (Kyo 15:32): leave the view for the greeting menu
/// — but not before the unsaved-changes guard has been answered. Clean
/// profile: straight back. Edits pending: the save/discard/cancel modal.
pub(crate) fn pv_back(st: &mut State) {
    // Inc ⑥: a running process guards the way back too — the Back
    // (ESC) button and the idle ESC both route through here. The abort
    // modal comes before the unsaved-changes guard (the run is the more
    // dangerous thing to lose).
    let restore = st.restore_running;
    if st.running || restore {
        crate::tui::dialogs::open_running_guard(st, restore);
        return;
    }
    if st.profile_dirty && st.profile_edited {
        pv_esc_guard(st, "menu");
        return;
    }
    crate::tui::menu::open(st);
}

/// The unsaved-changes guard (Kyo 15:32 + the concept's ESC semantics):
/// a modal asking save / discard / cancel before leaving. `then` says
/// where an answered guard goes — "menu" (ESC from the view) or "quit"
/// (the greeting menu's Quit entry). Fired from
/// [`crate::tui::dialogs::choice_activate_index`] (`save:<then>` /
/// `discard:<then>`).
pub(crate) fn pv_esc_guard(st: &mut State, then: &str) {
    use crate::tui::dialogs::{DialogChoice, DialogState};
    dialogs::open(
        st,
        DialogState {
            title: "Unsaved profile changes".into(),
            body: vec![
                "The profile has edits that are not written to disk.".into(),
                "Save them, discard them, or cancel and keep editing?".into(),
            ],
            choices: vec![
                DialogChoice {
                    label: "Save changes".into(),
                    cmd: format!("save:{then}"),
                },
                DialogChoice {
                    label: "Discard changes".into(),
                    cmd: format!("discard:{then}"),
                },
                DialogChoice {
                    label: "Cancel".into(),
                    cmd: "close".into(),
                },
            ],
            sel: 0,
        },
    );
}

/// ▶ Run (Run mode): arm the confirm on the backup log — the existing
/// y/n + sudo-elevation flow lives there; the view just hands over.
pub(crate) fn pv_run(st: &mut State) {
    if st.running {
        st.msg = "a run is already going — see the backup log".into();
        return;
    }
    if st.plan.is_none() {
        // eb158ad#B3 safety net: live environment with no valid plan —
        // the seeded plan describes the LIVE root and fails to build
        // (its GPT source auto-resolves to the overlay "/"). Instead of
        // dead-ending the user here, open the offline source picker —
        // picking a source re-seeds/remaps into a valid plan.
        if st.offline_mount.is_none()
            && crate::tui::restoretab::disks::live_env_reason().is_some()
        {
            crate::tui::offline::open_source_picker(st);
            return;
        }
        st.msg = "no plan loaded — fix the profile first (the error is shown above)".into();
        return;
    }
    st.pv_edit = None;
    st.confirm_start = true;
    st.tab_scope = TabScope::Backup;
    st.tab = 2; // the backup log: confirm prompt + run output live there
    st.msg = "START BACKUP? — y starts, n/Esc cancels".into();
}

/// [Remove] (Manage mode): the confirm dialog — the deletion itself is
/// [`pv_remove_yes`], fired by the dialog's choice.
pub(crate) fn pv_remove_confirm(st: &mut State) {
    if st.running {
        st.msg = "a run is going on — removal waits for it".into();
        return;
    }
    let Some((pp, _)) = st.profile.as_ref() else {
        st.msg = "no profile loaded".into();
        return;
    };
    if !pp.exists() {
        st.msg = format!(
            "{} is not on disk (a seed) — nothing to remove; n creates named profiles",
            pp.display()
        );
        return;
    }
    if st.profile_dirty && st.profile_edited {
        st.msg = "unsaved edits — save (s) or discard (r) before removing".into();
        return;
    }
    let path = pp.display().to_string();
    dialogs::open(
        st,
        DialogState::confirm(
            "Remove profile?",
            &[
                format!("Delete `{path}` from disk?"),
                "The profile file is removed — this cannot be undone from the TUI.".to_string(),
            ],
            &[("Remove profile", "pv:rm-yes"), ("Cancel", "close")],
        ),
    );
}

/// The dialog's "Remove profile" choice: delete the file, then switch to
/// the first survivor (or land in the empty state with the onboarding
/// hints). Called from `dialogs::choice_activate_index`.
pub(crate) fn pv_remove_yes(st: &mut State) {
    st.dialog = None;
    let Some((pp, _)) = st.profile.clone() else {
        return;
    };
    if st.profile_dirty && st.profile_edited {
        st.msg = "unsaved edits appeared — save (s) or discard (r) first".into();
        return;
    }
    let path = pp.display().to_string();
    if let Err(e) = std::fs::remove_file(&pp) {
        st.msg = format!("could not remove {path}: {e}");
        return;
    }
    // Switch to a survivor when one exists; otherwise the empty state.
    let survivor = profile::list_available()
        .into_iter()
        .find(|e| e.path != pp);
    match survivor {
        Some(e) => {
            st.active_ref = Some(e.path.to_string_lossy().into_owned());
            st.reload();
            st.msg = format!("removed {path} — switched to `{}`", e.name);
        }
        None => {
            st.active_ref = None;
            st.reload();
            st.msg = format!("removed {path} — no profiles left (o seeds, n creates)");
        }
    }
}
