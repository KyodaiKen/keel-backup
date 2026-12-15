//! #13: snapshot-lifecycle safety net — the "cleaned on every exit path"
//! promise, made real (field-test bug #13: a double-Ctrl-C cancel left the
//! btrfs snapshot behind).
//!
//! TWO independent layers (both approved by Kyo, 2026-12-15):
//!
//! (a) **SIGINT handler.** `SnapGuard` cleans via `Drop` — but Drop only runs
//!     when the process UNWINDS (normal return / Err / panic). SIGINT's
//!     default disposition kills the process instantly WITHOUT unwinding, so
//!     Drop never ran. We install a handler via the `ctrlc` crate (it delivers
//!     the callback on a dedicated thread, so locking here and `process::exit`
//!     are safe): it deletes every tracked live `.keel-*` snapshot from the
//!     global registry, then exits 130.
//!
//! (b) **Startup sweep.** `keel run` deletes any leftover `.keel-*` snapshots
//!     under its sources' parent dirs before starting. Covers what the handler
//!     cannot: SIGKILL, power loss, hard crashes. Requires the run lock (below)
//!     so a snapshot belonging to a CONCURRENTLY RUNNING keel is never touched.
//!
//! Scope notes:
//! - The registry/handler covers BACKUP snapshots only (`.keel-*`, created by
//!   [`super::send::snapshot`]). Restore's transient received-copy snapshots
//!   are different (different names, deleted immediately, leftover harmless).
//! - The handler does NOT unmount keel-managed mount points — `process::exit`
//!   skips that cleanup; the mount stays (harmless, removable later).
//! - The sweep only sees the CURRENT profile's sources (a removed source's
//!   orphans need a manual `btrfs subvolume delete`). Documented limitation.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::Context as _;

/// Live `.keel-*` snapshots tracked by SnapGuard (union across sources).
static TRACKED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Set right before `cmd_run` returns normally — suppresses the SIGINT
/// handler in the tiny window between run completion and process exit.
static FINISHED: AtomicBool = AtomicBool::new(false);

/// keel's snapshot naming convention (`send::snapshot_dest`): `.keel-<name>-<ts>`.
pub fn is_keel_snap_name(name: &str) -> bool {
    name.starts_with(".keel-")
}

/// Register a live snapshot for SIGINT cleanup (idempotent).
pub fn track(p: PathBuf) {
    if let Ok(mut v) = TRACKED.lock() {
        if !v.contains(&p) {
            v.push(p);
        }
    }
}

/// Deregister a snapshot (already deleted or handed off).
pub fn untrack(p: &Path) {
    if let Ok(mut v) = TRACKED.lock() {
        v.retain(|x| x != p);
    }
}

/// Drain the registry WITHOUT deleting (test seam; [`delete_all_tracked`]
/// builds on this).
pub fn drain_tracked() -> Vec<PathBuf> {
    TRACKED
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default()
}

/// `btrfs subvolume delete`, errors ignored (best-effort cleanup).
fn delete_subvol(p: &Path) {
    let _ = std::process::Command::new("btrfs")
        .args(["subvolume", "delete"])
        .arg(p)
        .output();
}

/// Delete every tracked snapshot; returns how many were attempted.
pub fn delete_all_tracked() -> usize {
    let v = drain_tracked();
    let n = v.len();
    for p in &v {
        delete_subvol(p);
    }
    n
}

/// Install the SIGINT handler for `keel run` (once per process). The `ctrlc`
/// crate delivers the handler on its OWN thread — safe to lock [`TRACKED`]
/// and call `process::exit` there. Installation failure is fatal: the whole
/// point of this feature is the interrupt path.
pub fn install_interrupt_handler() -> anyhow::Result<()> {
    ctrlc::set_handler(|| {
        if FINISHED.load(Ordering::Acquire) {
            return;
        }
        let n = delete_all_tracked();
        eprintln!(
            "keel: interrupted (SIGINT) — deleted {n} in-flight snapshot(s); \
             a partial day-dir may remain"
        );
        std::process::exit(130);
    })
    .context("installing the SIGINT handler")?;
    Ok(())
}

/// Mark the run finished normally — the SIGINT handler becomes a no-op.
pub fn mark_finished() {
    FINISHED.store(true, Ordering::Release);
}

// ---- (b) startup sweep ---------------------------------------------------

