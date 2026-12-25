//! Engine runners: the actual `std::process::Command` pipelines per engine,
//! with the spinner/bar idiom `keel run` uses. Shapes mirror the generator
//! (gen/content.rs) and the dry-run renderer — see `mod.rs` for the module
//! overview.

//! REFACTOR phase 1 (2026-12-25): the monolithic runners.rs moved into
//! submodules — [`progress`] (piped-progress machinery), [`receive`] (btrfs
//! receive + subvol detection), [`rsync`] (rsync transport), [`borg`] (borg
//! runner + note). The plain Step runners (tar/squashfs/plain) and
//! current_uid stay here. Pure code movement — behavior unchanged.

mod borg;
mod progress;
mod receive;
mod rsync;

// Re-exports keep the pre-split `runners::X` paths working for the
// prepared.rs consumers (rustc flags unused glob re-exports; these are
// the only cross-module names prepared.rs imports from submodules).
pub(crate) use borg::run_borg;
pub(crate) use receive::run_btrfs;

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use super::{Step, StepEvents};
use crate::engine::proc::stderr_text;

use progress::{LineProgress, TICKS};
use rsync::run_rsync_into;

/// twin: gen/content.rs `bash_mount_os` (tar leg) — OS root tar extraction
/// (restore/TWIN.md, pairs row "d OS content").
///
/// `zstd -dc <art> | tar -x -C <target> --numeric-owner --xattrs --xattrs-include='*' [--same-owner]`.
/// Kyo 2026-12-19 (total-bar fix): the progress counter sits on the
/// DECODER INPUT side — an input pump reads the stream file and feeds
/// zstd's stdin, counting the bytes that flow into the decoder ("the data
/// read is our progress indication itself"); the total is the stream
/// file's size (same unit). The output pump (zstd → tar) forwards without
/// counting. Both children's stderr is kept for the error message.
pub(super) fn run_tar(step: &Step, root: bool, mp: &MultiProgress, ev: Option<&StepEvents>) -> Result<u64> {
    let art = step.payload.as_deref().context("no payload for tar step")?;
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
    bar.set_message(format!("restoring {} (tar)", step.name));
    bar.set_prefix(step.target.display().to_string());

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
    {
        let mut argv: Vec<&str> = vec!["tar"];
        argv.extend(targs.iter().map(|s| s.as_str()));
        crate::runlog::cmd(&argv);
    }
    let mut tar = Command::new("tar")
        .args(&targs)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn tar")?;

    let mut z_in = zstd.stdin.take().expect("stdin piped");
    let mut z_out = zstd.stdout.take().expect("stdout piped");
    let mut t_in = tar.stdin.take().expect("stdin piped");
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

    // OUTPUT pump: zstd stdout → tar stdin (forwards; no counting — the
    // input side is the progress unit now).
    let pump_out = std::thread::spawn(move || {
        let mut buf = [0u8; 1 << 16];
        loop {
            match z_out.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if t_in.write_all(&buf[..n]).is_err() {
                        break; // tar died
                    }
                }
                Err(_) => break,
            }
        }
        // t_in dropped here → tar sees EOF.
    });

    // Progress: poll until the decompressor finishes. Piped stdout (TUI
    // child) draws no bar — LineProgress emits throttled text lines (b1),
    // or JSON Progress events when the event emitter is attached (incr. 2).
    let mut lp = LineProgress::bytes(&step.name, "tar", finite);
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

    let t_err_h = tar.stderr.take();
    let t_status = tar.wait().context("waiting for tar")?;
    let t_err = t_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    let in_res = pump_in.join();
    let out_res = pump_out.join();
    let z_err_h = zstd.stderr.take();
    let z_status = zstd.wait().context("waiting for zstd")?;
    let z_err = z_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();

    bar.set_position(raw.load(Ordering::Relaxed));
    bar.finish_and_clear();

    if in_res.is_err() || out_res.is_err() {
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
    Ok(raw.load(Ordering::Relaxed))
}

/// twin: restore/helpers.rs `keel_sq_mount_rsync` (MOUNT_RSYNC_HELPER) —
/// restore/TWIN.md, pair "d · squashfs".
///
/// Squashfs restore = mount read-only via loop + `rsync` out — the native
/// twin of the generated RESTORE.sh's `keel_sq_mount_rsync` (helpers.rs),
/// which replaces unsquashfs everywhere (Kyo 2026-12-17). `--info=progress2`
/// prints `  <bytes>  <pct>%  <rate>` on stderr → the bar gets REAL byte
/// progress (unsquashfs only ever had a spinner). Non-root: the mount fails
/// (needs root/loop perms) → the unsquashfs `-no-xattrs` fallback runs
/// instead, same shape as the generated script.
pub(super) fn run_squashfs(step: &Step, root: bool, mp: &MultiProgress, ev: Option<&StepEvents>) -> Result<u64> {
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
        // Kyo 2026-12-23: every command that runs gets a log line.
        crate::runlog::cmd(&[
            "mount",
            "-t",
            "squashfs",
            "-o",
            "ro,loop",
            &art.display().to_string(),
            &mnt.display().to_string(),
        ]);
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
            let res = run_rsync_into(step, &mnt, &bar, ev);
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
    // Kyo 2026-12-23: every command that runs gets a log line.
    crate::runlog::cmd(&[
        "unsquashfs",
        "-no-xattrs",
        "-d",
        &step.target.display().to_string(),
        &art.display().to_string(),
    ]);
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
    Ok(0)
}

/// `cp -a <dir>/. <target>/` — the dry-run's plain shape. As non-root, cp
/// may fail to preserve ownership of root-owned files (exit 1 with a
/// warning) even though the copy landed; the stderr goes into the error so
/// the user sees exactly what happened.
// `_ev`: cp reports no progress — the events mode gets SourceStart/Ok/Done
// around it (count-up, no total); nothing to emit mid-copy.
pub(super) fn run_plain(step: &Step, mp: &MultiProgress, _ev: Option<&StepEvents>) -> Result<u64> {
    let dir = step.payload.as_deref().context("no payload for plain step")?;
    let bar = mp.add(ProgressBar::new_spinner());
    bar.set_style(ProgressStyle::default_spinner().tick_chars(TICKS));
    bar.set_message(format!("restoring {} (plain)", step.name));

    // Kyo 2026-12-23: every command that runs gets a log line.
    crate::runlog::cmd(&[
        "cp",
        "-a",
        &dir.join(".").display().to_string(),
        &step.target.display().to_string(),
    ]);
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
    Ok(0)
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
