//! The borg runner ([`run_borg`]) + borg_progress_note — the borg note
//! stays with borg. Split out of the monolithic runners.rs (refactor
//! phase 1, 2026-12-25).

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use super::progress::{LineProgress, TICKS};
use super::{Step, StepEvents};

/// twin: restore/helpers.rs `keel_borg_find_repo` + `keel_borg_place`
/// (BORG_HELPER) — env-only passphrase posture; repo discovery differs
/// (TWIN.md lag L3).
///
/// `borg extract <repo>::<archive>` with cwd = target. borg extract has NO
/// `-C` (verified against borg 1.4.5 — it extracts into the cwd), so the
/// dry-run shows the `cd` shape and the runner sets `current_dir`.
/// Passphrase (Kyo 2026-12-15: env-only): BORG_PASSPHRASE / BORG_PASSCOMMAND
/// must already be in keel's environment — the child inherits them; keel
/// never prompts and never injects. Gated BEFORE the bar — a missing source
/// fails with a help message on the same stderr surface indicatif draws on.
pub(crate) fn run_borg(step: &Step, mp: &MultiProgress, ev: Option<&StepEvents>) -> Result<u64> {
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
    {
        // Kyo 2026-12-23: every command that runs gets a log line.
        let mut argv: Vec<String> = vec![
            "borg".to_string(),
            "extract".to_string(),
            "--progress".to_string(),
            format!("{repo}::{archive}"),
        ];
        if strip > 0 {
            argv.push("--strip-components".to_string());
            argv.push(strip.to_string());
        }
        let refs: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
        crate::runlog::cmd(&refs);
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
    // Piped stdout (TUI child) draws no spinner — LineProgress relays
    // borg's own progress lines as throttled text (b1), or Notes when the
    // event emitter is attached (incr. 2 — borg has no byte counter).
    let mut lp = LineProgress::text(&step.name, "borg");
    if let Some(e) = ev {
        lp = lp.with_events(e);
    }
    loop {
        if b.try_wait().ok().flatten().is_some() {
            break;
        }
        let l = latest.lock().unwrap().clone();
        if !l.is_empty() {
            bar.set_message(format!("extracting {} (borg) \u{00b7} {}", step.name, l));
        }
        lp.tick_text(&l);
        std::thread::sleep(Duration::from_millis(120));
    }
    let st = b.wait().context("waiting for borg extract")?;
    drainer.join().ok();
    let err = tail.lock().unwrap().clone();
    bar.finish_and_clear();
    lp.finish(None);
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
            return Ok(0);
        }
        bail!(
            "`borg extract {repo}::{archive}` failed ({}): {}",
            st.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    Ok(0)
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
