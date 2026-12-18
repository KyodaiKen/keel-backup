//! Engine runners: the actual `std::process::Command` pipelines per engine,
//! with the spinner/bar idiom `keel run` uses. Shapes mirror the generator
//! (gen/content.rs) and the dry-run renderer — see `mod.rs` for the module
//! overview.

use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use super::Step;
use crate::engine::proc::stderr_text;

/// Spinner frames, same set as `cmd_run`'s bars.
const TICKS: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";

/// `zstd -dc <art> | tar -x -C <target> --numeric-owner --xattrs --xattrs-include='*' [--same-owner]`.
/// The pump thread counts extracted raw bytes (the progress position); both
/// children's stderr is kept for the error message.
pub(super) fn run_tar(step: &Step, root: bool, mp: &MultiProgress) -> Result<()> {
    let art = step.payload.as_deref().context("no payload for tar step")?;
    let finite = step.raw_total.filter(|t| *t > 0);
    let bar = mp.add(ProgressBar::new(finite.unwrap_or(u64::MAX)));
    bar.set_style(
        ProgressStyle::with_template(match finite {
            Some(_) => "{spinner} {msg}  |  {bytes} / {total}  ETA {eta}  →  {prefix}",
            None => "{spinner} {msg}  |  {bytes} extracted  →  {prefix}",
        })
        .unwrap()
        .tick_chars(TICKS),
    );
    bar.set_message(format!("restoring {} (tar)", step.name));
    bar.set_prefix(step.target.display().to_string());

    let mut zstd = Command::new("zstd")
        .arg("-dc")
        .arg(art)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn zstd")?;

    // Options FIRST (GNU tar rejects options after positional args, `-C`
    // included) — same rule as the capture side in engine::tar.
    let mut targs: Vec<String> = vec![
        "-x".to_string(),
        "-C".to_string(),
        step.target.to_string_lossy().to_string(),
        "--numeric-owner".to_string(),
        // --xattrs: restore the SELinux/user xattrs the capture side stored
        // (tar 1.35 default extract restores nothing → kernel assigns the
        // extracting process's default context → mislabeled, unbootable
        // system; the /.autorelabel net can't even exec then).
        "--xattrs".to_string(),
    ];
    // --xattrs-include='*': tar 1.35's extract side restores ONLY user.*
    // xattrs without an include pattern (xattrs.c: xattrs_kw_included,
    // archiving=false) — security.selinux is silently masked before
    // setxattr is ever called (field bug 2026-12-18). No shell here, so the
    // arg is the literal `*`. ESP (vfat) keeps the defaults: the fs cannot
    // hold xattrs and the flag would spam a per-file ENOTSUP warning.
    if !step.esp {
        targs.push("--xattrs-include=*".to_string());
    }
    if root {
        targs.push("--same-owner".to_string());
    }
    let mut tar = Command::new("tar")
        .args(&targs)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn tar")?;

    let mut z_out = zstd.stdout.take().expect("stdout piped");
    let mut t_in = tar.stdin.take().expect("stdin piped");
    let raw = Arc::new(AtomicU64::new(0));

    // Pump thread: decompressed bytes → tar, counting as they flow.
    let raw_pump = raw.clone();
    let pump = std::thread::spawn(move || {
        let mut buf = [0u8; 1 << 16];
        loop {
            match z_out.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if t_in.write_all(&buf[..n]).is_err() {
                        break; // tar died
                    }
                    raw_pump.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
        // t_in dropped here → tar sees EOF.
    });

    // Progress: poll until the decompressor finishes.
    loop {
        if zstd.try_wait().ok().flatten().is_some() {
            break;
        }
        bar.set_position(raw.load(Ordering::Relaxed));
        std::thread::sleep(Duration::from_millis(120));
    }

    let t_err_h = tar.stderr.take();
    let t_status = tar.wait().context("waiting for tar")?;
    let t_err = t_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    let pump_res = pump.join();
    let z_err_h = zstd.stderr.take();
    let z_status = zstd.wait().context("waiting for zstd")?;
    let z_err = z_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();

    bar.set_position(raw.load(Ordering::Relaxed));
    bar.finish_and_clear();

    if pump_res.is_err() {
        bail!("pipe pump thread panicked while extracting {}", art.display());
    }
    if !t_status.success() {
        bail!(
            "`tar -x` failed ({}): {}",
            t_status.code().map(|c| c.to_string()).unwrap_or_default(),
            t_err.trim()
        );
    }
    if !z_status.success() {
        bail!("zstd decompression failed: {}", z_err.trim());
    }
    Ok(())
}

/// `zstd -dc <art> | btrfs receive <target>`, then the received-subvol
/// rename: btrfs-progs has NO `subvolume rename`, so the received copy is
/// moved to its captured name via an instant CoW snapshot + delete — the
/// Rust twin of the shell `keel_recv_rename` idiom (helpers.rs). The new
/// subvolume is identified by diffing `btrfs subvolume list` before/after,
/// robust even when the target top level already holds other subvolumes.
/// Multi-level target names (mnt/data) get their parent dirs created.
/// A received copy whose delete fails is kept as leftover with a WARN —
/// never abort the restore over it.
pub(super) fn run_btrfs(step: &Step, mp: &MultiProgress) -> Result<()> {
    let art = step.payload.as_deref().context("no payload for btrfs-send step")?;
    let finite = step.raw_total.filter(|t| *t > 0);
    let bar = mp.add(ProgressBar::new(finite.unwrap_or(u64::MAX)));
    bar.set_style(
        ProgressStyle::with_template(match finite {
            Some(_) => "{spinner} {msg}  |  {bytes} / {total}  ETA {eta}  →  {prefix}",
            None => "{spinner} {msg}  |  {bytes} received  →  {prefix}",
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

    let mut zstd = Command::new("zstd")
        .arg("-dc")
        .arg(art)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn zstd")?;
    let mut recv = Command::new("btrfs")
        .args(["receive"])
        .arg(&step.target)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn btrfs receive")?;

    let mut z_out = zstd.stdout.take().expect("stdout piped");
    let mut r_in = recv.stdin.take().expect("stdin piped");
    let raw = Arc::new(AtomicU64::new(0));

    // Pump thread: decompressed stream → btrfs receive, counting as it flows.
    let raw_pump = raw.clone();
    let pump = std::thread::spawn(move || {
        let mut buf = [0u8; 1 << 16];
        loop {
            match z_out.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if r_in.write_all(&buf[..n]).is_err() {
                        break; // btrfs receive died
                    }
                    raw_pump.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
        // r_in dropped here → btrfs receive sees EOF.
    });

    loop {
        if zstd.try_wait().ok().flatten().is_some() {
            break;
        }
        bar.set_position(raw.load(Ordering::Relaxed));
        std::thread::sleep(Duration::from_millis(120));
    }

    let r_err_h = recv.stderr.take();
    let r_status = recv.wait().context("waiting for btrfs receive")?;
    let r_err = r_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    let pump_res = pump.join();
    let z_err_h = zstd.stderr.take();
    let z_status = zstd.wait().context("waiting for zstd")?;
    let z_err = z_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();

    bar.set_position(raw.load(Ordering::Relaxed));
    bar.finish_and_clear();

    if pump_res.is_err() {
        bail!("pipe pump thread panicked while receiving {}", art.display());
    }
    if !r_status.success() {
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
        return Ok(());
    };
    let after = subvol_list(&step.target);
    let Some(new) = pick_received_subvol(&before, &after) else {
        eprintln!(
            "  WARN: could not identify the received subvolume for '{}' — place it manually (btrfs subvolume list {})",
            sv, step.target.display()
        );
        return Ok(());
    };
    // Multi-level target names (mnt/data) need their parent to exist.
    let dest = step.target.join(sv);
    if let Some(parent) = dest.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let snap = Command::new("btrfs")
        .args(["subvolume", "snapshot"])
        .arg(step.target.join(&new))
        .arg(&dest)
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn `btrfs subvolume snapshot`")?;
    if !snap.status.success() {
        bail!(
            "rename of received subvolume '{new}' → '{sv}' failed: {}",
            String::from_utf8_lossy(&snap.stderr).trim()
        );
    }
    // A leftover received copy is harmless; never abort the restore over it.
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
    Ok(())
}

/// `btrfs subvolume list <path>` → the subvolume paths (last field of each
/// line). Failure (not a btrfs mount, no permission) yields an empty list —
/// the caller treats that as an empty baseline/successor, same as the
/// shell idiom's `2>/dev/null`.
fn subvol_list(target: &Path) -> Vec<String> {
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

/// `borg extract <repo>::<archive>` with cwd = target. borg extract has NO
/// `-C` (verified against borg 1.4.5 — it extracts into the cwd), so the
/// dry-run shows the `cd` shape and the runner sets `current_dir`.
/// Passphrase (Kyo 2026-12-15: env-only): BORG_PASSPHRASE / BORG_PASSCOMMAND
/// must already be in keel's environment — the child inherits them; keel
/// never prompts and never injects. Gated BEFORE the bar — a missing source
/// fails with a help message on the same stderr surface indicatif draws on.
pub(super) fn run_borg(step: &Step, mp: &MultiProgress) -> Result<()> {
    let repo = step.repo.as_deref().context("no repo for borg step")?;
    let archive = step.archive.as_deref().context("no archive for borg step")?;

    // The archive stores the FULL capture path, so strip = the snapshot
    // path's component count (`/.keel-rootfs` → 1, `/mnt/.keel-x` → 2;
    // field bug 2026-12-18) unpacks the contents directly into the target.
    // keel/2 (no kind) has an unknown archive shape → extract as-is and
    // warn (before the bar: stderr is the spinner's surface too).
    let strip = step.strip;
    if strip == 0 {
        eprintln!(
            "warning: '{}' has no kind (keel/2 manifest) — borg archive shape unknown, \
             extracting as-is; contents may land nested in the target",
            step.name
        );
    }

    // Env-only passphrase gate (Kyo 2026-12-15): missing BORG_PASSPHRASE /
    // BORG_PASSCOMMAND → help message, no spawn. The child inherits whatever
    // is set — keel never injects the value itself.
    crate::borg::require_restore_passphrase()?;

    let bar = mp.add(ProgressBar::new_spinner());
    bar.set_style(ProgressStyle::default_spinner().tick_chars(TICKS));
    bar.set_message(format!("extracting {} (borg)", step.name));

    let mut cmd = Command::new("borg");
    cmd.arg("extract").arg("--progress").arg(format!("{repo}::{archive}"));
    if strip > 0 {
        cmd.arg("--strip-components").arg(strip.to_string());
    }
    cmd.current_dir(&step.target)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (k, v) in crate::borg::restore_env_extras() {
        cmd.env(k, v);
    }
    let mut b = cmd.spawn().context("failed to spawn `borg extract`")?;
    // --progress + concurrent drain (Kyo 2026-12-18): borg writes progress
    // to stderr as \r-separated updates ("  42.3% Extracting: …", preceded by
    // a "Calculating total archive size…" phase). Reading the pipe only
    // AFTER wait() deadlocks once the 64 KiB pipe buffer fills (the dca19fa
    // class) — so a drain thread splits updates on \r/\n, feeds the latest
    // one to the spinner, and keeps a capped tail for the error message.
    let latest = Arc::new(std::sync::Mutex::new(String::new()));
    let tail = Arc::new(std::sync::Mutex::new(String::new()));
    let err_pipe = b.stderr.take();
    let latest_t = latest.clone();
    let tail_t = tail.clone();
    let drainer = std::thread::spawn(move || {
        let mut seg: Vec<u8> = Vec::new();
        if let Some(mut h) = err_pipe {
            let mut buf = [0u8; 4096];
            loop {
                match h.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for &byte in &buf[..n] {
                            if byte == b'\r' || byte == b'\n' {
                                borg_progress_note(
                                    &String::from_utf8_lossy(&seg),
                                    &latest_t,
                                    &tail_t,
                                );
                                seg.clear();
                            } else {
                                seg.push(byte);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        if !seg.is_empty() {
            borg_progress_note(&String::from_utf8_lossy(&seg), &latest_t, &tail_t);
        }
    });
    loop {
        if b.try_wait().ok().flatten().is_some() {
            break;
        }
        let l = latest.lock().unwrap().clone();
        if !l.is_empty() {
            bar.set_message(format!("extracting {} (borg) \u{00b7} {}", step.name, l));
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    let st = b.wait().context("waiting for borg extract")?;
    drainer.join().ok();
    let err = tail.lock().unwrap().clone();
    bar.finish_and_clear();
    if !st.success() {
        // borg exit 1 = EXIT_WARNING: the archive WAS extracted, but some
        // attributes the target filesystem cannot hold were skipped (field
        // bug 2026-12-18: the /boot archive carries the boot/efi
        // mountpoint's SELinux xattr; setting it on vfat fails ENOTSUP).
        // Data is on disk — warn loudly, keep going. >= 2 stays fatal.
        if st.code() == Some(1) {
            eprintln!(
                "warning: `borg extract {repo}::{archive}` finished with warnings (exit 1) — \
                 data extracted; attributes the target filesystem cannot hold were skipped{}",
                if err.trim().is_empty() { String::new() } else { format!(": {}", err.trim()) }
            );
            return Ok(());
        }
        bail!(
            "`borg extract {repo}::{archive}` failed ({}): {}",
            st.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    Ok(())
}

/// One borg progress update (\r/\n-delimited): record it as the latest
/// spinner text and append to a capped tail (last ~4 KiB, char-boundary
/// safe) used for failure messages — the progress spam itself must not
/// drown a real error line.
fn borg_progress_note(
    seg: &str,
    latest: &Arc<std::sync::Mutex<String>>,
    tail: &Arc<std::sync::Mutex<String>>,
) {
    let s = seg.trim();
    if s.is_empty() {
        return;
    }
    *latest.lock().unwrap() = s.to_string();
    let mut t = tail.lock().unwrap();
    t.push_str(s);
    t.push('\n');
    if t.len() > 8192 {
        let mut cut = t.len() - 4096;
        while cut < t.len() && !t.is_char_boundary(cut) {
            cut += 1;
        }
        *t = t[cut..].to_string();
    }
}

/// Squashfs restore = mount read-only via loop + `rsync` out — the native
/// twin of the generated RESTORE.sh's `keel_sq_mount_rsync` (helpers.rs),
/// which replaces unsquashfs everywhere (Kyo 2026-12-17). `--info=progress2`
/// prints `  <bytes>  <pct>%  <rate>` on stderr → the bar gets REAL byte
/// progress (unsquashfs only ever had a spinner). Non-root: the mount fails
/// (needs root/loop perms) → the unsquashfs `-no-xattrs` fallback runs
/// instead, same shape as the generated script.
pub(super) fn run_squashfs(step: &Step, root: bool, mp: &MultiProgress) -> Result<()> {
    let art = step.payload.as_deref().context("no payload for squashfs step")?;
    let bar = mp.add(ProgressBar::new_spinner());
    bar.set_style(ProgressStyle::default_spinner().tick_chars(TICKS));
    bar.set_message(format!("restoring {} (squashfs)", step.name));

    if root {
        // Manual mktemp (no tempfile dep): the mount dir lives under /mnt,
        // the convention every keel mount already follows.
        let mk = Command::new("mktemp")
            .args(["-d", "/mnt/keel-sq.XXXXXX"])
            .output()
            .context("failed to spawn mktemp")?;
        if !mk.status.success() {
            bail!(
                "could not create a mount point under /mnt — run as root, or check /mnt exists and is writable"
            );
        }
        let mnt = std::path::PathBuf::from(String::from_utf8_lossy(&mk.stdout).trim().to_string());
        let m = Command::new("mount")
            .args(["-t", "squashfs", "-o", "ro,loop"])
            .arg(art)
            .arg(&mnt)
            .stderr(Stdio::piped())
            .output()
            .context("failed to spawn mount")?;
        if m.status.success() {
            // Q③ (2026-12-18): track the mount — MountGuard's Drop tears it
            // down on ANY unwinding path (success, Err, panic), with a lazy
            // `-l` fallback if an engine child still holds it; the explicit
            // umount+remove_dir that used to live here only covered the
            // two return paths and leaked on panic/SIGINT (handler + next
            // run's sweep cover those — see crate::mounts).
            let guard = crate::mounts::MountGuard::new(mnt.clone(), true);
            let res = run_rsync_into(step, &mnt, &bar);
            drop(guard);
            bar.finish_and_clear();
            return res;
        }
        let _ = std::fs::remove_dir(&mnt);
        eprintln!(
            "  note: mount failed ({}); falling back to unsquashfs -no-xattrs",
            String::from_utf8_lossy(&m.stderr).trim()
        );
    }

    // Fallback (non-root, or the mount failed): unsquashfs without xattrs —
    // security.* labels need CAP_FSETID, and without the flag unsquashfs
    // extracts everything yet exits non-zero on the first SELinux xattr.
    let mut u = Command::new("unsquashfs")
        .args(["-no-xattrs", "-d"])
        .arg(&step.target)
        .arg(art)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn unsquashfs (mount fallback — is squashfs-tools installed?)")?;
    loop {
        if u.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    let st = u.wait().context("waiting for unsquashfs")?;
    let err = u.stderr.take().map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    bar.finish_and_clear();
    if !st.success() {
        bail!(
            "squashfs restore of {} failed ({}): {}",
            step.target.display(),
            st.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    Ok(())
}

/// `rsync -aHAX --numeric-ids --no-i-r --whole-file --info=progress2 <mnt>/ <target>/` with a
/// byte-counted bar fed from rsync's own progress lines. The mount point is
/// read-only, so the restore only ADDS files — no --delete. On failure the
/// pass repeats WITHOUT `-X` (xattr failure — e.g. a live env whose kernel
/// has no SELinux LSM: security.selinux → EOPNOTSUPP, Kyo field report
/// 2026-12-17 — must not abort the restore; the first pass copied the data,
/// the retry is quick and only drops labels).
fn run_rsync_into(step: &Step, mnt: &Path, bar: &ProgressBar) -> Result<()> {
    let finite = step.raw_total.filter(|t| *t > 0);
    bar.set_style(
        ProgressStyle::with_template(match finite {
            Some(_) => "{spinner} {msg}  |  {bytes} / {total}  ETA {eta}  →  {prefix}",
            None => "{spinner} {msg}  |  {bytes} copied  →  {prefix}",
        })
        .unwrap()
        .tick_chars(TICKS),
    );
    bar.set_message(format!("restoring {} (squashfs)", step.name));
    bar.set_prefix(step.target.display().to_string());
    if let Some(t) = finite {
        bar.set_length(t);
    }

    let src = format!("{}/", mnt.display());
    let dst = format!("{}/", step.target.display());
    // --whole-file: the source is a read-only mount and this is a local
    // copy — the delta algorithm has nothing to gain, so skip its checksum
    // negotiation and copy whole files (Kyo 2026-12-18).
    let full = ["-aHAX", "--numeric-ids", "--no-i-r", "--whole-file", "--info=progress2"];
    // --no-i-r builds the full file list before the first byte moves; that
    // pause can look like a hang (Kyo field report 2026-12-17) — say what
    // is happening while the bar shows no progress yet.
    bar.set_message(format!("building restore index for {} …", step.name));
    let (ok1, _err1) = rsync_pass(bar, &src, &dst, &full)?;
    bar.set_message(format!("restoring {} (squashfs)", step.name));
    if ok1 {
        return Ok(());
    }
    eprintln!(
        "  note: rsync failed — retrying WITHOUT extended attributes (filesystem may not support SELinux labels; first-boot relabel will fix the root)"
    );
    let nox = ["-aHA", "--numeric-ids", "--no-i-r", "--whole-file", "--info=progress2"];
    let (ok2, err2) = rsync_pass(bar, &src, &dst, &nox)?;
    if !ok2 {
        bail!("`rsync` from the mounted image failed: {err2}");
    }
    Ok(())
}

/// One rsync pass; drains the progress lines into the bar. Returns
/// (success, last error line seen on stderr).
fn rsync_pass(bar: &ProgressBar, src: &str, dst: &str, args: &[&str]) -> Result<(bool, String)> {
    // --no-i-r: build the full file list BEFORE copying, so the progress2
    // total is known up front and the percentage never goes backwards (Kyo
    // field report 2026-12-17: incremental recursion discovers files
    // mid-copy → % fluctuates/drops).
    let mut rs = Command::new("rsync")
        .args(args)
        .arg(src)
        .arg(dst)
        // `--info=progress2` writes the progress lines to stderr; keeping
        // stdout clean matches the rest of keel's runners.
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn rsync")?;
    let err_h = rs.stderr.take().expect("stderr piped");
    let mut reader = std::io::BufReader::new(err_h);
    let mut line = String::new();
    let mut last_err = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(n) = parse_rsync_progress(&line) {
                    bar.set_position(n);
                }
                if line.trim_end().ends_with(')') {
                    // the (xfr#…, to-chk=…) lines carry the only real errors
                    last_err = line.trim().to_string();
                }
            }
            Err(_) => break,
        }
    }
    let st = rs.wait().context("waiting for rsync")?;
    let err = if st.success() {
        String::new()
    } else if last_err.is_empty() {
        format!("exit {}", st.code().map(|c| c.to_string()).unwrap_or_default())
    } else {
        last_err
    };
    Ok((st.success(), err))
}

/// Parse rsync's `--info=progress2` line → the transferred-bytes field
/// (field 0). Real rsync 3.5.2 shapes: `3B`, `32,768B`, `8,388,608B` —
/// comma-grouped with a `B` suffix; larger sizes may carry K/M/G/T units.
/// Non-progress lines (error text, blank) carry no leading number+unit.
fn parse_rsync_progress(line: &str) -> Option<u64> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    let first = t.split_whitespace().next()?;
    let digits: String = first.chars().take_while(|c| c.is_ascii_digit() || *c == ',').collect();
    if digits.is_empty() {
        return None;
    }
    let rest = &first[digits.len()..];
    // optional unit suffix (B / KB / MB / GB / TB, i-variants tolerated)
    let mult: u64 = match rest.trim_end_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        "T" | "TB" | "TIB" => 1024u64.pow(4),
        _ => return None,
    };
    let n: u64 = digits.replace(',', "").parse().ok()?;
    n.checked_mul(mult)
}

/// `cp -a <dir>/. <target>/` — the dry-run's plain shape. As non-root, cp
/// may fail to preserve ownership of root-owned files (exit 1 with a
/// warning) even though the copy landed; the stderr goes into the error so
/// the user sees exactly what happened.
pub(super) fn run_plain(step: &Step, mp: &MultiProgress) -> Result<()> {
    let dir = step.payload.as_deref().context("no payload for plain step")?;
    let bar = mp.add(ProgressBar::new_spinner());
    bar.set_style(ProgressStyle::default_spinner().tick_chars(TICKS));
    bar.set_message(format!("restoring {} (plain)", step.name));

    let mut cp = Command::new("cp")
        .arg("-a")
        .arg(dir.join("."))
        .arg(&step.target)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn cp")?;
    loop {
        if cp.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    let st = cp.wait().context("waiting for cp")?;
    let err = cp.stderr.take().map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    bar.finish_and_clear();
    if !st.success() {
        bail!(
            "`cp -a` failed ({}): {}",
            st.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    Ok(())
}

/// Effective uid via `id -u` — keel already shells out to date/find/df for
/// detection, so this needs no libc dependency and works on Linux + BSD.
pub(super) fn current_uid() -> Option<u32> {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::{parse_rsync_progress, pick_received_subvol};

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
    fn rsync_progress_lines_parse() {
        // real rsync 3.5.2 --info=progress2 shapes (comma-grouped, B suffix)
        assert_eq!(parse_rsync_progress("            3B 100%       0B/s    0:00:00"), Some(3));
        assert_eq!(parse_rsync_progress("      32,768B   0%       0B/s    0:00:00"), Some(32768));
        assert_eq!(parse_rsync_progress("      8,388,608B 100%   1.67GB/s    0:00:00 (xfr#1, to-chk=0/1)"), Some(8388608));
        // unit-suffix tolerance (defensive; current rsync only emits B)
        assert_eq!(parse_rsync_progress("    123,456B  42%   1.20MB/s    0:00:03"), Some(123456));
        assert_eq!(parse_rsync_progress("          0B   0%       0B/s    0:00:00 (xfr#0, to-chk=1/4)"), Some(0));
        // non-progress lines carry no leading number+unit
        assert_eq!(parse_rsync_progress("rsync error: some files/attrs were not transferred"), None);
        assert_eq!(parse_rsync_progress(""), None);
        assert_eq!(parse_rsync_progress("   "), None);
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