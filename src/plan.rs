//! Run pipeline: destination handling → plan → engines → manifest → retention.
//!
//! Shared by the CLI (`keel run`) and the TUI (`keel`). Side effects only
//! happen after the destination is write-verified. `dry_run` verifies
//! everything (destination, plan, root) but writes no streams.
//!
//! Multi-method: each source declares its methods (e.g. `[btrfs, borg]`).
//! One consistent snapshot is taken per source and every method reads from
//! that same moment — the snapshot is deleted only after the last method has
//! finished (success or failure), per-source failures are isolated.

mod build;
mod capture;
mod methods;
mod run;
mod support;
mod types;

pub use build::*;
pub use run::*;
pub use types::*;
