//! The borg prune pipeline with live visibility (Kyo bug 2026-12-19: start
//! note, 20 s elapsed-heartbeat, streamed stderr notes, concurrent pipe
//! drain — pipe-after-wait deadlock rule). Split out of the monolithic
//! borg.rs (refactor phase 1, 2026-12-25).

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use super::passphrase::borg_env;
use crate::plan::{emit, EventArc, RunEvent};

/// Prune the shared repo to the configured retention. Run once per keel run,
/// after all archives are in (the repo is shared across hosts and sources).
///
/// Retention semantics (Kyo, 2026-12-14): a `0` disables that granularity's
/// rule (borg treats an explicit 0 like omitting it — verified empirically,
/// borg 1.4.5), and ALL THREE zero disables pruning entirely — `borg prune`
/// errors out when given no keep option at all, so keel must not invoke it.
/// Returns `Ok(false)` in that case: the repo is kept in full.
pub(crate) fn prune(
    repo: &Path,
    keep_daily: u32,
    keep_weekly: u32,
    keep_monthly: u32,
    passphrase: &str,
    ev: Option<&EventArc>,
) -> Result<bool> {
    let Some(args) = prune_args(repo, keep_daily, keep_weekly, keep_monthly) else {
        return Ok(false); // pruning disabled — repo kept in full
    };
    run_borg_prune(&args, passphrase, ev)?;
    Ok(true)
}

/// `borg prune` with live visibility (Kyo bug 2026-12-19: the synchronous
/// `cmd.output()` left the TUI pinned at 100% with ZERO messages for the
/// whole prune — 67 s on the 44 GB lab-pc repo). Three visibility layers:
/// a start Note from the caller, a 20 s elapsed-heartbeat while it runs
/// (borg offers no byte-level progress on the prune side — it is a
/// metadata/retention scan), and borg's own stderr streamed as Notes plus
/// the `--stats` summary at the end. Both pipes drain CONCURRENTLY
/// (pipe-after-wait deadlock rule); the stderr thread never stops draining
/// (a spam cap would fill the pipe and wedge borg).
fn run_borg_prune(args: &[String], passphrase: &str, ev: Option<&EventArc>) -> Result<()> {
    let mut full: Vec<String> = args.to_vec();
    full.insert(1, "--stats".into()); // after "prune", before the keep options
    crate::runlog::note(&format!("spawn: borg {}", full.join(" ")));

    let mut cmd = Command::new("borg");
    cmd.args(&full);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in borg_env(passphrase) {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| "failed to spawn `borg prune`")?;

    // 20 s heartbeat while the scan runs (only with an event sink).
    let stop = Arc::new(AtomicBool::new(false));
    let heartbeat = ev.map(|ev| {
        let stop = stop.clone();
        let ev = ev.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(20));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                emit(
                    &ev,
                    &RunEvent::Note(format!(
                        "borg prune still running… {}s elapsed (retention scan — borg has no byte progress on this side)",
                        start.elapsed().as_secs()
                    )),
                );
            }
        })
    });

    // stderr drains on its own thread (concurrent-drain rule); each line
    // becomes a Note (borg writes operational messages + errors there).
    let err_pipe = child.stderr.take();
    let ev2 = ev.cloned();
    let err_thread = std::thread::spawn(move || {
        let mut out: Vec<String> = Vec::new();
        let Some(pipe) = err_pipe else { return out };
        let mut r = BufReader::new(pipe);
        let mut emitted = 0usize;
        for line in r.by_ref().lines() {
            let Ok(l) = line else { break };
            if l.trim().is_empty() {
                continue;
            }
            if emitted < 40 {
                if let Some(ev) = &ev2 {
                    emit(ev, &RunEvent::Note(format!("borg prune: {l}"))); 
                }
                emitted += 1;
            }
            if out.len() < 200 {
                out.push(l);
            }
        }
        out
    });

    // stdout on this thread: the --stats retention summary.
    let mut stdout_text = String::new();
    if let Some(mut o) = child.stdout.take() {
        let _ = o.read_to_string(&mut stdout_text);
    }
    let status = child.wait().context("waiting for borg prune")?;
    stop.store(true, Ordering::Relaxed);
    if let Some(h) = heartbeat {
        let _ = h.join();
    }
    let err_lines = err_thread.join().unwrap_or_default();

    if !status.success() {
        let tail: Vec<String> = err_lines.iter().rev().take(3).cloned().collect();
        let tail: Vec<String> = tail.into_iter().rev().collect();
        let tail = if tail.is_empty() {
            "(no stderr)".to_string()
        } else {
            tail.join(" · ")
        };
        bail!(
            "`borg prune` failed ({}): {}",
            status.code().map(|c| c.to_string()).unwrap_or_default(),
            tail
        );
    }
    // borg's own retention summary as one bounded Note.
    if !stdout_text.trim().is_empty() {
        if let Some(ev) = ev {
            let summary: String = stdout_text.trim().chars().take(800).collect();
            emit(
                ev,
                &RunEvent::Note(format!(
                    "borg prune stats: {}",
                    summary.replace('\n', " · ")
                )),
            );
        }
    }
    Ok(())
}

