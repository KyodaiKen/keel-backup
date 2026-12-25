//! Day load + the restore tabs row model and key actions (split from
//! the old monolithic mod.rs — pure code movement).

use std::path::{Path, PathBuf};
use keel_core::restore::native::load_day;
use crate::tui::state::State;
use super::{disks, scanpicker, clamp_sel, restore_begin_confirm, RestoreDay, RestorePrompt, RestorePurpose, RestoreRow};

/// Flat row list (rebuilt on every render/keypress — `sel` is an index into
/// this, never a stored position). Method rows only under INCLUDED sources;
/// bare-metal / unrestorable sources carry no method rows.
pub(crate) fn restore_rows(rd: &RestoreDay) -> Vec<RestoreRow> {
    let mut rows = Vec::new();
    for (idx, src) in rd.day.sources.iter().enumerate() {
        let st = &rd.srcs[idx];
        rows.push(RestoreRow::Source { idx, included: st.included });
        if !st.included {
            continue;
        }
        for m in &src.methods {
            rows.push(RestoreRow::Method {
                idx,
                engine: m.engine.clone(),
                active: m.engine == st.method,
            });
        }
    }
    rows
}

pub(crate) fn restore_row_count(rd: &RestoreDay) -> usize {
    restore_rows(rd).len()
}

// ---- key actions (all no-ops without a loaded day) -------------------------

// Bug 3b1e608-1 (Kyo): `open_restore_day_prompt` + the DayDir purpose are
// RETIRED — the automatic scan (`restore_find_backups`) is the best method;
// `d`/"Another day"/rst:another all run it now.

/// Load a day dir into the state (scan picker Enter / submit). Returns whether a day
/// loaded. A bad path / unreadable manifest sets the message and KEEPS the
/// prompt open — the buffer survives, no retyping; a previously loaded day
/// stays untouched.
///
/// P9: a path that is a directory but NOT a day dir (no `manifest.yaml`)
/// is treated as a backup ROOT and scanned for day dirs — the scan picker
/// opens with the results (the ISO front door: type the SSD's mount,
/// pick a day). Zero results keep the prompt open with the reason.
pub(crate) fn restore_load_day(st: &mut State, dir: &str) -> bool {
    restore_load_day_with_probe(st, dir, &disks::live_env_reason)
}

/// Inner day load with an INJECTED live-env probe (production passes the
/// real `disks::live_env_reason`; tests pass an installed-env probe —
/// the devenv container root is an overlay, which the live detection
/// classifies as live and would otherwise force bare-metal on every test
/// day load).
pub(crate) fn restore_load_day_with_probe(
    st: &mut State,
    dir: &str,
    live_probe: impl Fn() -> Option<String>,
) -> bool {
    let dir = expand_tilde(dir.trim());
    if dir.is_empty() {
        st.msg = "no day dir typed — the prompt stays open".into();
        return false;
    }
    let p = Path::new(&dir);
    if !p.is_dir() {
        st.msg = format!("not a directory: {dir}");
        return false;
    }
    if !p.join("manifest.yaml").is_file() {
        // Not a day dir — scan it as a backup root (P9 day scan).
        scanpicker::scan_and_offer(st, p);
        return false;
    }
    match load_day(p) {
        Ok(day) => {
            let n = day.sources.len();
            let restorable = day.sources.iter().filter(|s| s.restorable()).count();
            st.last_restore_day = Some(p.to_path_buf());
            st.restore = Some(RestoreDay::new(day));
            st.restore_prompt = None;
            // Live env → bare-metal is FORCED at day load (the running
            // system's disks ARE the targets; a normal restore into the
            // live root is meaningless). E remains the override both ways —
            // the reason string is shown so field reports stay diagnosable.
            let reason = force_baremetal_if_live(st, live_probe);
            st.msg = if let Some(reason) = reason {
                format!(
                    "day loaded: {n} source(s), {restorable} restorable — LIVE ENVIRONMENT ({reason}) -> bare-metal mode FORCED; press Enter to pick the target disk · E = normal mode (bars need normal mode)"
                )
            } else if let Some(_r) = reason.as_ref() {
                format!(
                    "day loaded: {n} source(s), {restorable} restorable — live environment ({_r}) but bare-metal mode already OFF (E override) — space include · t target"
                )
            } else {
                format!(
                    "day loaded: {n} source(s), {restorable} restorable — d another day · space include · t target"
                )
            };
            true
        }
        Err(e) => {
            // load_day's context chain names the parse failure — keep it.
            st.msg = format!("{e:#}");
            false
        }
    }
}

