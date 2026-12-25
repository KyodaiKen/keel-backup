//! Capability registry: what THIS system can back up, and why.
//!
//! Every entry carries an applicability verdict plus a human-readable reason
//! and evidence. The TUI dropdown shows only the applicable ones; the "i"
//! button reveals the rest with their reasons. The CLI does the same via
//! `keel doctor`.

mod btrfs;
mod caps;
mod disks;
mod fs;
mod sys;
mod uuids;

pub use caps::*;
pub use disks::*;
pub use fs::*;
pub use sys::*;
pub(crate) use uuids::*;