/// The `borg prune` argv, or `None` when pruning is disabled (all keeps 0).
/// Zero-valued keeps are omitted from the argv — borg treats an explicit
/// `--keep-X=0` identically to omitting it (verified empirically, 1.4.5),
/// and a prune with no keep options at all is an ERROR, hence the None case.
///
/// `--keep-within=1d` is ALWAYS added (field bug df7f29:1): borg's period
/// rules (`prune_split`, helpers/misc.py, 1.4.5) keep at most ONE archive
/// per period — the newest of each day — plus a fallback keeping the oldest
/// archive overall when the count is below the target. With several keel
/// runs on the same day, a run's own end-of-run prune therefore deleted
/// every same-day archive except the first and the last (rootfs/extra_data
/// captures vanished this way). `prune_within` keeps ALL archives younger
/// than the window and those do NOT count towards the other keep totals
/// (borg help text), so 1d makes same-day archives immune to the run's own
/// prune while leaving the daily/weekly/monthly semantics untouched.
pub(crate) fn prune_args(
    repo: &Path,
    keep_daily: u32,
    keep_weekly: u32,
    keep_monthly: u32,
) -> Option<Vec<String>> {
    if keep_daily == 0 && keep_weekly == 0 && keep_monthly == 0 {
        return None;
    }
    let mut args: Vec<String> = vec!["prune".into()];
    if keep_daily > 0 {
        args.push(format!("--keep-daily={keep_daily}"));
    }
    if keep_weekly > 0 {
        args.push(format!("--keep-weekly={keep_weekly}"));
    }
    if keep_monthly > 0 {
        args.push(format!("--keep-monthly={keep_monthly}"));
    }
    // Same-day safety net — see df7f29:1 above. Not user-configurable on
    // purpose: it can only ever keep MORE than the retention rules ask for.
    args.push("--keep-within=1d".into());
    args.push(repo.to_string_lossy().to_string());
    Some(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Retention semantics (Kyo, 2026-12-14): a 0 disables that
    /// granularity's rule (omitted from the argv — borg treats an explicit
    /// 0 identically, verified empirically on 1.4.5); ALL THREE zero disable
    /// pruning entirely (None — keel must not invoke `borg prune`, which
    /// errors out when given no keep option at all).
    #[test]
    fn prune_args_zero_semantics() {
        let repo = std::path::Path::new("/repo");
        // All zero → pruning disabled.
        assert!(prune_args(repo, 0, 0, 0).is_none());
        // Zero keeps are omitted; nonzero ones present.
        let a = prune_args(repo, 7, 0, 2).unwrap();
        assert_eq!(a[0], "prune");
        assert!(a.contains(&"--keep-daily=7".to_string()));
        assert!(a.contains(&"--keep-monthly=2".to_string()));
        assert!(
            !a.iter().any(|x| x.contains("weekly")),
            "zero keeps must be omitted, got {a:?}"
        );
        // df7f29:1: the same-day safety flag is present even with partial keeps.
        assert!(
            a.contains(&"--keep-within=1d".to_string()),
            "keep-within must always be set, got {a:?}"
        );
        assert_eq!(*a.last().unwrap(), "/repo");
        // All set → all three flags.
        let b = prune_args(repo, 1, 2, 3).unwrap();
        assert!(b.contains(&"--keep-daily=1".to_string()));
        assert!(b.contains(&"--keep-weekly=2".to_string()));
        assert!(b.contains(&"--keep-monthly=3".to_string()));
        assert!(b.contains(&"--keep-within=1d".to_string()));
        // The repo path must remain the LAST argument.
        assert_eq!(*b.last().unwrap(), "/repo");
    }

}
