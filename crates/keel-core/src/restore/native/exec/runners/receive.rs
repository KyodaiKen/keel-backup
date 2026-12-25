//! The btrfs-receive runner ([`run_btrfs`]) plus the received-subvol
//! detection trio: subvol_list / pick_received_subvol /
//! cleanup_partial_receive. Split out of the monolithic runners.rs
//! (refactor phase 1, 2026-12-25).

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use super::progress::{LineProgress, TICKS};
use super::{Step, StepEvents};
use crate::engine::proc::stderr_text;

/// twin: restore/helpers.rs `keel_recv_rename` (RECV_HELPER) — landing guard
/// per af28f23 (restore/TWIN.md, pair "d · btrfs receive").
///
/// `zstd -dc <art> | btrfs receive <target>`, then the received-subvol
/// rename: btrfs-progs has NO `subvolume rename`, so the received copy is
/// moved to its captured name via an instant CoW snapshot + delete — the
/// Rust twin of the shell `keel_recv_rename` idiom (helpers.rs). The new
/// subvolume is identified by diffing `btrfs subvolume list` before/after,
/// robust even when the target top level already holds other subvolumes.
/// Multi-level target names (mnt/data) get their parent dirs created.
/// A received copy whose delete fails is kept as leftover with a WARN —
/// never abort the restore over it.
pub(crate) fn run_btrfs(step: &Step, mp: &MultiProgress, ev: Option<&StepEvents>) -> Result<u64> {
    let art = step.payload.as_deref().context("no payload for btrfs-send step")?;
    // Kyo 2026-12-19 (total-bar fix): decoder-input units — the total is
    // the stream file's size; the counter reads the input side (below).
    let finite = step.payload_size.filter(|t| *t > 0);
    let bar = mp.add(ProgressBar::new(finite.unwrap_or(u64::MAX)));
    bar.set_style(
        ProgressStyle::with_template(match finite {
            Some(_) => "{spinner} {msg}  |  {bytes} / {total}  ETA {eta}  →  {prefix}",
            None => "{spinner} {msg}  |  {bytes} read  →  {prefix}",
        })
        .unwrap()
        .tick_chars(TICKS),
    );
    bar.set_message(format!("receiving {} (btrfs)", step.name));
    bar.set_prefix(step.target.display().to_string());

    // Before-list: tolerate failure (target not a btrfs mount yet, no
    // permission) — an empty baseline just means "nothing to diff against";
    // the receive itself reports any real problem.
    let before = subvol_list(&step.target);

    // The stream file opens HERE (fail fast, clear error) — the input pump
    // owns the handle; zstd reads from OUR pipe so the pump can count.
    let mut art_file = std::fs::File::open(art)
        .with_context(|| format!("failed to open stream {}", art.display()))?;
    // Kyo 2026-12-23: every command that runs gets a log line.
    crate::runlog::cmd(&["zstd", "-dc"]);
    let mut zstd = Command::new("zstd")
        .arg("-dc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn zstd")?;
    {
        let t = step.target.display().to_string();
        crate::runlog::cmd(&["btrfs", "receive", &t]);
    }
    let mut recv = Command::new("btrfs")
        .args(["receive"])
        .arg(&step.target)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn btrfs receive")?;

    let mut z_in = zstd.stdin.take().expect("stdin piped");
    let mut z_out = zstd.stdout.take().expect("stdout piped");
    let mut r_in = recv.stdin.take().expect("stdin piped");
    let raw = Arc::new(AtomicU64::new(0));

    // INPUT pump: stream file → zstd stdin, counting the decoder-input
    // bytes (the progress position — Kyo's "data read" metric).
    let raw_pump = raw.clone();
    let pump_in = std::thread::spawn(move || {
        let mut buf = [0u8; 1 << 16];
        loop {
            match art_file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if z_in.write_all(&buf[..n]).is_err() {
                        break; // zstd died — the wait below surfaces it
                    }
                    raw_pump.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
        // z_in dropped here → zstd sees EOF.
    });

    // OUTPUT pump: zstd stdout → btrfs receive (forwards; no counting).
    let pump_out = std::thread::spawn(move || {
        let mut buf = [0u8; 1 << 16];
        loop {
            match z_out.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if r_in.write_all(&buf[..n]).is_err() {
                        break; // btrfs receive died
                    }
                }
                Err(_) => break,
            }
        }
        // r_in dropped here → btrfs receive sees EOF.
    });

    // Piped stdout (TUI child) draws no bar — LineProgress emits throttled
    // text lines (b1), or JSON Progress events when attached (incr. 2).
    let mut lp = LineProgress::bytes(&step.name, "btrfs-send", finite);
    if let Some(e) = ev {
        lp = lp.with_events(e);
    }
    loop {
        if zstd.try_wait().ok().flatten().is_some() {
            break;
        }
        let n = raw.load(Ordering::Relaxed);
        bar.set_position(n);
        lp.tick(n);
        std::thread::sleep(Duration::from_millis(120));
    }
    lp.finish(Some(raw.load(Ordering::Relaxed)));
    let moved = raw.load(Ordering::Relaxed);

    let r_err_h = recv.stderr.take();
    let r_status = recv.wait().context("waiting for btrfs receive")?;
    let r_err = r_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    let in_res = pump_in.join();
    let out_res = pump_out.join();
    let z_err_h = zstd.stderr.take();
    let z_status = zstd.wait().context("waiting for zstd")?;
    let z_err = z_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();

    bar.set_position(raw.load(Ordering::Relaxed));
    bar.finish_and_clear();

    if in_res.is_err() || out_res.is_err() {
        bail!("pipe pump thread panicked while receiving {}", art.display());
    }
    if !r_status.success() {
        // Kyo 2026-12-21 (space safety net): a mid-stream death — the
        // target disk filling up (ENOSPC) is the classic one — leaves a
        // PARTIALLY received subvolume behind, and the rename below only
        // runs on success. Clean it up before bailing so a failed restore
        // does not litter the (wiped) target disk.
        cleanup_partial_receive(&step.target, &before);
        bail!(
            "`btrfs receive {}` failed ({}): {}",
            step.target.display(),
            r_status.code().map(|c| c.to_string()).unwrap_or_default(),
            r_err.trim()
        );
    }
    if !z_status.success() {
        bail!("zstd decompression failed: {}", z_err.trim());
    }

    // Rename: the receive created the subvolume under its captured name
    // (e.g. `.keel-home-2026-12-14T…`); move it to the manifest's subvol.
    let Some(sv) = step.subvol.as_deref().filter(|s| !s.is_empty()) else {
        eprintln!(
            "  WARN: {} has no subvol name in the manifest — the received subvolume keeps its captured name; place it manually",
            step.name
        );
        return Ok(moved);
    };
    let after = subvol_list(&step.target);
    let Some(new) = pick_received_subvol(&before, &after) else {
        eprintln!(
            "  WARN: could not identify the received subvolume for '{}' — place it manually (btrfs subvolume list {})",
            sv, step.target.display()
        );
        return Ok(moved);
    };
    // Multi-level target names (mnt/data) need their parent to exist.
    let dest = step.target.join(sv);
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // A plain directory already sitting at `dest` makes `btrfs subvolume
    // snapshot` silently create the snapshot INSIDE it under the source's
    // basename (exit 0!) — the restore then "succeeds" with the data hidden
    // one level down (`.keel-*` nested under the layout dir; field report
    // 2026-12-20: the rootfs extraction recreates subvolume mount points
    // from the captured live tree, and the placeholder-delete pass ran
    // before the pipeline). Clear empty plain dirs first; refuse anything
    // that holds data or is itself a subvolume — never nest, never destroy.
    if dest.symlink_metadata().is_ok() {
        std::fs::remove_dir(&dest).with_context(|| {
            format!(
                "destination {} already exists and is not an empty directory — refusing to \
                 nest the received subvolume '{new}' inside it (clear it manually or \
                 re-provision the disk)",
                dest.display()
            )
        })?;
    }
    crate::runlog::cmd(&[
        "btrfs",
        "subvolume",
        "snapshot",
        &step.target.join(&new).display().to_string(),
        &dest.display().to_string(),
    ]);
    let snap = Command::new("btrfs")
        .args(["subvolume", "snapshot"])
        .arg(step.target.join(&new))
        .arg(&dest)
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn `btrfs subvolume snapshot`")?;
    if !snap.status.success() {
        bail!(
            "rename of received subvolume '{new}' -> '{sv}' failed: {}",
            String::from_utf8_lossy(&snap.stderr).trim()
        );
    }
    // Defense in depth: the snapshot MUST have landed AT dest — a nested
    // landing means the destination appeared between the clear and the
    // snapshot; keep the received copy for manual placement instead of
    // pretending success.
    crate::runlog::cmd(&["btrfs", "subvolume", "show", &dest.display().to_string()]);
    let verify = Command::new("btrfs")
        .args(["subvolume", "show"])
        .arg(&dest)
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn `btrfs subvolume show`")?;
    if !verify.status.success() {
        bail!(
            "the received subvolume '{new}' did not land at {} — it is kept at {} for \
             manual placement",
            dest.display(),
            step.target.join(&new).display()
        );
    }
    // A leftover received copy is harmless; never abort the restore over it.
    crate::runlog::cmd(&[
        "btrfs",
        "subvolume",
        "delete",
        &step.target.join(&new).display().to_string(),
    ]);
    let del = Command::new("btrfs")
        .args(["subvolume", "delete"])
        .arg(step.target.join(&new))
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn `btrfs subvolume delete`")?;
    if !del.status.success() {
        eprintln!(
            "  WARN: received subvolume '{new}' kept as leftover (delete failed: {})",
            String::from_utf8_lossy(&del.stderr).trim()
        );
    }
    Ok(moved)
}