/// `r` on the restore tab: reload the loaded day from disk (selection and
/// target overrides RESET — the day on disk is the truth).
pub(crate) fn restore_reload_day(st: &mut State) {
    let dir = st
        .restore
        .as_ref()
        .filter(|rd| !rd.day.day_dir.as_os_str().is_empty())
        .map(|rd| rd.day.day_dir.clone());
    let Some(dir) = dir else {
        st.msg = "no day loaded — press d to scan for backup days".into();
        return;
    };
    match load_day(&dir) {
        Ok(day) => {
            st.restore = Some(RestoreDay::new(day));
            st.msg = "day reloaded from disk — selection reset".into();
        }
        Err(e) => st.msg = format!("reload failed: {e:#}"),
    }
}

/// Enter on the open prompt: Target stores the override — empty input
/// resets to the captured path; Erase arms the wipe.
pub(crate) fn restore_prompt_submit(st: &mut State) {
    let Some((purpose, input)) = st.restore_prompt.as_ref().map(|p| {
        (p.purpose.clone(), p.chars.iter().collect::<String>())
    }) else {
        return;
    };
    match purpose {
        RestorePurpose::Target(idx) => {
            let Some(rd) = st.restore.as_mut() else { return; };
            let trimmed = input.trim().to_string();
            if trimmed.is_empty() {
                rd.srcs[idx].target = None;
                st.msg = "target reset to the captured path".into();
            } else {
                let t = PathBuf::from(expand_tilde(&trimmed));
                rd.srcs[idx].target = Some(t.clone());
                st.msg = format!("target override set: {}", t.display());
            }
            st.restore_prompt = None;
            clamp_sel(rd);
        }
        RestorePurpose::Erase => {
            // Stage (g): the explicit wipe arming. The disk lives on the
            // state (picked via the disk picker); anything but the exact
            // word ERASE keeps the prompt open — no accidental wipe.
            let Some(disk) = st.restore_baremetal_disk.clone() else {
                st.restore_prompt = None;
                st.msg = "no target disk picked — press Enter to start over".into();
                return;
            };
            if input.trim() != "ERASE" {
                st.msg = "type ERASE in capital letters — the prompt stays open".into();
                return;
            }
            st.restore_prompt = None;
            // Kyo df2315e#B5: armed for THIS target — the start path goes
            // straight to the confirm overlay from here on (re-armed on
            // every disk pick / mode toggle).
            st.restore_baremetal_armed = true;
            st.msg = format!("ERASE accepted — target {disk:?}; confirm the wipe below");
            restore_begin_confirm(st);
        }
    }
}

/// Force bare-metal mode ON when the environment is live/rescue
/// (`probe` = live_env_reason: root fs squashfs/iso9660/overlay/erofs/
/// cramfs, or a live-media marker like /run/archiso). Returns the reason
/// when the force APPLIED (None = not live, or already on — e.g. E was
/// pressed earlier; the caller shows it in the day-loaded message).
/// The picked disk is reset so the flow restarts at the picker. The E
/// toggle stays the override both ways (live env → normal mode for the
/// hermetic test walks; installed env → bare-metal opt-in).
pub(crate) fn force_baremetal_if_live(
    st: &mut State,
    probe: impl Fn() -> Option<String>,
) -> Option<String> {
    let reason = probe()?;
    if st.restore_baremetal {
        return None;
    }
    st.restore_baremetal = true;
    st.restore_baremetal_disk = None;
    Some(reason)
}

/// `E`: toggle bare-metal mode (stage g). Bare-metal restores a WHOLE
/// disk — provision (GPT + filesystems + subvols) → content → boot —
/// via `keel restore --native --baremetal <DISK>`. In a live/rescue
/// environment the mode was already FORCED at day load (see
/// [`force_baremetal_if_live`]); this toggle remains the override both
/// ways (live → E turns it OFF for hermetic/CLI-style walks; installed →
/// E opts in). Toggling clears the picked disk (the flow restarts at the
/// picker).
pub(crate) fn restore_toggle_baremetal(st: &mut State) {
    if st.restore_running {
        st.msg = "restore already running — Ctrl+C (or q) twice to interrupt".into();
        return;
    }
    if st.restore_baremetal {
        st.restore_baremetal = false;
        st.restore_baremetal_disk = None;
        st.restore_baremetal_armed = false;
        st.msg = "bare-metal mode OFF — normal restore (targets = live paths)".into();
        return;
    }
    st.restore_baremetal = true;
    st.restore_baremetal_disk = None;
    st.restore_baremetal_armed = false;
    if let Some(reason) = disks::live_env_reason() {
        st.msg = format!(
            "bare-metal mode ON — live environment ({reason}); press Enter to pick the target disk"
        );
    } else {
        st.msg = "bare-metal mode ON — press Enter to pick the target disk (it will be WIPED)".into();
    }
}

/// Bug 3b1e608-3 (Kyo): click-to-select on the restore list — the row
/// click moves the cursor; the render's scroll math keeps it visible.
pub(crate) fn restore_select(st: &mut State, idx: usize) {
    let Some(rd) = st.restore.as_mut() else { return };
    let n = restore_row_count(rd);
    if idx < n {
        rd.sel = idx;
    }
}

