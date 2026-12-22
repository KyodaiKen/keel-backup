//! keel TUI — capabilities, plan, backup (live run output), restore.
//! (#05, Kyo 2026-12-15: the read-only profile-YAML tab was removed —
//! profile editing lives in the `e` field editor; "log" renamed "backup".)
//!
//! Keys:
//!   1-4 / ← →   tabs          i            toggle hidden capabilities
//!   ↑ ↓         select/scroll Enter        start run (backup tab — elevates
//!                                           via sudo when unprivileged, #11)
//!                                           / pick device
//!   d           destination device picker (stamps a candidate into the
//!               profile — #5b); s saves the profile to disk
//!   y / n       confirm / cancel  r        reload profile
//!   q or Esc    quit (press twice while a run is going)
//!
//! The restore tab (4, P8 8e) has its own key set — day-first entry,
//! d scan for days, space include, t target — see tui::restoretab.

mod state;
mod buttons;
mod input;
mod mouse;
mod menu;
mod install;
mod dialogs;
mod events;
mod profiles;
mod profile_save;
mod fields;
mod field_editor;
mod srcfields;
mod srcpickers;
mod srcdrill;
mod excl;
mod cands;
mod plantab;
mod planview;
mod restoretab;
mod render;
mod modals;
mod offline;
mod preflight;
mod run;

pub use run::run_app;
