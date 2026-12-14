//! keel TUI — capabilities, plan, profile, live log.
//!
//! Keys:
//!   1-4 / ← →   tabs          i            toggle hidden capabilities
//!   ↑ ↓         select/scroll Enter        start run (log tab — elevates
//!                                           via sudo when unprivileged, #11)
//!                                           / pick device
//!   d           destination device picker (stamps a candidate into the
//!               profile — #5b); s saves the profile to disk
//!   y / n       confirm / cancel  r        reload profile
//!   q or Esc    quit (press twice while a run is going)

mod state;
mod events;
mod profiles;
mod profile_save;
mod fields;
mod field_editor;
mod srcfields;
mod srcpickers;
mod srcdrill;
mod excl;
mod plantab;
mod render;
mod modals;
mod run;

pub use run::run_app;