/// The checkbox sub-rect click: select + flip — the same contract as the
/// planview's PlanToggle (Kyo 15:13 idiom).
pub(crate) fn restore_click_toggle(st: &mut State, idx: usize) {
    restore_select(st, idx);
    restore_toggle(st);
}

/// `t`: open the target-path prompt for the source under the cursor,
/// prefilled with the effective target (override else captured path).
pub(crate) fn restore_begin_target_edit(st: &mut State) {
    if st.restore_baremetal {
        st.msg =
            "bare-metal mode: targets are the FRESH disk mounts — no target editing".into();
        return;
    }
    let Some(rd) = st.restore.as_ref() else { return; };
    let Some(idx) = rd.source_at_sel() else {
        st.msg = "move the cursor onto a source row first".into();
        return;
    };
    let src = &rd.day.sources[idx];
    let effective = rd
        .srcs[idx]
        .target
        .clone()
        .unwrap_or_else(|| PathBuf::from(&src.captured));
    let chars: Vec<char> = effective.to_string_lossy().chars().collect();
    let cursor = chars.len();
    st.restore_prompt = Some(RestorePrompt {
        title: format!(
            "restore target for '{}' (empty = captured {})",
            src.name, src.captured
        ),
        chars,
        cursor,
        purpose: RestorePurpose::Target(idx),
    });
}

/// space/x: on a METHOD row — RADIO pick: make that method the source's
/// active one (only restorable methods can be picked; the old `m` cycle
/// key is retired — ③). On a SOURCE row — flip the source's inclusion.
/// Bare-metal and sources without a restorable method refuse — there is
/// nothing to include.
pub(crate) fn restore_toggle(st: &mut State) {
    let Some(rd) = st.restore.as_mut() else { return; };
    // Method row first: the radio pick.
    if let Some((idx, engine)) = rd.method_at_sel() {
        if rd.day.sources[idx].bare_metal {
            st.msg =
                "bare-metal (gpt/efi) — the bare-metal pipeline places it from the capture (fixed)"
                    .into();
            return;
        }
        let restorable = rd
            .day
            .sources[idx]
            .methods
            .iter()
            .find(|m| m.engine == engine)
            .map(|m| m.restorable())
            .unwrap_or(false);
        if !restorable {
            st.msg = format!(
                "'{engine}' is not restorable — the method failed or its payload is gone"
            );
            return;
        }
        if rd.srcs[idx].method == engine {
            st.msg = format!("'{engine}' is already the active method");
            return;
        }
        rd.srcs[idx].method = engine.clone();
        st.msg = format!("method: {engine}");
        clamp_sel(rd);
        return;
    }
    let Some(idx) = rd.source_at_sel() else {
        st.msg = "move the cursor onto a source row first".into();
        return;
    };
    let src = &rd.day.sources[idx];
    if src.bare_metal {
        st.msg = if st.restore_baremetal {
            format!(
                "'{}' is bare-metal (gpt/efi) — the bare-metal pipeline places it from the capture (fixed)",
                src.name
            )
        } else {
            format!(
                "'{}' is bare-metal (gpt/efi) — RESTORE.sh territory, nothing to restore here",
                src.name
            )
        };
        return;
    }
    if !src.restorable() {
        st.msg = format!(
            "'{}' has no restorable method — every method failed or its payload is gone",
            src.name
        );
        return;
    }
    rd.srcs[idx].included = !rd.srcs[idx].included;
    clamp_sel(rd);
}

pub(crate) fn restore_up(st: &mut State) {
    let Some(rd) = st.restore.as_mut() else { return; };
    if rd.sel > 0 {
        rd.sel -= 1;
    }
    if rd.sel < rd.scroll {
        rd.scroll = rd.sel;
    }
}

pub(crate) fn restore_down(st: &mut State) {
    let Some(rd) = st.restore.as_mut() else { return; };
    let n = restore_row_count(rd);
    if rd.sel + 1 < n {
        rd.sel += 1;
    }
    // Heuristic window (same idiom as the capabilities tab); render clamps.
    if rd.sel >= rd.scroll + 20 {
        rd.scroll = rd.sel;
    }
}

/// `~` → $HOME expansion for typed paths (the hand-rolled prompts have no
/// shell); anything else passes through.
fn expand_tilde(s: &str) -> String {
    if s == "~" {
        std::env::var("HOME").unwrap_or_else(|_| s.to_string())
    } else if let Some(rest) = s.strip_prefix("~/") {
        match std::env::var("HOME") {
            Ok(h) => format!("{h}/{rest}"),
            Err(_) => s.to_string(),
        }
    } else {
        s.to_string()
    }
}

// ---- rendering ---------------------------------------------------------------

