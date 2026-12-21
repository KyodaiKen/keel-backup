//! The restore tab (P8 Inc 8e): browse a backup DAY DIR for native
//! restore. Same flat-row pattern as the plan tab — a SOURCE row carries
//! the inclusion toggle, METHOD rows below an included source carry the
//! active-method pick — but the input is the day's manifest, not the
//! profile.
//!
//! DAY-FIRST (inc ④, Kyo 12-21): entering restore/browse mode runs the
//! backup-root discovery IMMEDIATELY — days found open the scan picker;
//! nothing found shows the friendly "connect + mount the backup source"
//! panel (the old `f` find key is retired; `r` re-runs discovery).
//!
//! Keys (restore tab only): `d` day-dir prompt / another day · ↑↓ cursor ·
//! space/x include toggle — on a METHOD row it is a RADIO pick (the active
//! method; ③ retired the old `m` cycle key) · `t` edit target path (empty =
//! back to the captured path) · `r` reload the day (no day: re-search) ·
//! `b` browse the active archive · `E` bare-metal mode · `Enter` confirm +
//! start (8e.2).
//!
//! Execution (8e.2): `Enter` prepares the selection (write-probes every
//! target as the current uid — same as the CLI), then opens the confirm
//! overlay: the included sources, what `prepare` would SKIP for lack of
//! root, and `[y]`/`[s]`/`[n]`. Starting writes the per-source selection
//! file and spawns `keel restore --day … --native --yes --selection …` as
//! a child (sudo-elevated when root is on the table) — its output streams
//! into the backup tab (see `events.rs`). An interrupt (Ctrl+C twice) SIGINTs
//! the child's whole process group; the outcome is "interrupted — partial"
//! (no rollback — Kyo's exit-code principle).
//!
//! The open text input (day-dir prompt / target edit) lives in
//! `State::restore_prompt` — separate from the loaded day, so the prompt
//! can open before any day exists.
//!
//! Split (2026-12-21): this file keeps the shared TYPES + the re-exports
//! and the small confirm-key helper; the row model / day load / key
//! actions live in `day`, the rendering in `render`, the execution
//! handoff (confirm overlay + selection file) in `confirm`.

pub(crate) mod browse;
pub(crate) mod confirm;
pub(crate) mod day;
pub(crate) mod disks;
pub(crate) mod render;
pub(crate) mod scanpicker;

use std::path::PathBuf;
use crate::restore::native::NativeDay;

pub(crate) use confirm::{
    render_restore_confirm, restore_begin_confirm, restore_confirm_key, restore_spawn_inputs,
    write_selection_file, ConfirmKeyResult, RestoreConfirm,
};
pub(crate) use day::{
    open_restore_day_prompt, restore_begin_target_edit, restore_down, restore_load_day,
    restore_prompt_submit, restore_reload_day, restore_rows, restore_row_count, restore_toggle,
    restore_toggle_baremetal, restore_up,
};
pub(crate) use render::{render_restore, render_restore_prompt};

/// One visible line of the restore tab; `RestoreDay.sel` indexes this list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RestoreRow {
    /// A captured source: space/x flips its inclusion (the day's restorable
    /// sources start included — the CLI full-day default).
    Source { idx: usize, included: bool },
    /// A method under an INCLUDED source: the active one is what a restore
    /// would use. space/x on the row is a RADIO pick — it makes that
    /// method active (only restorable methods can be picked; ③ retired
    /// the old `m` cycle key).
    Method { idx: usize, engine: String, active: bool },
}

/// Per-source UI state, parallel to `NativeDay::sources`.
#[derive(Debug, Clone)]
pub(crate) struct RestoreSrc {
    /// Space toggle — included sources are what the restore would cover.
    pub(crate) included: bool,
    /// Active method engine name (default = the manifest's preferred pick,
    /// `NativeSource::preferred_method`).
    pub(crate) method: String,
    /// Target override (None = the captured path from the manifest).
    pub(crate) target: Option<PathBuf>,
}

/// What an open [`RestorePrompt`]'s Enter submits.
#[derive(Debug, Clone)]
pub(crate) enum RestorePurpose {
    /// Day dir: load the day (a bad path keeps the prompt open).
    DayDir,
    /// Target path of source `idx` — empty input resets to the captured
    /// path (the manifest default).
    Target(usize),
    /// Stage (g): the ERASE arming step — the input MUST equal "ERASE"
    /// exactly (capitals); anything else keeps the prompt open. Only
    /// reachable with a disk picked in bare-metal mode.
    Erase,
}

/// A single-line text input — same primitive shape as `NamePrompt`, its own
/// layer (house pattern: every overlay owns its key block). Day-dir prompt +
/// target-path editing share it.
#[derive(Debug, Clone)]
pub(crate) struct RestorePrompt {
    pub(crate) title: String,
    pub(crate) chars: Vec<char>,
    pub(crate) cursor: usize,
    pub(crate) purpose: RestorePurpose,
}

/// The loaded backup day + its UI state.
#[derive(Debug, Clone)]
pub(crate) struct RestoreDay {
    pub(crate) day: NativeDay,
    /// Parallel to `day.sources` — inclusion, active method, target override.
    pub(crate) srcs: Vec<RestoreSrc>,
    pub(crate) sel: usize,
    pub(crate) scroll: usize,
}

impl RestoreDay {
    /// Build the UI state for a freshly loaded day: restorable sources start
    /// INCLUDED (mirrors the CLI full-day default); bare-metal and sources
    /// without a restorable method start out — there is nothing to do, and
    /// the toggle refuses them. The active method defaults to the source's
    /// preferred pick.
    pub(crate) fn new(day: NativeDay) -> Self {
        let srcs = day
            .sources
            .iter()
            .map(|s| RestoreSrc {
                included: s.restorable(),
                method: s
                    .preferred_method()
                    .map(|m| m.engine.clone())
                    .unwrap_or_default(),
                target: None,
            })
            .collect();
        RestoreDay { day, srcs, sel: 0, scroll: 0 }
    }

    /// The source index whose row the cursor is on (None = a method row).
    pub(crate) fn source_at_sel(&self) -> Option<usize> {
        restore_rows(self)
            .get(self.sel)
            .and_then(|r| match r {
                RestoreRow::Source { idx, .. } => Some(*idx),
                RestoreRow::Method { .. } => None,
            })
    }

    /// (source index, engine name) of the METHOD row the cursor is on
    /// (None = a source row or nothing) — the radio-pick target.
    pub(crate) fn method_at_sel(&self) -> Option<(usize, String)> {
        restore_rows(self)
            .get(self.sel)
            .and_then(|r| match r {
                RestoreRow::Method { idx, engine, .. } => Some((*idx, engine.clone())),
                RestoreRow::Source { .. } => None,
            })
    }
}

/// Clamp the cursor/scroll window to the current row list (called after
/// every mutation that can shrink the list — a toggle collapsing method
/// rows, a day reload…).
pub(crate) fn clamp_sel(rd: &mut RestoreDay) {
    let n = restore_row_count(rd);
    if rd.sel >= n {
        rd.sel = n.saturating_sub(1);
    }
    if rd.sel < rd.scroll {
        rd.scroll = rd.sel;
    }
}

#[cfg(test)]
mod tests;
