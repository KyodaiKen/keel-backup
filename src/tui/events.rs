//! Event handling: key dispatch (`apply_event`), spawning the run
//! (with sudo elevation, #11), end-of-run finalization, and parsing
//! the child's JSON event protocol.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use anyhow::{anyhow, Context, Result};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use crate::plan::{self, EventArc, RunEvent};
use crate::tui::state::State;

pub(crate) fn apply_event(st: &mut State, e: &RunEvent) {
    match e {
        RunEvent::Note(s) => st
            .events
            .push(Line::styled(format!("   · {s}"), Style::default().fg(Color::DarkGray))),
        RunEvent::Destination(s) => st
            .events
            .push(Line::styled(format!("   ▸ {s}"), Style::default().fg(Color::Cyan))),
        RunEvent::DayDir(s) => st
            .events
            .push(Line::styled(
                format!("   ▸ day dir: {s}"),
                Style::default().fg(Color::Cyan),
            )),
        RunEvent::SourceStart { idx, label, engine, out_rel } => {
            // Multi-stream sources share one bar: don't reset the cumulative
            // bytes when the next stream starts; the start instant spans all
            // streams of the source (ETA rate base).
            st.bars.entry(*idx).or_insert((0, 0));
            st.starts.entry(*idx).or_insert_with(Instant::now);
            st.events.push(Line::styled(
                format!("   ▶ {label}  →  {out_rel}   [{engine}]"),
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
                format!("   ✔ done [{engine}]: {note}"),
                Style::default().fg(Color::Green),
            ));
        }
        RunEvent::SourceFail { idx, err } => {
            st.bars.remove(idx);
            st.totals.remove(idx);
            st.starts.remove(idx);
            st.live.remove(idx);
            st.events.push(Line::styled(format!("   ✘ failed: {err}"), Style::default().fg(Color::Red)));
        }
        RunEvent::SourceDone { idx, raw, .. } => {
            st.bars.remove(idx);
            st.totals.remove(idx);
            st.starts.remove(idx);
            st.live.remove(idx);
            // Actual bytes moved → run-total bar numerator (keel #9).
            st.run_done_raw = st.run_done_raw.saturating_add(*raw);
        }
        RunEvent::Manifest(s) => st
            .events
            .push(Line::styled(format!("   ▸ manifest: {s}"), Style::default().fg(Color::Cyan))),
        RunEvent::Retained(s) => st
            .events
            .push(Line::styled(format!("   ▸ {s}"), Style::default().fg(Color::Cyan))),
        RunEvent::Done => {
            st.events
                .push(Line::styled("   ✔ run complete", Style::default().fg(Color::Green)));
            st.run_done = Some(true);
        }
    }
}

