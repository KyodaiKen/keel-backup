//! keel-core — the keel library: detection, engines, planning, profiles,
//! restore (generated RESTORE.sh + native), and the CLI command dispatch.
//!
//! Everything the `keel` (TUI) and `keel-cli` (headless) binaries share
//! lives here; the TUI itself is a separate crate (`keel-tui`) so the
//! headless binary physically cannot compile ratatui/crossterm in.
//!
//! Commands (dispatched by [`cli`]):
//!   keel doctor          what this system can back up — and why the rest is hidden
//!   keel suggest         print a starting profile YAML for this host
//!   keel plan            show the backup plan for the profile (no writes)
//!   keel run             run the backup (needs root; sudo keel run)
//!   keel restore         default: generate the self-contained RESTORE.sh for
//!                        a day dir; `--native`: the Rust-driven restore —
//!                        plan first, then execute (all five engines: tar,
//!                        plain, squashfs, btrfs receive, borg extract).
//!
//! No machine-specific facts live in the library: paths, UUIDs, users,
//! services all come from the profile file (and runtime detection).

pub mod borg;
pub mod cli;
pub mod detect;
pub mod engine;
pub mod estimate;
pub mod manifest;
pub mod mounts;
pub mod plan;
pub mod profile;
pub mod progress;
pub mod restore;
pub mod runlog;
pub mod subvol;
pub mod suggest;
pub mod swap;
