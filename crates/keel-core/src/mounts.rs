//! Q③ — the unmount-on-ANY-exit guarantee (Kyo, 2026-12-18): *"every time it
//! can start fresh."* If keel mounted something, keel unmounts it — on the
//! success path, on error, on panic, on Ctrl-C — and anything an uncatchable
//! exit (SIGKILL, power loss) leaked gets swept at the next root restore
//! before a single byte moves.
//!
//! THREE layers, mirroring the backup side's snapshot-cleanup net
//! ([`crate::engine::cleanup`], Kyo-approved 2026-12-15):
//!
//! (a) **Global mount registry + [`MountGuard`].** Every mount keel creates
//!     is tracked; the guard tears it down on `Drop` — which runs on ANY
//!     unwinding exit (normal return, `Err`, panic). `process::exit` and
//!     signal deaths skip `Drop`, which is why (b) and (c) exist.
//!
//! (b) **Signal handlers** ([`install_session`]). SIGINT via the `ctrlc`
//!     crate (delivers on its OWN thread → safe to lock + exit there):
//!     [`cleanup_all`] + report + exit 130 — same shape as the backup
//!     side's handler. SIGTERM: a tiny `sigaction` handler that `raise()`s
//!     SIGINT (async-signal-safe — `raise` only), so the SAME cleanup path
//!     runs for `kill`/`systemctl stop`/session teardown.
//!
//! (c) **Startup sweep** ([`sweep_stale`]). Covers what cannot be caught:
//!     SIGKILL, power loss, `process::exit` races. Every `/mnt/keel-*`
//!     mount point is unmounted (plain first; lazy `-l` fallback for a
//!     still-busy mount, so the point is FREE for this run immediately)
//!     and leftover empty dirs removed — BEFORE anything runs. Gated on
//!     the run lock ([`crate::engine::cleanup::RunLock`]) so a CONCURRENTLY
//!     RUNNING keel's live mount is never touched.
//!
//! Root-only by design ([`enter_restore_session`]): non-root keel runs
//! cannot mount anything (squashfs falls back to unsquashfs), so they have
//! no mounts to guarantee — and no write access to the `/run` lock anyway.
//!
//! Mount-point convention: everything keel mounts lives under
//! `/mnt/keel-*` (mktemp-unique today). The sweep's territory is exactly
//! that prefix — nothing else under `/mnt` is ever touched.
//!
//! FUTURE (bare-metal stages (a)–(g)): mount points will become KNOWN
//! points that can displace a pre-existing mount. The registry already
//! records what keel did (`created_dir`); extending it with the displaced
//! mount's spec (source/fstype/options) to re-mount it on teardown —
//! Kyo's "remount the previous mount, with the same user, if possible"
//! (2026-12-18) — is a best-effort teardown step that never fails a run.
//! Kernel mounts carry no owning user (that nuance is FUSE-only, and keel
//! creates no FUSE mounts), so "same user" reduces to: leave the point's
//! ownership/permissions as they were.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::Context as _;

/// keel's mount-point convention — the sweep's territory.
pub(crate) const KEEL_MNT_PREFIX: &str = "/mnt/keel-";

/// One tracked mount.
#[derive(Debug, Clone)]
pub(crate) struct Tracked {
    pub mountpoint: PathBuf,
    /// keel created the mountpoint DIRECTORY (mktemp) → remove it on
    /// teardown. A known point that already existed is left in place.
    pub(crate) created_dir: bool,
}

static TRACKED: Mutex<Vec<Tracked>> = Mutex::new(Vec::new());
static HANDLER_SET: AtomicBool = AtomicBool::new(false);

/// Register a live mount (idempotent per mountpoint).
pub fn track(mountpoint: PathBuf, created_dir: bool) {
    if let Ok(mut v) = TRACKED.lock() {
        if !v.iter().any(|t| t.mountpoint == mountpoint) {
            v.push(Tracked { mountpoint, created_dir });
        }
    }
}

/// Deregister a mount after a verified explicit teardown.
pub(crate) fn untrack(mountpoint: &Path) {
    if let Ok(mut v) = TRACKED.lock() {
        v.retain(|t| t.mountpoint != mountpoint);
    }
}

/// Current registry contents (insertion order) — tests/reporting.
pub(crate) fn tracked() -> Vec<Tracked> {
    TRACKED.lock().map(|v| v.clone()).unwrap_or_default()
}

