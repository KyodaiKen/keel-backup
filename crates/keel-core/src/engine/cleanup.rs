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
//! - The handler does NOT unmount keel-managed mount points — `keel run`
//!   mounts nothing, so there is nothing to unmount here. Native restore's
//!   mounts have their own net: `crate::mounts` (Q③, Kyo 2026-12-18) —
//!   registry + Drop guard + its own SIGINT/SIGTERM handlers + startup sweep
//!   of `/mnt/keel-*` (root restores only).
//! - The sweep only sees the CURRENT profile's sources (a removed source's
//!   orphans need a manual `btrfs subvolume delete`). Documented limitation.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::Context as _;

/// Live `.keel-*` snapshots tracked by SnapGuard (union across sources).
static TRACKED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Engine children spawned by this process (btrfs send, mksquashfs, tar,
/// zstd, borg) — the abort paths kill them BEFORE deleting snapshots: a
/// running stream holds an open reference to the snapshot it reads, and
/// `btrfs subvolume delete` on a referenced subvolume fails EBUSY
/// (field-test Bug 20a7115:3 — the SIGINT handler used to race the
/// children, the deletes failed, and the count still claimed success).
/// Entries are (pid, starttime): the starttime (/proc/<pid>/stat field
/// 22, clock ticks since boot) makes the kill PID-recycling-safe — a
/// recycled pid is never signalled by mistake. Dead/recycled entries are
/// skipped at kill time; no unregister needed.
static CHILDREN: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
/// Set right before `cmd_run` returns normally — suppresses the SIGINT
/// handler in the tiny window between run completion and process exit.
static FINISHED: AtomicBool = AtomicBool::new(false);

/// keel's snapshot naming convention (`send::snapshot_dest`): `.keel-<name>`
/// (stable per source — borg's files cache is keyed by absolute file path).
pub(crate) fn is_keel_snap_name(name: &str) -> bool {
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
pub(crate) fn untrack(p: &Path) {
    if let Ok(mut v) = TRACKED.lock() {
        v.retain(|x| x != p);
    }
}

/// Drain the registry WITHOUT deleting (test seam; [`delete_all_tracked`]
/// builds on this).
pub(crate) fn drain_tracked() -> Vec<PathBuf> {
    TRACKED
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default()
}

/// Register a spawned engine child for the abort-time kill (see
/// [`CHILDREN`]). A pid whose /proc entry is already gone records nothing.
pub(crate) fn register_child(pid: u32) {
    let Some(st) = proc_starttime(pid) else {
        return;
    };
    if let Ok(mut v) = CHILDREN.lock() {
        if !v.contains(&(pid, st)) {
            v.push((pid, st));
        }
    }
}

/// /proc/<pid>/stat field 22 — the process start time in clock ticks
/// since boot. `None` = the process is gone. Parsing: comm (field 2) may
/// contain spaces, tabs and even parentheses, so split AFTER the last
/// ')'; the remainder starts at field 3, making field 22 its 20th token
/// (index 19). Verified empirically 2026-12-17 (ticks/100 Hz + boot ==
/// `ps -o lstart`, exact to the second).
fn proc_starttime(pid: u32) -> Option<u64> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = text.rsplit_once(')')?.1;
    after.split_whitespace().nth(19)?.parse().ok()
}

/// Kill every tracked child whose pid still matches its recorded starttime
/// (SIGKILL — the streaming tools have no cleanup value once a run is
/// aborted, and a deterministic death is what releases the snapshot
/// references). Returns how many children were killed. DRAINS the
/// registry: killed children are never signalled again.
pub fn kill_tracked_children() -> usize {
    let v: Vec<(u32, u64)> = CHILDREN
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default();
    let mut killed = 0;
    for (pid, st) in &v {
        // starttime re-check: the pid may be gone (skip) or recycled by an
        // unrelated process (starttime differs — skip, never signal it).
        if proc_starttime(*pid).as_ref() != Some(st) {
            continue;
        }
        #[cfg(unix)]
        {
            // SAFETY: the pid was verified against its starttime moments
            // ago; worst case (recycled in between) the signal hits a
            // foreign pid — the same trade-off interrupt_run documents —
            // and ESRCH/EPERM are ignored.
            unsafe {
                kill(*pid as i32, SIGKILL);
            }
        }
        killed += 1;
    }
    killed
}

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}
#[cfg(unix)]
const SIGKILL: i32 = 9;

/// `btrfs subvolume delete` — `Ok(())` or `Err` carrying btrfs's own
/// stderr (or the spawn error) for honest failure reporting. The old
/// void version let the SIGINT handler count ATTEMPTS as deletions
/// (field-test Bug 20a7115:3: "deleted 1 in-flight snapshot(s)" while
/// the snapshot survived).
fn delete_subvol(p: &Path) -> Result<(), String> {
    let out = std::process::Command::new("btrfs")
        .args(["subvolume", "delete"])
        .arg(p)
        .output()
        .map_err(|e| format!("spawning btrfs: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(if err.is_empty() {
        format!("btrfs exited with {}", out.status)
    } else {
        err
    })
}

/// Delete with bounded retries: EBUSY is the expected failure while a
/// killed child's kernel-side teardown drops its snapshot references —
/// 3 attempts, 400 ms apart, is ample in practice.
fn delete_subvol_retry(p: &Path) -> Result<(), String> {
    let mut last = delete_subvol(p);
    for _ in 1..3 {
        if last.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
        last = delete_subvol(p);
    }
    last
}

