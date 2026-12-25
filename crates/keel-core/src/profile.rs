//! Profile model: everything about *where* and *what* to back up lives here.
//!
//! Design rule: the binary contains no machine-specific facts. Paths, UUIDs,
//! users, and service names come exclusively from the profile (and runtime
//! detection). The profile is the single source of truth per host.

mod schema;
mod sources;
mod store;
mod subvolumes;
// Targeted-save editing (profile switcher / destination stamp) — core API
// consumed by keel-tui since the Phase 4b split.
mod yaml_edit;

pub use schema::*;
pub use sources::*;
pub use store::*;
pub use subvolumes::*;
pub use yaml_edit::*;
