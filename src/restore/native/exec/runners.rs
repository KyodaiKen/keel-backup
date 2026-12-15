//! Engine runners: the actual `std::process::Command` pipelines per engine,
//! with the spinner/bar idiom `keel run` uses. Shapes mirror the generator
//! (gen/content.rs) and the dry-run renderer — see `mod.rs` for the module
//! overview.

use std::io::{Read, Write};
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

/// `zstd -dc <art> | tar -x -C <target> --numeric-owner [--same-owner]`.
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
    ];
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

/// `unsquashfs -d <target> <art>` — spinner, no byte signal (the tool
/// writes files directly; its own progress goes to stdout, discarded).
/// Non-root gets `-no-xattrs`: security.* labels need CAP_FSETID, and
/// without the flag unsquashfs extracts everything yet exits non-zero on
/// the first SELinux xattr — a "failure" that isn't one (the tool's own
/// suggested workaround). Root keeps full fidelity.
pub(super) fn run_squashfs(step: &Step, root: bool, mp: &MultiProgress) -> Result<()> {
    let art = step.payload.as_deref().context("no payload for squashfs step")?;
    let bar = mp.add(ProgressBar::new_spinner());
    bar.set_style(ProgressStyle::default_spinner().tick_chars(TICKS));
    bar.set_message(format!("restoring {} (squashfs)", step.name));

    let mut c = Command::new("unsquashfs");
    if !root {
        c.arg("-no-xattrs");
    }
    let mut u = c
        .arg("-d")
        .arg(&step.target)
        .arg(art)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn unsquashfs")?;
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
            "`unsquashfs -d {}` failed ({}): {}",
            step.target.display(),
            st.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    Ok(())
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