/// Delete every tracked snapshot with honest accounting: returns
/// (deleted, failed), where `failed` carries each snapshot's btrfs error
/// — callers report it instead of letting it vanish (field-test Bug
/// 20a7115:3). Does NOT kill children: abort paths call
/// [`kill_tracked_children`] first (the SIGINT handler and the TUI's
/// confirmed-abort do, via [`abort_cleanup`]); plain post-run cleanup
/// has no live children.
pub fn delete_all_tracked() -> (usize, Vec<(PathBuf, String)>) {
    let v = drain_tracked();
    let mut deleted = 0;
    let mut failed = Vec::new();
    for p in &v {
        match delete_subvol_retry(p) {
            Ok(()) => deleted += 1,
            Err(e) => failed.push((p.clone(), e)),
        }
    }
    (deleted, failed)
}

/// Abort-path cleanup: kill the tracked engine children first (they hold
/// open references to the snapshots — deleting under them fails EBUSY),
/// give the kernel-side teardown a moment, then delete. Returns
/// (deleted, failed) for the caller's report.
pub(crate) fn abort_cleanup() -> (usize, Vec<(PathBuf, String)>) {
    kill_tracked_children();
    std::thread::sleep(std::time::Duration::from_millis(300));
    delete_all_tracked()
}

/// Install the SIGINT handler for `keel run` (once per process). The `ctrlc`
/// crate delivers the handler on its OWN thread — safe to lock [`TRACKED`]
/// and call `process::exit` there. Installation failure is fatal: the whole
/// point of this feature is the interrupt path.
pub(crate) fn install_interrupt_handler() -> anyhow::Result<()> {
    ctrlc::set_handler(|| {
        if FINISHED.load(Ordering::Acquire) {
            return;
        }
        let (deleted, failed) = abort_cleanup();
        if failed.is_empty() {
            eprintln!(
                "keel: interrupted (SIGINT) — deleted {deleted} in-flight snapshot(s); \
                 a partial day-dir may remain"
            );
        } else {
            // Honest reporting (field-test Bug 20a7115:3): never count
            // attempts as deletions again.
            eprintln!(
                "keel: interrupted (SIGINT) — deleted {deleted}, could NOT delete {} \
                 in-flight snapshot(s):",
                failed.len()
            );
            for (p, e) in &failed {
                eprintln!("  {} — {e}", p.display());
            }
            eprintln!(
                "keel: remove them manually (`btrfs subvolume delete <path>`) if they \
                 persist; a partial day-dir may remain"
            );
        }
        std::process::exit(130);
    })
    .context("installing the SIGINT handler")?;
    Ok(())
}

/// Mark the run finished normally — the SIGINT handler becomes a no-op.
pub(crate) fn mark_finished() {
    FINISHED.store(true, Ordering::Release);
}

// ---- (b) startup sweep ---------------------------------------------------

/// Delete stale `.keel-*` snapshots under the given parent dirs. Call ONLY
/// while holding the [`RunLock`]. Each candidate must verify as a real btrfs
/// subvolume (`btrfs subvolume show`) before deletion — a stray directory
/// that happens to be named `.keel-*` is never touched. Returns
/// (deleted, failed) — failures (e.g. EBUSY from an orphaned stream of a
/// SIGKILLed run) are reported by the caller, never silently dropped.
pub(crate) fn sweep_stale(parents: &[PathBuf]) -> (usize, Vec<(PathBuf, String)>) {
    let mut deleted = 0;
    let mut failed = Vec::new();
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
            match delete_subvol_retry(&p) {
                Ok(()) => deleted += 1,
                Err(e) => failed.push((p, e)),
            }
        }
    }
    (deleted, failed)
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

        // delete_all_tracked: honest accounting + registry drained. In the
        // test container the `btrfs` binary may be absent or the paths
        // nonexistent — those attempts land in `failed` with their error
        // (by design: failures are never dropped, see Bug 20a7115:3). This
        // makes the test take ~1.6 s when both retries fail.
        track(PathBuf::from("/tmp/keel-test-x/.keel-x-1"));
        track(PathBuf::from("/tmp/keel-test-y/.keel-y-1"));
        let (deleted, failed) = delete_all_tracked();
        assert_eq!(deleted + failed.len(), 2);
        for (_, e) in &failed {
            assert!(!e.is_empty(), "failed entry carries the btrfs error");
        }
        assert!(drain_tracked().is_empty());
    }

    #[test]
    fn child_registry_starttime_guard() {
        // Own pid: starttime parses and the registry accepts the entry.
        let me = std::process::id();
        assert!(proc_starttime(me).is_some(), "own /proc/<pid>/stat parses");
        register_child(me);
        // Dead pid: nothing recorded.
        register_child(999_999_999);
        assert_eq!(proc_starttime(999_999_999), None);
        // NEVER call kill_tracked_children() with our own pid registered —
        // it would SIGKILL the test process. Clean the entry directly.
        let mut v = CHILDREN.lock().unwrap();
        assert_eq!(*v, vec![(me, v[0].1)]);
        v.retain(|p| p.0 != me);
        drop(v);
        assert!(CHILDREN.lock().unwrap().is_empty());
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
