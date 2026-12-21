//! The consolidated profile/plan view (TUI concept 2026-12-21, increment ③ —
//! "one place for the plan, one place for the options"). SPLIT PASS
//! 2026-12-21: the monolithic planview.rs moved into submodules —
//! [`rows`] (row model + responsive navigation), [`edit`] (inline editing +
//! apply), [`actions`] (Back/Run/Remove), [`render`] (drawing), [`tests`]
//! (split by concern). Pure code movement — behavior unchanged.
//!
//! This is the SHARED widget behind both greeting-menu entries:
//! * **Manage backup plans** ([`PvMode::Manage`]) — the full profile
//!   surface: metadata, destination, sources (toggle + inline main-value
//!   edit + per-source fields), method checkboxes, borg setup, engines,
//!   retention, env file.
//! * **Start a Backup** ([`PvMode::Run`]) — the SAME view plus the Run
//!   action (the confirm + elevation flow lives on the backup log).
//!
//! Kyo's stranded-trap (2026-12-18) applies here too: the rows are built
//! from the PROFILE alone — a profile whose plan fails to build still
//! shows every field, so the fix can be typed right where the error is.

mod actions;
mod edit;
mod render;
mod rows;

#[cfg(test)]
mod tests;

pub(crate) use actions::*;
pub(crate) use edit::*;
pub(crate) use render::*;
pub(crate) use rows::*;

use crate::tui::fields::FieldId;
use crate::tui::input::LineEditor;
use crate::tui::srcfields::SrcFieldId;

/// Which greeting-menu entry opened the view: the Run mode adds the ▶ Run
/// action; Manage mode offers profile Remove instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PvMode {
    /// "Manage backup plans" — full editing surface + profile Remove.
    #[default]
    Manage,
    /// "Start a Backup based on a plan" — same view + the Run action.
    Run,
}

/// One visible row of the consolidated view; `plan_sel` indexes this flat
/// list. Headers are rows too (navigation skips them — they carry no state).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PvRow {
    /// Section header — not selectable.
    Header(&'static str),
    /// A static profile field (metadata, destination, borg, engines, …).
    Field { id: FieldId },
    /// A source: space/x flips its `active` flag; Enter inline-edits the
    /// kind's MAIN field (path / database / images / device / include).
    Source { idx: usize, active: bool },
    /// A secondary field of a source (excludes, subvolumes, name, category,
    /// pg_dump params, …) — Enter inline-edits it.
    SrcField { idx: usize, id: SrcFieldId },
    /// A method checkbox under an ACTIVE source — space/x or Enter flips
    /// its membership in the source's `methods:` list.
    Method { idx: usize, name: String, checked: bool },
}

/// What an open inline prompt edits.
#[derive(Debug, Clone)]
pub(crate) enum PvTarget {
    Field(FieldId),
    SourceMain { idx: usize },
    SrcField { idx: usize, id: SrcFieldId },
}

/// The open inline prompt: what it edits + the hand-rolled buffer.
#[derive(Debug, Clone)]
pub(crate) struct PvEdit {
    pub(crate) target: PvTarget,
    pub(crate) ed: LineEditor,
    pub(crate) label: String,
}