pub(crate) fn spawn_run(shared: Arc<Mutex<State>>) -> Result<()> {
    let (_pp, prof) = {
        let st = shared.lock().expect("state lock");
        st.profile.clone().ok_or_else(|| anyhow!("no profile loaded — see the plan tab"))?
    };
    let p = {
        let st = shared.lock().expect("state lock");
        st.plan.clone().ok_or_else(|| anyhow!("no plan (source check failed) — see the plan tab"))?
    };
    let s2 = shared.clone();
    let ev: EventArc = Arc::new(Mutex::new(move |e: &RunEvent| {
        if let Ok(mut st) = s2.lock() {
            apply_event(&mut st, e);
        }
    }));
    let s3 = shared.clone();
    std::thread::spawn(move || {
        // #7a (2026-12-13): this Err used to be dropped (`let _ =`), so a
        // run failing before the first event (e.g. the root check) ended
        // with "run finished with errors ✘ — see log" over an EMPTY log.
        // Capture it; finish_run renders the full context chain.
        let result = plan::run(&p, &prof, &ev, false);
        if let Ok(mut st) = s3.lock() {
            finish_run(&mut st, &result);
        }
    });
    {
        let mut st = shared.lock().expect("state lock");
        st.running = true;
        st.confirm_start = false;
        st.msg = "run started — streaming…".into();
        // Fresh run-total accounting (keel #9): a re-run must not inherit
        // the previous run's totals/done bytes.
        st.run_total = 0;
        st.run_done_raw = 0;
        st.run_start = Some(Instant::now());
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
pub(crate) fn finish_run(st: &mut State, result: &anyhow::Result<()>) {
    st.running = false;
    st.run_pid = None;
    if let Err(e) = result {
        st.events.push(Line::styled(
            format!("   ✘ run failed: {e:#}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
        st.run_done = Some(false);
    }
    if st.run_done.is_none() {
        // Defensive: Ok without a Done event (early return paths).
        st.run_done = Some(result.is_ok());
    }
    st.msg = if st.run_done == Some(true) {
        "run finished ✔ — see log".into()
    } else {
        "run finished with errors ✘ — see log".into()
    };
}

/// #11: red failure note into the log (elevation problems). The TUI redraws
/// after run_app re-enters the loop, so the note is visible on the backup tab.
pub(crate) fn fail_log(shared: &Arc<Mutex<State>>, text: &str) {
    if let Ok(mut st) = shared.lock() {
        st.events.push(Line::styled(
            format!("   ✘ {text}"),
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
        // #13: remember the child so the confirmed-abort path can SIGINT it
        // (its handler deletes in-flight snapshots before exiting 130).
        st.run_pid = Some(child.id());
        st.confirm_start = false;
        st.msg = "elevated run started — streaming…".into();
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

// ---- P8 8e.2: the restore child ---------------------------------------------

/// Start a native restore as a CHILD process. Why a child and not an
/// in-process thread: the runners print (plan render, ✔/✘/⊘ status lines)
/// and drive indicatif — both would garble the alt screen. The child owns
/// the terminal-free work; its plain-text output streams into the backup tab
/// here, one styled line per output line.
///
/// `sel_file`: the one-shot JSON selection handoff (the TUI wrote it; the
/// child reads it once, then deletes it). `elevated`: spawn via `sudo --`
/// (auth already happened via `sudo -v` — stdin is null so a mid-run
/// prompt can never garble raw mode).
///
/// The child gets its OWN process group (`process_group(0)` → pid ==
/// pgid), so [`interrupt_restore`] can SIGINT/SIGKILL the whole tree —
/// zstd/tar/btrfs/borg/cp grandchildren included. Under sudo the group
/// belongs to sudo; sudo's signal forwarding covers the keel child (the
/// use_pty-sudoers corner is designed around, Kyo verifies at P8).
///
/// Never returns Err to the caller — every failure lands in the log (red)
/// and clears the running flags (#7a philosophy: nothing vanishes).
pub(crate) fn start_restore(
    shared: Arc<Mutex<State>>,
    day_dir: PathBuf,
    sel_file: PathBuf,
    elevated: bool,
) {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            fail_restore_log(&shared, &format!("locating own binary: {e}"));
            return;
        }
    };
    let mut cmd = if elevated {
        let mut c = Command::new("sudo");
        c.arg("--").arg(&exe);
        c
    } else {
        Command::new(&exe)
    };
    // #04: tell the child WHICH profile is active — it needs the profile's
    // env_file for the borg passphrase (sudo strips any exported env, so
    // the child must read the file itself; same pattern as the run child).
    {
        let st = shared.lock().expect("state lock");
        if let Some(p) = &st.active_ref {
            cmd.args(["--profile", p]);
        }
    }
    cmd.arg("restore")
        .arg("--day")
        .arg(&day_dir)
        .arg("--native")
        .arg("--yes")
        .arg("--selection")
        .arg(&sel_file);
    // stdin closed = fail fast; the child never prompts (--yes + the
    // TUI's confirm already happened).
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Pure fork-time knob — makes the child a group leader so the
        // interrupt can signal the whole tree (pid == pgid). Safe fn on
        // this toolchain (no unsafe needed).
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            fail_restore_log(
                &shared,
                &format!("spawning restore child: {e}"),
            );
            return;
        }
    };
    let pid = child.id();
    let Some(stdout) = child.stdout.take() else {
        fail_restore_log(&shared, "restore child: stdout pipe missing");
        return;
    };
    let Some(stderr) = child.stderr.take() else {
        fail_restore_log(&shared, "restore child: stderr pipe missing");
        return;
    };

    // Mark running BEFORE the pump threads exist — a fast child could
    // otherwise finish (finalizer clears the flags) before this function
    // returns and re-set them, leaving the UI stuck on RUNNING… (#11 race).
    {
        let mut st = shared.lock().expect("state lock");
        st.running = true;
        st.restore_running = true;
        st.restore_pid = Some(pid);
        st.restore_interrupt = false;
        // The child's output lands in the backup tab — take the user there.
        st.tab = 2;
        st.msg = if elevated {
            "elevated restore started — streaming…".into()
        } else {
            "restore started — streaming…".into()
        };
    }

    // stdout/stderr pumps: every line becomes a styled log line (EOF ends
    // the thread — the child closed its output or died).
    let s2 = shared.clone();
    let out_join = std::thread::spawn(move || pump_child_output(s2, stdout));
    let s3 = shared.clone();
    let err_join = std::thread::spawn(move || pump_child_output(s3, stderr));

    // Finalizer: owns the Child. Joins the pumps (EOF = output done), then
    // waits for the exit and resolves the outcome. `restore_interrupt` is
    // read HERE (after the pumps) — the interrupt sets it BEFORE signalling,
    // so a SIGINT'd child always reports interrupted, not failed.
    let s4 = shared.clone();
    std::thread::spawn(move || {
        let _ = out_join.join();
        let _ = err_join.join();
        let interrupted = s4.lock().map(|st| st.restore_interrupt).unwrap_or(false);
        let status = child.wait();
        if let Ok(mut st) = s4.lock() {
            finish_restore(&mut st, status, interrupted);
        }
    });
}

/// One pipe of the restore child → the backup tab. Empty lines are dropped;
/// everything else becomes a styled line (see [`style_restore_line`]).
fn pump_child_output(shared: Arc<Mutex<State>>, pipe: impl Read) {
    for line in BufReader::new(pipe).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(mut st) = shared.lock() {
            st.events.push(style_restore_line(&line));
        }
    }
}

/// One child output line → a styled log line. The child prints the plan
/// (dry-run render) and the run's status lines; the announcement (non-root
/// note, skip list) and anyhow's `Error:` chain come on stderr. Colour by
/// prefix — anything else stays default so the plan stays readable.
fn style_restore_line(line: &str) -> Line<'static> {
    let t = line.trim_start();
    let style = if t.starts_with('✔') {
        Style::default().fg(Color::Green)
    } else if t.starts_with('✘') || t.starts_with("Error:") {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if t.starts_with('⊘') {
        Style::default().fg(Color::Yellow)
    } else if t.starts_with('▶') || t.starts_with('▸') {
        Style::default().fg(Color::Cyan)
    } else if t.starts_with("warning:") || t.starts_with("WARN") {
        Style::default().fg(Color::Yellow)
    } else if t.starts_with("note:") || t.starts_with("hint:") {
        Style::default().fg(Color::DarkGray)
    } else if t.starts_with("restored:") {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    Line::styled(format!("   {line}"), style)
}

/// End-of-restore finalization (the finalizer thread owns this). Kyo's
/// exit-code principle: interrupted = PARTIAL, non-zero, NO rollback —
/// whatever landed stays (a half-restored system is the user's call to
/// finish or redo, not keel's to unwind). Ok = complete; anything else =
/// errors (the per-source ✘ lines above already say which).
pub(crate) fn finish_restore(
    st: &mut State,
    status: std::io::Result<std::process::ExitStatus>,
    interrupted: bool,
) {
    st.restore_running = false;
    st.restore_pid = None;
    st.running = false;
    if interrupted {
        st.events.push(Line::styled(
            "   ⚠ restore interrupted — PARTIAL (no rollback; whatever landed stays)".to_string(),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
        st.run_done = Some(false);
        st.msg = "restore interrupted — partial — see log".into();
        return;
    }
    match status {
        Ok(s) if s.success() => {
            st.events
                .push(Line::styled("   ✔ restore complete", Style::default().fg(Color::Green)));
            st.run_done = Some(true);
            st.msg = "restore complete ✔ — see log".into();
        }
        Ok(s) => {
            st.events.push(Line::styled(
                format!("   ✘ restore finished with errors — exit {s}"),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
            st.run_done = Some(false);
            st.msg = "restore finished with errors ✘ — see log".into();
        }
        Err(e) => {
            st.events.push(Line::styled(
                format!("   ✘ restore: waiting for the child failed: {e}"),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
            st.run_done = Some(false);
            st.msg = "restore finished with errors ✘ — see log".into();
        }
    }
}

/// Restore failed to START (spawn/pipes) — red note in the log, flags
/// cleared, message set. Same philosophy as [`fail_log`] (#11): nothing
/// vanishes silently.
fn fail_restore_log(shared: &Arc<Mutex<State>>, text: &str) {
    if let Ok(mut st) = shared.lock() {
        st.events.push(Line::styled(
            format!("   ✘ {text}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
        st.restore_running = false;
        st.restore_pid = None;
        st.running = false;
        st.msg = "restore failed to start — see log".into();
    }
}

/// 8e.2: interrupt the running restore — SIGINT the child AND its process
/// group (spawned with `process_group(0)`: pid == pgid, so the group kill
/// also catches the zstd/tar/btrfs/borg/cp grandchildren). A child that
/// ignores SIGINT gets SIGKILL after 2 s (watchdog thread).
///
/// PID-reuse note: between the SIGINT and the watchdog's check, the pid
/// could theoretically be recycled — the window is microseconds and the
/// consequence (signalling an unrelated process) is the accepted trade-off
/// of every hand-rolled killer. No libc dep: `kill` is declared as raw FFI
/// (libc is always linked on Linux/BSD — the crate is Linux/BSD-only).
pub(crate) fn interrupt_restore(shared: &Arc<Mutex<State>>) {
    let pid = {
        let mut st = shared.lock().expect("state lock");
        st.restore_interrupt = true;
        st.restore_pid
    };
    let Some(pid) = pid else { return; };
    #[cfg(unix)]
    {
        // SAFETY: libc kill — the pid was live a moment ago; signalling a
        // dead pid just returns ESRCH (ignored).
        unsafe {
            kill(pid as i32, SIGINT);
            kill(-(pid as i32), SIGINT);
        }
        // Watchdog: 2 s for SIGINT to land; a child still running then
        // ignores signals or sits in an uninterruptible syscall → SIGKILL
        // the whole group.
        let s = shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            let still = s.lock().map(|st| st.restore_running).unwrap_or(false);
            if still {
                // SAFETY: same as above — the flags said this pid was the
                // restore child (or was, microseconds ago).
                unsafe {
                    kill(pid as i32, SIGKILL);
                    kill(-(pid as i32), SIGKILL);
                }
            }
        });
    }
    if let Ok(mut st) = shared.lock() {
        st.msg = "interrupting the restore… (SIGINT; SIGKILL after 2 s if it ignores)".into();
    }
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
/// Watchdog: 2 s for SIGINT to land; a still-running child (e.g. an older
/// keel binary without the handler) gets SIGKILL.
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
            std::thread::sleep(Duration::from_secs(2));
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
    /// DONE and the message ✔ over a run that actually failed. Err wins.
    #[test]
    fn finish_run_err_overrides_a_preceding_done_event() {
        let mut st = State::new(None);
        // Simulate apply_event having already seen RunEvent::Done.
        st.run_done = Some(true);
        st.events.push(Line::from("   ✔ run complete"));

        let err: anyhow::Result<()> =
            Err(anyhow!("one or more sources have no successful method"));
        finish_run(&mut st, &err);

        assert_eq!(st.run_done, Some(false), "Err must override the Done flag");
        let text = line_text(st.events.last().unwrap());
        assert!(text.contains("run failed"), "got: {text}");
        assert!(st.msg.contains("errors"), "msg must be the ✘ variant, got: {}", st.msg);
    }

    /// A clean run (Done seen, Ok) stays DONE / ✔ — the fix must not turn
    /// successes into failures.
    #[test]
    fn finish_run_ok_after_done_stays_done() {
        let mut st = State::new(None);
        st.run_done = Some(true);
        let ok: anyhow::Result<()> = Ok(());
        finish_run(&mut st, &ok);
        assert_eq!(st.run_done, Some(true));
        assert!(st.msg.contains("✔"), "got: {}", st.msg);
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
        assert!(st.msg.contains("✔"), "got: {}", st.msg);
    }

    // ---- 8e.2: restore finalization + log styling --------------------------

    fn restore_state() -> State {
        let mut st = State::new(None);
        st.running = true;
        st.restore_running = true;
        st.restore_pid = Some(4242);
        st
    }

    fn events_text(st: &State) -> String {
        st.events.iter().map(line_text).collect::<Vec<_>>().join("\n")
    }

    /// Interrupted = PARTIAL: non-zero outcome, flags cleared, NO rollback
    /// (Kyo's exit-code principle — whatever landed stays).
    #[test]
    fn finish_restore_interrupted_is_partial() {
        let ok = std::process::Command::new("true").status().unwrap();
        let mut st = restore_state();
        finish_restore(&mut st, Ok(ok), true);
        assert!(!st.restore_running && !st.running && st.restore_pid.is_none());
        assert_eq!(st.run_done, Some(false));
        let text = events_text(&st);
        assert!(text.contains("interrupted — PARTIAL"), "{text}");
        assert!(st.msg.contains("interrupted"), "{}", st.msg);
    }

    /// Ok-success / Ok-failure / wait-error — each lands its own line +
    /// run_done; the flags are ALWAYS cleared.
    #[test]
    fn finish_restore_outcomes() {
        let ok = std::process::Command::new("true").status().unwrap();
        let mut st = restore_state();
        finish_restore(&mut st, Ok(ok), false);
        assert_eq!(st.run_done, Some(true));
        assert!(events_text(&st).contains("restore complete"));

        let bad = std::process::Command::new("false").status().unwrap();
        let mut st = restore_state();
        finish_restore(&mut st, Ok(bad), false);
        assert_eq!(st.run_done, Some(false));
        let text = events_text(&st);
        assert!(text.contains("finished with errors — exit"), "{text}");

        let mut st = restore_state();
        finish_restore(&mut st, Err(std::io::Error::new(std::io::ErrorKind::Other, "wait broke")), false);
        assert_eq!(st.run_done, Some(false));
        assert!(events_text(&st).contains("waiting for the child failed"));
    }

    /// Log styling by prefix: the child's status lines get their colours,
    /// everything else stays default (the plan stays readable).
    #[test]
    fn style_restore_line_colors_by_prefix() {
        // ratatui 0.29: `Line::styled` sets the LINE-level style (spans stay
        // default; they're patched at render time) — assert on `line.style`.
        let fg = |l: &str| style_restore_line(l).style.fg;
        assert_eq!(fg("   ✔ root restored"), Some(Color::Green));
        assert_eq!(fg("    ✔ ok"), Some(Color::Green), "leading space trimmed");
        assert_eq!(fg("✘ home failed"), Some(Color::Red));
        assert_eq!(fg("Error: boom"), Some(Color::Red));
        assert_eq!(fg("⊘ home skipped — needs root"), Some(Color::Yellow));
        assert_eq!(fg("▶ root …"), Some(Color::Cyan));
        assert_eq!(fg("warning: something"), Some(Color::Yellow));
        assert_eq!(fg("note: hint-ish"), Some(Color::DarkGray));
        assert_eq!(fg("keel restore --native — plan for /x"), None, "plain stays default");
        let done = style_restore_line("restored: /home");
        assert!(done.style.add_modifier.contains(Modifier::BOLD));
    }
}