/// Tear one mount down: `umount` (plain first — a clean point needs no
/// laziness), then lazy `-l` if it is STILL busy (an engine child mid-stream
/// on an abort path: lazy detach frees the mountpoint for the next run
/// immediately; the filesystem releases when the last fd closes). The dir
/// is removed only when keel created it — and only if it is then empty
/// (remove_dir fails on non-empty; that is fine, we don't fight it).
fn teardown_one(mp: &Path, created_dir: bool) -> Result<(), String> {
    let run = |args: &[&str]| -> Result<(), String> {
        let out = Command::new("umount")
            .args(args)
            .arg(mp)
            .output()
            .map_err(|e| format!("spawning umount: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "umount {}: {}",
                mp.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    };
    if run(&[]).is_err() {
        run(&["-l"])?;
    }
    if created_dir {
        let _ = std::fs::remove_dir(mp);
    }
    Ok(())
}

/// RAII guard: tear the mount down on ANY unwinding exit (normal return,
/// `Err`, panic). Construction does NOT mount — the caller mounts first and
/// only guards a SUCCESSFUL mount (a failed mount → caller removes the dir,
/// never tracks). Drop is best-effort by nature (no reporting channel during
/// unwinding): failures go to the next run's sweep.
pub struct MountGuard {
    mountpoint: PathBuf,
    created_dir: bool,
}

impl MountGuard {
    /// Track an existing mount and return the guard.
    pub fn new(mountpoint: PathBuf, created_dir: bool) -> Self {
        track(mountpoint.clone(), created_dir);
        Self { mountpoint, created_dir }
    }

    /// The mount point this guard tears down.
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        let _ = teardown_one(&self.mountpoint, self.created_dir);
        untrack(&self.mountpoint);
    }
}

/// Tear down EVERY tracked mount (reverse order — innermost first).
/// Returns the failures for reporting; callers never fail a run over a
/// teardown error (the next sweep retries what the signal path could not).
pub(crate) fn cleanup_all() -> Vec<(PathBuf, String)> {
    let list = tracked();
    let mut failed = Vec::new();
    for t in list.iter().rev() {
        if let Err(e) = teardown_one(&t.mountpoint, t.created_dir) {
            failed.push((t.mountpoint.clone(), e));
        }
    }
    failed
}

/// Parse a `/proc/self/mountinfo` dump: field 5 (0-based 4) is the mount
/// point (space-escaped there, so plain splitting is safe). Return every
/// keel-prefixed mount point, in mountinfo order. Short/malformed lines are
/// skipped.
pub(crate) fn keel_mounts_from_mountinfo(mountinfo: &str) -> Vec<PathBuf> {
    mountinfo
        .lines()
        .filter_map(|line| {
            let mp = line.split(' ').nth(4)?;
            // STRING prefix (Path::starts_with is component-wise and would
            // never match the partial "keel-" component).
            mp.starts_with(KEEL_MNT_PREFIX).then(|| PathBuf::from(mp))
        })
        .collect()
}

/// Live mount points strictly under `root`, parsed from
/// `/proc/self/mountinfo` (root-free; catches every mount regardless of
/// how the kernel numbers devices — the exclude set for the preflight size
/// estimation and the capture engines' submount skips). Moved here from
/// `estimate` in 4a-A: engine + plan need it, the estimator only co-owned it.
pub(crate) fn mount_points_under(root: &Path) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    mount_points_from_mountinfo(&text, root)
}

/// Pure: mount points from mountinfo `text` that are strict descendants of
/// `root`. Field 5 of each line is the mount point (space-separated, with
/// `\040`-style escapes for space/tab/newline/backslash).
pub(crate) fn mount_points_from_mountinfo(text: &str, root: &Path) -> Vec<PathBuf> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.split(' ');
            f.next()?; // mount id
            f.next()?; // parent id
            f.next()?; // major:minor
            f.next()?; // root of the mount within its fs
            let mp = f.next()?; // mount point
            let mp = unescape_mount_point(mp);
            let p = PathBuf::from(&mp);
            if p != root && p.starts_with(root) {
                Some(p)
            } else {
                None
            }
        })
        .collect()
}

/// mountinfo escapes: space → `\040`, tab → `\011`, newline → `\012`,
/// backslash → `\134`.
fn unescape_mount_point(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

/// Remove every EMPTY `keel-*` dir under `root` (leftover mount points whose
/// mount failed or whose process died before the rmdir). Returns how many
/// were removed. Non-empty dirs and non-keel entries are left alone.
pub(crate) fn sweep_dirs_in(root: &Path) -> usize {
    let mut n = 0;
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("keel-") {
            continue;
        }
        let p = e.path();
        if p.is_dir() && std::fs::remove_dir(&p).is_ok() {
            n += 1;
        }
    }
    n
}