/// `btrfs subvolume list <path>` → the subvolume paths (last field of each
/// line). Failure (not a btrfs mount, no permission) yields an empty list —
/// the caller treats that as an empty baseline/successor, same as the
/// shell idiom's `2>/dev/null`.
fn subvol_list(target: &Path) -> Vec<String> {
    crate::runlog::cmd(&["btrfs", "subvolume", "list", &target.display().to_string()]);
    Command::new("btrfs")
        .args(["subvolume", "list"])
        .arg(target)
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.split_whitespace().last())
                .filter(|p| !p.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// twin: `keel_recv_rename`'s before/after subvolume-list diff (helpers.rs)
/// — restore/TWIN.md, pair "d · btrfs receive".
///
/// The subvolume a receive just created: in `after` but not `before`,
/// top-level only (no `/` in the name), first one wins. Pure — the shell
/// twin is `comm -13 <(before|sort) <(after|sort) | awk -F/ 'NF==1' | head -n1`.
fn pick_received_subvol(before: &[String], after: &[String]) -> Option<String> {
    let mut b: Vec<&str> = before.iter().map(String::as_str).collect();
    let mut a: Vec<&str> = after.iter().map(String::as_str).collect();
    b.sort_unstable();
    a.sort_unstable();
    a.iter()
        .copied()
        .filter(|p| !b.contains(p))
        .filter(|p| !p.contains('/'))
        .next()
        .map(String::from)
}

/// ENOSPC / mid-stream-failure cleanup (Kyo, 2026-12-21): when
/// `btrfs receive` dies mid-stream it can leave the partially received
/// subvolume on the target. Identify it the SAME way the rename does
/// (diff the subvol list, first new top-level entry) and delete it —
/// best-effort, never abort a (already failed) restore over the cleanup.
fn cleanup_partial_receive(target: &Path, before: &[String]) {
    let after = subvol_list(target);
    let Some(left) = pick_received_subvol(before, &after) else {
        return;
    };
    let path = target.join(&left);
    crate::runlog::cmd(&["btrfs", "subvolume", "delete", &path.display().to_string()]);
    match Command::new("btrfs")
        .args(["subvolume", "delete"])
        .arg(&path)
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) if out.status.success() => {
            eprintln!("  cleaned up the partial receive: deleted {path:?}");
        }
        Ok(out) => eprintln!(
            "  WARN: partial subvolume {path:?} kept (delete failed: {})",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => eprintln!("  WARN: partial subvolume {path:?} kept ({e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn picks_the_new_top_level_subvolume() {
        // shell twin: comm -13 sorted before/after, top-level only, first wins
        let before = v(&["home", "root", "snap1"]);
        let after = v(&[".keel-home-2026-12-14T22-00", "home", "root", "snap1"]);
        assert_eq!(pick_received_subvol(&before, &after).as_deref(), Some(".keel-home-2026-12-14T22-00"));
    }

    #[test]
    fn ignores_nested_and_preexisting_names() {
        let before = v(&["home", "root"]);
        // nested new subvol (contains '/') → not a top-level receive result
        let after = v(&["home", "root", "mnt/data"]);
        assert_eq!(pick_received_subvol(&before, &after), None);
        // pre-existing names are not "new"
        let after2 = v(&["home", "root", "snap1"]);
        assert_eq!(pick_received_subvol(&before, &after2).as_deref(), Some("snap1"));
    }

    #[test]
    fn empty_baselines_and_no_change() {
        // first receive on an empty target: everything in `after` is new
        assert_eq!(pick_received_subvol(&[], &v(&["root"])).as_deref(), Some("root"));
        // nothing changed → nothing to rename
        let before = v(&["home", "root"]);
        assert_eq!(pick_received_subvol(&before, &before), None);
        // multiple new: first in sorted order wins (deterministic)
        let after = v(&["zz-new", "aa-new", "home", "root"]);
        assert_eq!(pick_received_subvol(&before, &after).as_deref(), Some("aa-new"));
    }

}