/// Delete stale `.keel-*` snapshots under the given parent dirs. Call ONLY
/// while holding the [`RunLock`]. Each candidate must verify as a real btrfs
/// subvolume (`btrfs subvolume show`) before deletion — a stray directory
/// that happens to be named `.keel-*` is never touched. Returns the number
/// deleted.
pub fn sweep_stale(parents: &[PathBuf]) -> usize {
    let mut deleted = 0;
    let mut seen = BTreeSet::new();
    for dir in parents {
        if !seen.insert(dir.clone()) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for ent in rd.flatten() {
            let Some(name) = ent.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !is_keel_snap_name(&name) {
                continue;
            }
            let p = ent.path();
            let is_subvol = std::process::Command::new("btrfs")
                .args(["subvolume", "show"])
                .arg(&p)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !is_subvol {
                continue;
            }
            let ok = std::process::Command::new("btrfs")
                .args(["subvolume", "delete"])
                .arg(&p)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if ok {
                deleted += 1;
            }
        }
    }
    deleted
}

// ---- run lock (sweep safety) ----------------------------------------------

/// Single-run lock: the lock file holds the pid. A LIVE pid → refuse to
/// start (another keel run is active — its snapshots are NOT stale). A dead
/// pid (crashed/killed run) or unreadable file → take over. Removed on drop.
#[derive(Debug)]
pub struct RunLock {
    path: PathBuf,
}

impl RunLock {
    pub fn acquire() -> anyhow::Result<Self> {
        Self::at(PathBuf::from("/run/keel-run.lock"))
    }

    /// Path-injectable core (tests use a temp dir).
    pub fn at(path: PathBuf) -> anyhow::Result<Self> {
        use std::io::Write as _;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                let _ = writeln!(f, "{}", std::process::id());
                Ok(Self { path })
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let pid = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok());
                if let Some(pid) = pid.filter(|p| pid_alive(*p)) {
                    anyhow::bail!(
                        "another keel run is active (pid {pid}) — refusing to start \
                         (lock {}; delete the file only if you are sure no run is active)",
                        path.display()
                    );
                }
                // Stale (crashed run) or unreadable → take over.
                std::fs::write(&path, format!("{}\n", std::process::id()))
                    .with_context(|| format!("taking over stale lock {}", path.display()))?;
                Ok(Self { path })
            }
            Err(e) => Err(e).with_context(|| format!("opening lock {}", path.display())),
        }
    }
}

/// procfs liveness check. A failed check (no /proc) counts as dead — the
/// takeover path is the safer default for a lock we cannot verify.
fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

impl Drop for RunLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keel_snap_name_shapes() {
        assert!(is_keel_snap_name(".keel-home-2026-12-15-22-00-00"));
        assert!(is_keel_snap_name(".keel-"));
        assert!(!is_keel_snap_name("home"));
        assert!(!is_keel_snap_name(".btrbk-home-1"));
        assert!(!is_keel_snap_name("keel-home"));
        assert!(!is_keel_snap_name(""));
    }

    #[test]
    fn registry_track_untrack_drain_delete() {
        // Single test fn: TRACKED is a process-global, so all registry
        // behaviour is exercised in one place (no parallel-test interference).
        let a = PathBuf::from("/tmp/keel-test-a/.keel-a-1");
        let b = PathBuf::from("/tmp/keel-test-b/.keel-b-1");
        track(a.clone());
        track(a.clone()); // idempotent
        track(b.clone());
        assert_eq!(drain_tracked(), vec![a.clone(), b.clone()]);
        assert!(drain_tracked().is_empty());

        track(a.clone());
        track(b.clone());
        untrack(&a);
        assert_eq!(drain_tracked(), vec![b]);

        // delete_all_tracked: counts + empties (the `btrfs` call itself is
        // best-effort; in the test container the binary may be absent or the
        // paths nonexistent — errors are ignored by design).
        track(PathBuf::from("/tmp/keel-test-x/.keel-x-1"));
        track(PathBuf::from("/tmp/keel-test-y/.keel-y-1"));
        assert_eq!(delete_all_tracked(), 2);
        assert!(drain_tracked().is_empty());
    }

    #[test]
    fn run_lock_excludes_live_pid_takes_over_stale() {
        let dir = std::env::temp_dir().join(format!("keel-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keel-run.lock");

        // First acquire: ok.
        let lock = RunLock::at(path.clone()).unwrap();
        // Second acquire while the first is held (our own live pid): refuse.
        let e = RunLock::at(path.clone()).unwrap_err().to_string();
        assert!(e.contains("another keel run is active"), "{e}");
        drop(lock);

        // After drop: reacquirable.
        let lock2 = RunLock::at(path.clone()).unwrap();
        drop(lock2);

        // Stale lock (dead pid): take over. 999999999 is far beyond any live
        // pid in practice; procfs says dead → takeover, not refusal.
        std::fs::write(&path, "999999999\n").unwrap();
        let lock3 = RunLock::at(path.clone()).unwrap();
        drop(lock3);
        assert!(!path.exists(), "drop removes the lock file");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mark_finished_suppresses_nothing_panic_free() {
        // mark_finished is a plain store — just exercise both transitions.
        mark_finished();
        // (FINISHED has no reset by design: a finished run never un-finishes.)
    }
}