/// Startup sweep (caller MUST hold the run lock — see module docs): unmount
/// every live `/mnt/keel-*` mount, then remove leftover empty dirs.
/// Returns (unmounted, failures).
pub(crate) fn sweep_stale() -> (usize, Vec<(PathBuf, String)>) {
    let mut failed = Vec::new();
    let mut n = 0;
    if let Ok(mi) = std::fs::read_to_string("/proc/self/mountinfo") {
        for mp in keel_mounts_from_mountinfo(&mi) {
            // created_dir = true: every /mnt/keel-* dir is keel's by
            // convention (mktemp), so teardown may remove it.
            match teardown_one(&mp, true) {
                Ok(()) => n += 1,
                Err(e) => failed.push((mp, e)),
            }
        }
    }
    let dirs = sweep_dirs_in(Path::new("/mnt"));
    (n + dirs, failed)
}

/// Install the signal net (idempotent — the backup side installs its own
/// SIGINT handler for `keel run`, a different subcommand/process, and the
/// TUI's restore child is a separate process again; the guard is belt-and-
/// braces). SIGINT: [`cleanup_all`] + report + exit 130. SIGTERM: forward
/// to SIGINT via `raise()` so the same path runs.
pub(crate) fn install_session() -> anyhow::Result<()> {
    if HANDLER_SET.swap(true, Ordering::AcqRel) {
        return Ok(());
    }
    ctrlc::set_handler(|| {
        let failed = cleanup_all();
        if failed.is_empty() {
            eprintln!("keel: interrupted (SIGINT) — all keel mount points unmounted");
        } else {
            eprintln!(
                "keel: interrupted (SIGINT) — could NOT unmount {} mount point(s):",
                failed.len()
            );
            for (p, e) in &failed {
                eprintln!("  {} — {e}", p.display());
            }
            eprintln!("  (the next root restore sweeps them at startup)");
        }
        std::process::exit(130);
    })
    .context("installing the SIGINT handler")?;
    install_sigterm_forwarder().context("installing the SIGTERM forwarder")?;
    Ok(())
}

/// SIGTERM → `raise(SIGINT)`: async-signal-safe (raise only), and the SIGINT
/// handler — ctrlc's, on its own thread — does the real cleanup. With no
/// handler installed SIGINT's default disposition kills the process, exactly
/// like SIGTERM's default — no regression possible.
extern "C" fn sigterm_to_sigint(_sig: libc::c_int) {
    // SAFETY: raise() is async-signal-safe; SIGINT is not blocked here (the
    // sigaction mask is zeroed), so the ctrlc-installed SIGINT handler fires.
    unsafe {
        libc::raise(libc::SIGINT);
    }
}

fn install_sigterm_forwarder() -> anyhow::Result<()> {
    // SAFETY: sigaction(2) with a zero-initialized struct, the handler slot
    // set to a fn(c_int) pointer cast through the union slot (the C union
    // `sa_handler`/`sa_sigaction` shares one pointer slot on every Linux
    // ABI; the extra siginfo/ucxt arguments are simply never read). The
    // handler itself only calls `raise` — async-signal-safe.
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = sigterm_to_sigint as *const () as libc::sighandler_t;
        act.sa_flags = libc::SA_RESTART;
        let rc = libc::sigaction(libc::SIGTERM, &act, std::ptr::null_mut());
        anyhow::ensure!(rc == 0, "sigaction(SIGTERM) failed (rc {rc})");
    }
    Ok(())
}

/// Root-only session entry for native restore (Q③): acquire the run lock
/// (so the sweep can never touch a concurrently running keel's live mounts),
/// install the signal net, sweep stale `/mnt/keel-*`. Returns the held lock
/// (`None` for non-root — nothing to guarantee, no `/run` access either).
pub(crate) fn enter_restore_session() -> anyhow::Result<Option<crate::engine::cleanup::RunLock>> {
    if !is_root() {
        return Ok(None);
    }
    let lock = crate::engine::cleanup::RunLock::acquire()?;
    install_session()?;
    let (n, failed) = sweep_stale();
    if n > 0 || !failed.is_empty() {
        eprintln!("keel: startup sweep — cleaned {n} stale mount point(s) under /mnt");
        for (p, e) in &failed {
            // ASCII prefix: this stderr stream is styled by the TUI's
            // style_restore_line (fail = red); ✔✘ glyphs render
            // double-width on emoji-fallback terminals (Kyo 2026-12-21).
            eprintln!("  fail {}: {e}", p.display());
        }
        if !failed.is_empty() {
            eprintln!("  (continuing — the stale mounts stay; check them manually)");
        }
    }
    Ok(Some(lock))
}

