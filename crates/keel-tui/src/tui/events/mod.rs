//! Event handling: key dispatch (`apply_event`), spawning the run
//! (with sudo elevation, #11), end-of-run finalization, and parsing
//! the child's JSON event protocol.
//!
//! The restore child (P8 8e.2 — spawn, output pump, finalization,
//! interrupt) lives in [`restore`], split out of this file ahead of the
//! P9 progress work (soft file-size limit).

mod restore;
// The restore entry points keep their `events::` import path (run.rs).
pub(crate) use restore::{interrupt_restore, start_restore};

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use anyhow::{anyhow, Context, Result};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use keel_core::plan::{self, EventArc, RunEvent};
use keel_core::runlog;
use crate::tui::dialogs::{self, DialogChoice, DialogState};
use crate::tui::state::State;

pub(crate) fn apply_event(st: &mut State, e: &RunEvent) {
    match e {
        RunEvent::Note(s) => st
            .events
            .push(Line::styled(format!("   · {s}"), Style::default().fg(Color::DarkGray))),
        RunEvent::Destination(s) => st
            .events
            .push(Line::styled(format!("   > {s}"), Style::default().fg(Color::Cyan))),
        RunEvent::DayDir(s) => st
            .events
            .push(Line::styled(
                format!("   > day dir: {s}"),
                Style::default().fg(Color::Cyan),
            )),
        RunEvent::Sizing { done, total } => {
            // Upfront sizing pass (Bug#1): every source is size-estimated
            // before the first capture. Log line per source so the walk is
            // visible (it can take a while on big trees) — the RUN TOTAL
            // denominator fills in as the SourceTotals land.
            st.events.push(Line::styled(
                format!("   · sizing source {done}/{total}…"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        RunEvent::SourceStart { idx, label, engine, out_rel } => {
            // Multi-stream sources share one bar: don't reset the cumulative
            // bytes when the next stream starts; the start instant spans all
            // streams of the source (ETA rate base).
            st.bars.entry(*idx).or_insert((0, 0));
            st.starts.entry(*idx).or_insert_with(Instant::now);
            st.events.push(Line::styled(
                format!("   > {label}  ->  {out_rel}   [{engine}]"),
                Style::default().fg(Color::Yellow),
            ));
        }
        RunEvent::SourceTotal { idx, total } => {
            if let Some(t) = total {
                st.totals.insert(*idx, *t);
                // The run-total denominator grows as each source's preflight
                // lands — honest: the bar weights what has been planned so
                // far, and self-corrects when the next estimate arrives.
                st.run_total = st.run_total.saturating_add(*t);
            }
        }
        RunEvent::Progress { idx, raw, written } => {
            if let Some(v) = st.bars.get_mut(idx) {
                *v = (*raw, *written);
            }
            st.live.insert(*idx);
        }
        // Per-stream completion line; the live bar stays until SourceDone
        // (multi-subvolume sources emit this once per stream).
        RunEvent::SourceOk { engine, note, .. } => {
            st.events.push(Line::styled(
                format!("   done [{engine}]: {note}"),
                Style::default().fg(Color::Green),
            ));
        }
        RunEvent::SourceFail { idx, err } => {
            st.bars.remove(idx);
            st.totals.remove(idx);
            st.starts.remove(idx);
            st.live.remove(idx);
            st.events.push(Line::styled(format!("   failed: {err}"), Style::default().fg(Color::Red)));
        }
        RunEvent::SourceDone { idx, raw, .. } => {
            // Kyo 2026-12-19 (total-bar fix): only sources that were
            // WEIGHTED into the denominator (a finite SourceTotal) count
            // their bytes toward the run-total numerator — a count-up
            // source (borg/plain/kind) has no denominator share, so
            // adding its bytes would overshoot the bar. Check BEFORE the
            // totals entry is removed below.
            let weighted = st.totals.contains_key(idx);
            st.bars.remove(idx);
            st.totals.remove(idx);
            st.starts.remove(idx);
            st.live.remove(idx);
            // Actual bytes moved → run-total bar numerator (keel #9).
            if weighted {
                st.run_done_raw = st.run_done_raw.saturating_add(*raw);
            }
        }
        RunEvent::Manifest(s) => st
            .events
            .push(Line::styled(format!("   > manifest: {s}"), Style::default().fg(Color::Cyan))),
        RunEvent::Retained(s) => st
            .events
            .push(Line::styled(format!("   > {s}"), Style::default().fg(Color::Cyan))),
        RunEvent::Done => {
            st.events
                .push(Line::styled("   run complete", Style::default().fg(Color::Green)));
            st.run_done = Some(true);
        }
    }
}

/// Field-test bug 250454e:2 — a new run must start from a CLEAN backup
/// tab. The old code only reset the run-total accounting, so the previous
/// run's log lines stayed stacked above the new run's, and leftover
/// bars/totals/starts from an aborted run haunted the new one (a killed
/// btrfs stream's bar survived into the next run). Also re-arms
/// follow-bottom scrolling: the log tracks the newest line unless the
/// user scrolls up mid-run (the scroll keys re-arm/un-arm it).
pub(crate) fn reset_run_view(st: &mut State) {
    st.events.clear();
    st.bars.clear();
    st.totals.clear();
    st.starts.clear();
    st.live.clear();
    st.run_done = None;
    st.log_scroll = usize::MAX; // follow the bottom
}

pub(crate) fn spawn_run(shared: Arc<Mutex<State>>) -> Result<()> {
    // RunLock on the UI thread BEFORE spawning (Bug 20a7115:3 follow-up):
    // the in-process path used to bypass the lock entirely — only the CLI's
    // `cmd_run` acquired it — so a TUI run could collide with a concurrent
    // CLI run (the startup sweep would then delete the OTHER run's
    // snapshots). Fail fast with a red log line instead of starting; the
    // lock moves into the run thread and releases on Drop when it ends.
    let lock = match keel_core::engine::cleanup::RunLock::acquire() {
        Ok(l) => l,
        Err(e) => {
            let mut st = shared.lock().expect("state lock");
            st.events.push(Line::styled(
                format!("   run not started — {e:#}"),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
            st.msg = "run not started — see log".into();
            return Ok(());
        }
    };
    let (pp, mut prof) = {
        let st = shared.lock().expect("state lock");
        st.profile.clone().ok_or_else(|| anyhow!("no profile loaded — see the plan tab"))? 
    };
    let mut p = {
        let st = shared.lock().expect("state lock");
        st.plan.clone().ok_or_else(|| anyhow!("no plan (source check failed) — see the plan tab"))?
    };
    // Persistent run log (Kyo, 2026-12-17): this is the already-root,
    // IN-PROCESS run path — it never goes through `cmd_run`, so it used to
    // write NO log at all (`sudo keel` + Enter → nothing in /var/log/keel).
    // Open the log here and wrap the TUI's event sink so every event is
    // persisted, exactly like the CLI path.
    let runlog = runlog::begin(Some(pp.as_path()), false, false, "keel-backup-run.log");
    let s2 = shared.clone();
    let ev: EventArc = Arc::new(Mutex::new(move |e: &RunEvent| {
        if let Ok(mut st) = s2.lock() {
            apply_event(&mut st, e);
        }
    }));
    let ev = runlog::wrap(ev, runlog.clone());
    let s3 = shared.clone();
    std::thread::spawn(move || {
        // Held until the run thread ends — Drop releases the lock then.
        let _lock = lock;
        // #7a (2026-12-13): this Err used to be dropped (`let _ =`), so a
        // run failing before the first event (e.g. the root check) ended
        // with "run finished with errors — see log" over an EMPTY log.
        // Capture it; finish_run renders the full context chain.
        let result = plan::run(&mut p, &mut prof, &ev, false);
        if let Err(e) = &result {
            if let Ok(mut l) = runlog.lock() {
                l.note(&format!("RUN FAILED: {e:#}"));
            }
        }
        if let Ok(mut st) = s3.lock() {
            finish_run(&mut st, &result);
        }
    });
    {
        let mut st = shared.lock().expect("state lock");
        st.running = true;
        st.log_restore = false; // backup run — the log panel titles itself so
        st.confirm_start = false;
        st.msg = "run started — streaming…".into();
        // Fresh run-total accounting (keel #9): a re-run must not inherit
        // the previous run's totals/done bytes. Plus the full view reset
        // (250454e:2): log cleared, follow-bottom re-armed.
        st.run_total = 0;
        st.run_done_raw = 0;
        st.run_start = Some(Instant::now());
        reset_run_view(&mut st);
    }
    Ok(())
}

/// End-of-run finalization: #7a (2026-12-13) — surface `plan::run`'s error
/// in the log instead of dropping it. Two failure shapes:
///
/// * **Err before the first event** (root check, destination mount/write
///   failure): the log used to stay EMPTY while the status line claimed
///   "see log". Now the full anyhow context chain lands in the log, red.
/// * **Err after `Done`** (`plan::run` emits Done BEFORE it bails on
///   failed sources): Done set run_done=true, so the status bar said DONE
///   and the message ✔. An Err now overrides that — the run ended WITH
///   failures, and the log gets a red summary line explaining why.
///
/// Kyo df2315e#B3: a failed run ALSO opens the generic dialog with the
/// full error chain and real buttons (OK / Main menu) — a failure used
/// to leave the UI button-less with only a status line.
pub(crate) fn finish_run(st: &mut State, result: &anyhow::Result<()>) {
    st.running = false;
    st.run_pid = None;
    if let Err(e) = result {
        st.events.push(Line::styled(
            format!("   run failed: {e:#}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
        st.run_done = Some(false);
        // Kyo df2315e#B3: the failure dialog — one body line per anyhow
        // chain element (the red log line keeps the joined one-liner).
        let mut body: Vec<String> = vec!["The run ended with errors:".into()];
        for (i, ctx) in e.chain().enumerate() {
            body.push(if i == 0 {
                format!("   error: {ctx}")
            } else {
                format!("   caused by: {ctx}")
            });
        }
        body.push(String::new());
        body.push("The full chain is also in the run log.".into());
        dialogs::open(
            st,
            DialogState {
                title: "Run failed".into(),
                body,
                choices: vec![
                    DialogChoice { label: "OK".into(), cmd: "close".into() },
                    DialogChoice { label: "Main menu".into(), cmd: "menu".into() },
                ],
                sel: 0,
            },
        );
    }
    if st.run_done.is_none() {
        // Defensive: Ok without a Done event (early return paths).
        st.run_done = Some(result.is_ok());
    }
    st.msg = if st.run_done == Some(true) {
        "run finished — see log".into()
    } else {
        "run finished with errors — see log".into()
    };
}

/// #11: red failure note into the log (elevation problems). The TUI redraws
/// after run_app re-enters the loop, so the note is visible on the backup tab.
pub(crate) fn fail_log(shared: &Arc<Mutex<State>>, text: &str) {
    if let Ok(mut st) = shared.lock() {
        st.events.push(Line::styled(
            format!("   {text}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
        st.msg = "elevation failed — see log".into();
    }
}

/// #11: authenticate with `sudo -v` while the terminal is free (run_app has
/// already left raw mode / the alt screen, so the password prompt is clean).
/// Returns true when credentials are cached and the elevated run may start.
pub(crate) fn elevate_auth(shared: &Arc<Mutex<State>>) -> bool {
    match Command::new("sudo").arg("-v").status() {
        Ok(s) if s.success() => true,
        Ok(s) => {
            fail_log(shared, &format!("elevation failed: sudo exited with {s} — no run started"));
            false
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fail_log(shared, "elevation failed: sudo not found — run manually: sudo keel run");
            false
        }
        Err(e) => {
            fail_log(shared, &format!("elevation failed: {e} — no run started"));
            false
        }
    }
}

/// One JSON line → RunEvent (the elevated-run child protocol, #11). Split
/// out for tests; the parser thread feeds it line by line.
pub(crate) fn parse_run_event(line: &str) -> Result<RunEvent> {
    serde_json::from_str(line).context("parsing a RunEvent JSON line")
}

/// #11: start the run as a privileged child (`sudo keel run --json-events`)
/// and pump its JSON event stream through the SAME `apply_event` path an
/// in-process run uses. The TUI itself stays unprivileged — profile saves
/// and UI state keep the user's ownership; only the backup work is root.
///
/// Called from run_loop right after `sudo -v` succeeded (run_app re-entered
/// the loop with `pending_elevated`). The child re-reads the profile from
/// disk, so callers must have guarded against unsaved edits.
pub(crate) fn spawn_elevated_run(shared: Arc<Mutex<State>>) -> Result<()> {
    let exe = std::env::current_exe().context("locating own binary")?;
    let mut cmd = Command::new("sudo");
    cmd.arg("--").arg(&exe);
    // The elevated child re-reads the profile from disk, so it must be told
    // WHICH profile — the active one (possibly a named profile the user
    // switched to), not whatever the default lookup happens to find.
    {
        let st = shared.lock().expect("state lock");
        if let Some(p) = &st.active_ref {
            cmd.args(["--profile", p]);
        }
    }
    cmd.args(["run", "--json-events"]);
    // Auth already happened via `sudo -v`; never prompt mid-run (a prompt
    // in raw mode would be garbled). stdin closed = fail fast instead.
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .context("spawning elevated run (sudo keel run --json-events)")?;

    let stdout = child.stdout.take().context("elevated run: stdout pipe")?;
    let stderr = child.stderr.take().context("elevated run: stderr pipe")?;

    // Mark running BEFORE the pump threads exist — a fast child could
    // otherwise finish (finalizer sets running=false) before this function
    // returns and re-sets it, leaving the UI stuck on RUNNING….
    {
        let mut st = shared.lock().expect("state lock");
        st.running = true;
        st.log_restore = false; // backup run — the log panel titles itself so
        // #13: remember the child so the confirmed-abort path can SIGINT it
        // (its handler deletes in-flight snapshots before exiting 130).
        st.run_pid = Some(child.id());
        st.confirm_start = false;
        st.msg = "elevated run started — streaming…".into();
        // Same clean-slate reset as the in-process path (250454e:2).
        st.run_total = 0;
        st.run_done_raw = 0;
        st.run_start = Some(Instant::now());
        reset_run_view(&mut st);
    }

    // stderr collector: the child's diagnostics (sudo/keel errors) surface
    // in the log if the run fails.
    let err_join = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s
    });

    // stdout parser: one JSON RunEvent per line → apply_event. A non-JSON
    // line means a protocol violation — fail loudly (#7a spirit); the
    // finalizer kills the child.
    let s2 = shared.clone();
    let parse_join = std::thread::spawn(move || -> anyhow::Result<()> {
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let e = parse_run_event(&line)
                .with_context(|| format!("elevated run emitted a non-JSON line: {line}"))?;
            if let Ok(mut st) = s2.lock() {
                apply_event(&mut st, &e);
            }
        }
        Ok(())
    });

    let s3 = shared.clone();
    std::thread::spawn(move || {
        let parse = parse_join
            .join()
            .unwrap_or_else(|e| Err(anyhow!("event parser thread died: {e:?}")));
        let stderr_text = err_join.join().unwrap_or_default();
        let result: anyhow::Result<()> = match parse {
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
            Ok(()) => match child.wait() {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => {
                    // #13: 130 = the child's SIGINT handler fired (snapshots
                    // already deleted by it) — say so instead of a bare code.
                    let mut m = if s.code() == Some(130) {
                        "run interrupted by user — in-flight snapshots deleted".to_string()
                    } else {
                        format!("elevated run exited with {s}")
                    };
                    if !stderr_text.trim().is_empty() {
                        m.push_str(&format!(" — {}", stderr_text.trim()));
                    }
                    Err(anyhow!(m))
                }
                Err(e) => Err(anyhow!("waiting for the elevated run: {e}")),
            },
        };
        if let Ok(mut st) = s3.lock() {
            finish_run(&mut st, &result);
        }
    });

    Ok(())
}

/// #13: abort a running backup for real — SIGINT the elevated child
/// (`sudo -- keel run --json-events`). sudo forwards SIGINT to keel; keel's
/// SIGINT handler (engine::cleanup) deletes in-flight `.keel-*` snapshots
/// then exits 130, and the finalizer reports the interruption in the log.
///
/// NO group kill here (unlike [`interrupt_restore`]): the run child shares
/// the TUI's process group (spawned without `process_group(0)`), so
/// `kill(-pid)` would signal the TUI itself.
///
/// Watchdog: 6 s for SIGINT to land — the handler now kills the tracked
/// engine children and retries snapshot deletes (up to 3×400 ms each),
/// which can take a moment; a still-running child (e.g. an older keel
/// binary without the handler) gets SIGKILL.
pub(crate) fn interrupt_run(shared: &Arc<Mutex<State>>) {
    let pid = {
        let st = shared.lock().expect("state lock");
        st.run_pid
    };
    let Some(pid) = pid else { return };
    #[cfg(unix)]
    {
        // SAFETY: same pid-reuse trade-off as interrupt_restore — the pid was
        // our child a moment ago; signalling a dead pid returns ESRCH (ignored).
        unsafe {
            kill(pid as i32, SIGINT);
        }
        let s = shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(6));
            let still = s.lock().map(|st| st.running).unwrap_or(false);
            if still {
                // SAFETY: as above.
                unsafe {
                    kill(pid as i32, SIGKILL);
                }
            }
        });
    }
    if let Ok(mut st) = shared.lock() {
        st.msg = "aborting the run… (SIGINT to the child; its handler cleans up snapshots)".into();
    }
}

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}
#[cfg(unix)]
const SIGINT: i32 = 2;
#[cfg(unix)]
const SIGKILL: i32 = 9;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::State;

    // ---- #7a: run errors are surfaced, never dropped -----------------------

    /// Concatenate a rendered Line's text (for asserting on log content).
    fn line_text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// #11: the elevated-run child protocol — every RunEvent variant must
    /// survive a JSON round trip (the TUI parses the child's stdout).
    #[test]
    fn run_event_json_roundtrips_every_variant() {
        let all = vec![
            RunEvent::Note("hello".into()),
            RunEvent::Destination("/dev/sdX1 → /mnt/backup".into()),
            RunEvent::DayDir("/backups/2026-12-13".into()),
            // Bug#1: the upfront sizing pass event must survive the JSON
            // protocol (the elevated child's stdout is the TUI's only view).
            RunEvent::Sizing { done: 1, total: 3 },
            RunEvent::SourceStart {
                idx: 0,
                label: "rootfs".into(),
                engine: "btrfs-send".into(),
                out_rel: "rootfs.send".into(),
            },
            RunEvent::SourceTotal { idx: 0, total: Some(123) },
            RunEvent::SourceTotal { idx: 1, total: None },
            RunEvent::Progress { idx: 0, raw: 10, written: 5 },
            RunEvent::SourceOk { idx: 0, engine: "btrfs-send".into(), note: "stream done".into() },
            RunEvent::SourceFail { idx: 1, err: "boom".into() },
            // keel #9: SourceDone carries the actual bytes moved — the
            // round trip must preserve them (the elevated child's stdout is
            // the TUI's only view of the run).
            RunEvent::SourceDone { idx: 0, raw: 1234, written: 567 },
            RunEvent::Manifest("manifest.yaml".into()),
            RunEvent::Retained("kept 7 days".into()),
            RunEvent::Done,
        ];
        for e in &all {
            let s = serde_json::to_string(e).unwrap();
            let back: RunEvent = serde_json::from_str(&s).unwrap();
            assert_eq!(&back, e, "round trip failed for {s}");
        }
    }

    #[test]
    fn parse_run_event_accepts_protocol_lines_and_rejects_garbage() {
        assert!(parse_run_event("{\"Note\":\"x\"}").is_ok());
        assert!(parse_run_event("\"Done\"").is_ok()); // unit-variant form
        assert!(parse_run_event(
            "{\"Progress\":{\"idx\":0,\"raw\":5,\"written\":2}}"
        )
        .is_ok());
        assert!(parse_run_event("not json").is_err());
        assert!(parse_run_event("").is_err());
        assert!(parse_run_event("{\"Nope\":1}").is_err()); // unknown variant
    }

    /// 250454e:2 — a new run starts from a clean backup tab: log cleared,
    /// bars/totals/starts/live emptied, follow-bottom re-armed.
    #[test]
    fn reset_run_view_clears_everything_and_arms_follow() {
        let mut st = State::new(None);
        st.events.push(Line::from("old run line"));
        st.bars.insert(0, (100, 50));
        st.totals.insert(0, 200);
        st.starts.insert(0, Instant::now());
        st.live.insert(0);
        st.run_done = Some(true);
        st.log_scroll = 7; // user had scrolled up

        reset_run_view(&mut st);

        assert!(st.events.is_empty(), "the old run's log must not survive");
        assert!(st.bars.is_empty() && st.totals.is_empty() && st.starts.is_empty());
        assert!(st.live.is_empty());
        assert_eq!(st.run_done, None, "a new run is not done yet");
        assert_eq!(st.log_scroll, usize::MAX, "follow-bottom must be re-armed");
    }

    #[test]
    fn finish_run_err_before_first_event_lands_in_the_log() {
        let mut st = State::new(None);
        assert!(st.events.is_empty());
        let err: anyhow::Result<()> =
            Err(anyhow!("keel needs root").context("destination mount failed"));

        finish_run(&mut st, &err);

        assert!(!st.events.is_empty(), "the Err must not vanish — log must not stay empty");
        let last = st.events.last().unwrap();
        let text = line_text(last);
        assert!(text.contains("run failed"), "got: {text}");
        // Full anyhow context chain, not just the outer message.
        assert!(text.contains("destination mount failed"), "context lost: {text}");
        assert!(text.contains("keel needs root"), "cause lost: {text}");
        // Line::styled carries the style on the Line itself (ratatui 0.29),
        // not on its spans.
        assert_eq!(
            last.style.fg,
            Some(ratatui::style::Color::Red),
            "the error line must be red"
        );
        assert_eq!(st.run_done, Some(false), "a failed run is FAILED, not DONE");
        assert!(st.msg.contains("errors"), "status msg must say errors, got: {}", st.msg);
        assert!(!st.running, "running must clear");
    }

    /// `plan::run` emits `Done` BEFORE it bails on failed sources. Done sets
    /// run_done=true, so without the Err override the status bar would say
    /// DONE and the clean-run message over a run that actually failed. Err wins.
    #[test]
    fn finish_run_err_overrides_a_preceding_done_event() {
        let mut st = State::new(None);
        // Simulate apply_event having already seen RunEvent::Done.
        st.run_done = Some(true);
        st.events.push(Line::from("   run complete"));

        let err: anyhow::Result<()> =
            Err(anyhow!("one or more sources have no successful method"));
        finish_run(&mut st, &err);

        assert_eq!(st.run_done, Some(false), "Err must override the Done flag");
        let text = line_text(st.events.last().unwrap());
        assert!(text.contains("run failed"), "got: {text}");
        assert!(st.msg.contains("errors"), "msg must be the errors variant, got: {}", st.msg);
    }

    /// A clean run (Done seen, Ok) stays DONE / "run finished" — the fix
    /// must not turn successes into failures.
    #[test]
    fn finish_run_ok_after_done_stays_done() {
        let mut st = State::new(None);
        st.run_done = Some(true);
        let ok: anyhow::Result<()> = Ok(());
        finish_run(&mut st, &ok);
        assert_eq!(st.run_done, Some(true));
        assert_eq!(st.msg, "run finished — see log", "got: {}", st.msg);
    }

    /// Defensive: Ok with no Done event at all (early-return path) still
    /// resolves to DONE rather than staying unset.
    #[test]
    fn finish_run_ok_without_done_resolves_to_done() {
        let mut st = State::new(None);
        assert_eq!(st.run_done, None);
        let ok: anyhow::Result<()> = Ok(());
        finish_run(&mut st, &ok);
        assert_eq!(st.run_done, Some(true));
        assert_eq!(st.msg, "run finished — see log", "got: {}", st.msg);
    }
}
