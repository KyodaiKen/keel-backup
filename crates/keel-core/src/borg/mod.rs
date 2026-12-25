//! borg engine: deduplicated, incremental archives from a consistent snapshot.
//!
//! Conventions (intentionally compatible with the legacy `start-backup`
//! repos on the rotating SSD):
//! - one shared repo per mount point, archives from all hosts intermixed
//! - archive names: `<host>-<source>-<UTC ts>` (e.g. `feline-home-2026-11-23-21-58-00`)
//! - passphrase: ENV FIRST (#11c, Kyo 2026-12-15) — the profile's `env_file`
//!   is loaded into the process env before any borg step (plan/run.rs), so
//!   `BORG_PASSPHRASE` there wins; `BORG_PASSCOMMAND` is handed off to borg
//!   itself. `methods.borg.passphrase_file` remains as the LEGACY raw-file
//!   fallback (e.g. `/home/kyo/bp.txt`) and as the storage for keel-generated
//!   bootstrap passphrases. Values are never argv, never logged.
//! - `BORG_RELOCATED_REPO_ACCESS_IS_OK=yes`: the repo lives on a drive that
//!   moves between machines by design (the legacy transfer script sets the
//!   same flag for exactly this reason)
//!
//! Security posture (safest unattended mode):
//! - new repos are created with `repokey`: the key sits with the
//!   repo (on the SSD) and the passphrase lives elsewhere (env file or
//!   passphrase file). Stealing the SSD alone yields nothing.
//! - keel NEVER invents a passphrase for an existing repo — that would be a
//!   silent data-loss footgun. It refuses with a clear error instead.
//! - bootstrap (no repo yet, no passphrase source): a 256-bit random
//!   passphrase is generated, stored `0400` at `passphrase_file`, and a loud
//!   notice is printed.
//! - an env-shaped `passphrase_file` (KEY=*** lines) is REFUSED — the
//!   field-test bug #11 sent the whole file as one passphrase. Keel never
//!   parses values out of it; that file belongs in the profile's `env_file`.
//!
//! REFACTOR phase 1 (2026-12-25): the monolithic borg.rs moved into
//! submodules — [`passphrase`] (capture-side env-first resolution +
//! restore-side env-only gate), [`create`] (init + create with live
//! progress parsing), [`prune`] (retention with live visibility),
//! [`browse`] (`borg mount` for the restore TUI). Pure code movement —
//! behavior unchanged.

mod browse;
mod create;
mod passphrase;
mod prune;

// Glob re-exports keep every pre-split `crate::borg::X` path working
// (rustc flags unused glob re-exports; all four submodules have
// external consumers).
pub use browse::*;
pub(crate) use create::*;
pub use passphrase::*;
pub(crate) use prune::*;