/// Effective uid == 0? (`id -u` — same no-libc style as the restore runners;
/// libc here is only for the sigaction FFI.)
pub(crate) fn is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<u32>().ok())
        == Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uniq(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("keel-mounts-test-{tag}-{}", std::process::id()))
    }

    #[test]
    fn mountinfo_parses_descendants_only() {
        // fixture: id parent maj:min root mp opts... - fstype src super
        let text = "\
36 35 259:4 / / rw,noatime shared:1 - ext4 /dev/nvme1n1p4 rw
37 36 0:30 / /home rw,relatime shared:2 - btrfs /dev/nvme0n1p3 rw
38 36 0:31 / /mnt\\040data rw - btrfs /dev/nvme0n1p3 rw
39 36 0:25 / /proc rw,nosuid - proc proc rw
40 36 0:26 / /nope/elsewhere rw - tmpfs tmpfs rw
";
        let mps = mount_points_from_mountinfo(text, Path::new("/"));
        assert!(mps.contains(&PathBuf::from("/home")));
        assert!(mps.contains(&PathBuf::from("/mnt data")), "escaped space: {mps:?}");
        assert!(mps.contains(&PathBuf::from("/proc")));
        assert!(mps.contains(&PathBuf::from("/nope/elsewhere")));
        // the root itself is the source, not an exclusion
        assert!(!mps.contains(&PathBuf::from("/")));
        // non-descendants of /srv are excluded even though they're mounts
        let mps2 = mount_points_from_mountinfo(text, Path::new("/srv"));
        assert!(mps2.is_empty(), "{mps2:?}");
    }

    #[test]
    fn mountinfo_parses_keel_mountpoints() {
        let mi = "22 21 0:53 / /mnt/keel-sq.abc123 rw,relatime - squashfs /dev/loop0 rw\n\
                  23 21 8:1 / /home rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
                  24 21 0:54 / /mnt/keel-target ro,relatime - btrfs /dev/nvme0n1p3 rw\n\
                  junk line\n\
                  25 21 0:55 / /mnt/keel-esp rw - vfat /dev/nvme0n1p1 rw\n";
        let got = keel_mounts_from_mountinfo(mi);
        assert_eq!(
            got,
            vec![
                PathBuf::from("/mnt/keel-sq.abc123"),
                PathBuf::from("/mnt/keel-target"),
                PathBuf::from("/mnt/keel-esp"),
            ],
            "keel-prefixed mount points, in order; /home and junk skipped"
        );
    }

    #[test]
    fn registry_track_is_idempotent_and_untrack_removes() {
        let a = uniq("reg-a");
        let b = uniq("reg-b");
        track(a.clone(), true);
        track(a.clone(), true); // idempotent
        track(b.clone(), false);
        let mine = tracked()
            .iter()
            .filter(|t| {
                t.mountpoint
                    .file_name()
                    .map(|n| n.to_string_lossy().starts_with("keel-mounts-test-"))
                    .unwrap_or(false)
            })
            .count();
        assert!(mine >= 2, "both registered (got {mine})");
        untrack(&a);
        assert!(!tracked().iter().any(|t| t.mountpoint == a), "untracked");
        assert!(tracked().iter().any(|t| t.mountpoint == b), "b survives");
        untrack(&b);
    }

    #[test]
    fn guard_drop_untracks_even_when_umount_fails() {
        // No real mount exists at this path: teardown_one's umount fails
        // (plain AND lazy) — Drop must ignore that and still untrack.
        let p = uniq("guard");
        let g = MountGuard::new(p.clone(), true);
        assert!(tracked().iter().any(|t| t.mountpoint == p));
        drop(g);
        assert!(!tracked().iter().any(|t| t.mountpoint == p), "Drop untracked");
    }

    #[test]
    fn sweep_dirs_removes_empty_keel_dirs_only() {
        let root = uniq("sweep");
        std::fs::create_dir_all(root.join("keel-a")).unwrap();
        std::fs::create_dir_all(root.join("keel-b")).unwrap();
        std::fs::write(root.join("keel-b").join("junk"), b"x").unwrap();
        std::fs::create_dir_all(root.join("other")).unwrap();
        let n = sweep_dirs_in(&root);
        assert_eq!(n, 1, "only the empty keel dir removed");
        assert!(!root.join("keel-a").exists(), "empty keel dir gone");
        assert!(root.join("keel-b").exists(), "non-empty keel dir kept");
        assert!(root.join("other").exists(), "non-keel dir untouched");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cleanup_all_reports_failures_without_panicking() {
        // A tracked path that was never really mounted: umount fails (plain
        // and lazy) → the failure is REPORTED, nothing panics, nothing is
        // silently swallowed.
        let p = uniq("cleanup");
        track(p.clone(), false);
        let failed = cleanup_all();
        assert!(
            failed.iter().any(|(mp, _)| *mp == p),
            "failure reported for the never-mounted point: {failed:?}"
        );
        untrack(&p);
    }
}
