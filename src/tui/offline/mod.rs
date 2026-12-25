//! Bug 3b1e608-2 (Kyo): OFFLINE backup — when a LIVE environment is
//! detected, the plan's tree sources point at the LIVE system's paths,
//! so a "backup" would capture the live session instead of the installed
//! system (Kyo: "I can't start an offline backup"). The source disk
//! picker mounts the installed system's partition read-only and REMAPS
//! every absolute tree source onto the mount point (method (a) — Kyo
//! 2026-12-21: "the engine should use method (a)"). The profile on disk
//! is never touched — the remap lives in the in-memory plan only.
//!
//! eb158ad#B3: a PRISTINE live-host seed (never edited) is RE-SEEDED
//! against the mounted disk instead of remapped — its GPT source
//! auto-resolves to "/" (the live USB's overlay root: the build fails
//! outright, which is why `b` did nothing).
//!
//! Kyo 1aaca6d#B1: the picker opens when the greeting menu's Manage/Start
//! entries fire in a live environment (NOT at startup — that covered the
//! menu with keys going to the invisible picker underneath), plus the
//! [Source] button / `o` and the start-confirm `y` path.
//! Kyo 1aaca6d#B2: the picker lists DISKS, not partitions — the plan's
//! GPT source needs the whole disk name (a partition like nvme0n1p2
//! fails the /sys/block check), so each row is a disk whose largest
//! unmounted fs partition is the ro-mount target.

//! REFACTOR phase 1 (2026-12-25): the monolithic offline.rs moved into
//! submodules — [`disks`] (source discovery), [`mount`] (the ro mount + ESP
//! flow + the pick orchestrator), [`remap`] (profile path remap + manifest
//! identity), [`ui`] (picker state/render/keys). Pure code movement —
//! behavior unchanged.

pub(crate) mod disks;
pub(crate) mod mount;
pub(crate) mod remap;
pub(crate) mod ui;

// Re-exports keep the pre-split `crate::tui::offline::X` paths working
// for the items with external consumers (rustc flags unused glob
// re-exports). `disks` and `remap` have none — reach them via
// `crate::tui::offline::{disks,remap}::X` if one ever appears.
pub(crate) use mount::OfflineMount;
pub(crate) use ui::*;
