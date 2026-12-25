//! P8 8e.2: the restore child — spawn `keel restore --native` as a child
//! process, stream its output into the backup tab, finalize the outcome,
//! interrupt it. Split out of `events.rs` (soft file-size limit) ahead of
//! the P9 progress work; `events/mod.rs` re-exports the entry points.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use crate::tui::state::State;
// Shared with `interrupt_run` in the parent module (raw FFI — no libc dep).
use super::{apply_event, kill, parse_run_event, reset_run_view, SIGINT, SIGKILL};

// ---- P8 8e.2: the restore child ---------------------------------------------

/// Start a native restore as a CHILD process. Why a child and not an
/// in-process thread: the runners print (plan render, ok/fail/skip status lines)
/// and drive indicatif — both would garble the alt screen. The child owns
/// the terminal-free work; its plain-text output streams into the backup tab
/// here, one styled line per output line.
///
/// `sel_file`: the one-shot JSON selection handoff (the TUI wrote it; the
/// child reads it once, then deletes it). `elevated`: spawn via `sudo --`
/// (auth already happened via `sudo -v` — stdin is null so a mid-run
/// prompt can never garble raw mode). `baremetal`: the target disk — when
/// Some, the child runs the WHOLE bare-metal pipeline (`--baremetal <disk>`:
/// provision → content → finalize) instead of a normal restore.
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
    baremetal: Option<PathBuf>,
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
        .arg("--native");
    if let Some(disk) = &baremetal {
        cmd.arg("--baremetal").arg(disk);
    }
    // Increment 2 (Kyo 2026-12-19): the restore child speaks the JSON
    // RunEvent protocol — its stdout drives the bars (capture parity).
    // PLAIN: stdout is JSON-clean (events only). BAREMETAL (Kyo field
    // report: live-env restores force baremetal — no bars was a bug):
    // the CONTENT stage carries the sink (per-source + run-total bars);
    // provision/finalize stage text rides along as plain stdout lines —
    // the hybrid pump renders those as neutral log lines.
    cmd.arg("--json-events");
    cmd.arg("--yes")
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
        st.log_restore = true; // log panel streams THIS run — title it right
        st.restore_pid = Some(pid);
        st.restore_interrupt = false;
        // The child's output lands in the backup tab — take the user there.
        st.tab = 2;
        // Capture parity (Kyo 2026-12-19): a fresh restore starts from a
        // clean backup tab — old log lines/bars never haunt the new run —
        // and the run-total accounting restarts (keel #9).
        reset_run_view(&mut st);
        st.run_total = 0;
        st.run_done_raw = 0;
        st.run_start = Some(Instant::now());
        st.msg = if elevated {
            "elevated restore started — streaming…".into()
        } else {
            "restore started — streaming…".into()
        };
    }

    // stdout routing depends on the mode:
    // - PLAIN restore: the child speaks the JSON RunEvent protocol
    //   (increment 2) — stdout is JSON-clean → the pure event pump.
    // - BAREMETAL: the content stage emits events (the bars), while the
    //   provision/finalize stages stream plain text → the HYBRID pump
    //   (JSON line = event; anything else = neutral styled log line).
    //   Routing baremetal stdout through the PURE event pump before the
    //   content sink existed turned every stage line into red
    //   "non-JSON line" spam (Kyo field report 2026-12-19).
    let s2 = shared.clone();
    let out_join = if baremetal.is_some() {
        std::thread::spawn(move || pump_restore_hybrid(s2, stdout))
    } else {
        std::thread::spawn(move || pump_restore_events(s2, stdout))
    };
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

/// The restore child's stdout = one JSON RunEvent per line (increment 2,
/// capture parity): parse → [`apply_event`] drives the bars + log lines
/// exactly like the capture child. A non-JSON line is a protocol violation
/// — red log line, the run CONTINUES (unlike the capture pump, a mid-
/// restore protocol error must not kill the child: whatever landed stays,
/// Kyo's exit-code principle).
fn pump_restore_events(shared: Arc<Mutex<State>>, pipe: impl Read) {
    for line in BufReader::new(pipe).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        match parse_run_event(&line) {
            Ok(e) => {
                if let Ok(mut st) = shared.lock() {
                    apply_event(&mut st, &e);
                }
            }
            Err(_) => {
                if let Ok(mut st) = shared.lock() {
                    st.events.push(Line::styled(
                        format!("   restore child emitted a non-JSON line: {line}"),
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    ));
                }
            }
        }
    }
}

/// BAREMETAL stdout pump (Kyo field report 2026-12-19): the child mixes
/// JSON RunEvents (the content stage's bars) with plain stage text
/// (provision/finalize printlns). A JSON line is an event → [`apply_event`];
/// anything else is a NEUTRAL styled log line ([`style_restore_line`]) —
/// NOT a red protocol violation: in this mode the text stream is expected.
fn pump_restore_hybrid(shared: Arc<Mutex<State>>, pipe: impl Read) {
    for line in BufReader::new(pipe).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(e) = parse_run_event(&line) {
            if let Ok(mut st) = shared.lock() {
                apply_event(&mut st, &e);
            }
        } else if let Ok(mut st) = shared.lock() {
            st.events.push(style_restore_line(&line));
        }
    }
}

/// One pipe of the restore child → the backup tab (the STDERR stream: the
/// announce warnings + diagnostics). Empty lines are dropped; everything
/// else becomes a styled line (see [`style_restore_line`]).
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
    // ASCII status prefixes (Kyo 2026-12-21): the child's lines start with
    // `ok`/`fail`/`skip`/`>` — emoji-fallback terminal fonts render the old
    // ✔✘⊘▶ glyphs double-width and drift the whole frame right.
    let style = if t.starts_with("ok") {
        Style::default().fg(Color::Green)
    } else if t.starts_with("fail") || t.starts_with("Error:") {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if t.starts_with("skip") {
        Style::default().fg(Color::Yellow)
    } else if t.starts_with('>') {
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
/// errors (the per-source fail lines above already say which).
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
            "   /!\\ restore interrupted — PARTIAL (no rollback; whatever landed stays)".to_string(),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
        st.run_done = Some(false);
        st.msg = "restore interrupted — partial — see log".into();
        return;
    }
    match status {
        Ok(s) if s.success() => {
            st.events
                .push(Line::styled("   restore complete", Style::default().fg(Color::Green)));
            st.run_done = Some(true);
            st.msg = "restore complete — see log".into();
        }
        Ok(s) => {
            st.events.push(Line::styled(
                format!("   restore finished with errors — exit {s}"),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
            st.run_done = Some(false);
            st.msg = "restore finished with errors — see log".into();
        }
        Err(e) => {
            st.events.push(Line::styled(
                format!("   restore: waiting for the child failed: {e}"),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
            st.run_done = Some(false);
            st.msg = "restore finished with errors — see log".into();
        }
    }
}

/// Restore failed to START (spawn/pipes) — red note in the log, flags
/// cleared, message set. Same philosophy as [`fail_log`] (#11): nothing
/// vanishes silently.
fn fail_restore_log(shared: &Arc<Mutex<State>>, text: &str) {
    if let Ok(mut st) = shared.lock() {
        st.events.push(Line::styled(
            format!("   {text}"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::State;

    /// Concatenate a rendered Line's text (for asserting on log content).
    fn line_text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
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

    /// Increment 2: the restore child's stdout is the JSON RunEvent
    /// protocol — events drive the bars/log; garbage is flagged red but
    /// never kills the run (mid-restore safety, Kyo's exit-code principle).
    #[test]
    fn pump_restore_events_parses_protocol_and_flags_garbage() {
        use keel_core::plan::RunEvent;
        let st = Arc::new(Mutex::new(State::new(None)));
        let start = serde_json::to_string(&RunEvent::SourceStart {
            idx: 0,
            label: "rootfs".into(),
            engine: "squashfs".into(),
            out_rel: "/mnt/target".into(),
        })
        .unwrap();
        let prog =
            serde_json::to_string(&RunEvent::Progress { idx: 0, raw: 100, written: 100 }).unwrap();
        let data = format!("{start}\n{prog}\nnot json\n\n");
        pump_restore_events(st.clone(), std::io::Cursor::new(data));
        let st = st.lock().unwrap();
        // SourceStart opened the bar; Progress moved it.
        assert_eq!(st.bars.get(&0), Some(&(100, 100)));
        let text = events_text(&st);
        assert!(text.contains("rootfs"), "{text}");
        assert!(text.contains("non-JSON line"), "{text}");
    }

    /// Baremetal stdout mixes JSON events (content-stage bars) with plain
    /// stage text (provision/finalize) — Kyo field report 2026-12-19: the
    /// text MUST render as neutral log lines, never red protocol spam.
    #[test]
    fn pump_restore_hybrid_mixes_events_and_plain_text() {
        use keel_core::plan::RunEvent;
        let st = Arc::new(Mutex::new(State::new(None)));
        let start = serde_json::to_string(&RunEvent::SourceStart {
            idx: 0,
            label: "root".into(),
            engine: "btrfs-send".into(),
            out_rel: "/mnt/keel-c.mnt/2/@".into(),
        })
        .unwrap();
        let prog =
            serde_json::to_string(&RunEvent::Progress { idx: 0, raw: 42, written: 42 }).unwrap();
        let data = format!("mounted 3 partition(s) for content placement\n{start}\n{prog}\n  SKIP: 'odd' — no placement\n");
        pump_restore_hybrid(st.clone(), std::io::Cursor::new(data));
        let st = st.lock().unwrap();
        // The event drove the bar…
        assert_eq!(st.bars.get(&0), Some(&(42, 42)));
        let text = events_text(&st);
        // …the stage text landed as neutral lines…
        assert!(text.contains("mounted 3 partition(s)"), "{text}");
        assert!(text.contains("SKIP: 'odd'"), "{text}");
        // …and NOTHING was flagged as a protocol violation.
        assert!(!text.contains("non-JSON line"), "{text}");
        // The plain stage line carries no red styling.
        let red = st
            .events
            .iter()
            .filter(|l| l.style.fg == Some(Color::Red))
            .count();
        assert_eq!(red, 0, "no red lines in the hybrid pump: {:?}", st.events);
    }

    /// Log styling by prefix: the child's status lines get their colours,
    /// everything else stays default (the plan stays readable).
    #[test]
    fn style_restore_line_colors_by_prefix() {
        // ratatui 0.29: `Line::styled` sets the LINE-level style (spans stay
        // default; they're patched at render time) — assert on `line.style`.
        let fg = |l: &str| style_restore_line(l).style.fg;
        assert_eq!(fg("   ok root restored"), Some(Color::Green));
        assert_eq!(fg("    ok root"), Some(Color::Green), "leading space trimmed");
        assert_eq!(fg("fail home failed"), Some(Color::Red));
        assert_eq!(fg("Error: boom"), Some(Color::Red));
        assert_eq!(fg("skip home — needs root"), Some(Color::Yellow));
        assert_eq!(fg("> root …"), Some(Color::Cyan));
        assert_eq!(fg("warning: something"), Some(Color::Yellow));
        assert_eq!(fg("note: hint-ish"), Some(Color::DarkGray));
        assert_eq!(fg("keel restore --native — plan for /x"), None, "plain stays default");
        let done = style_restore_line("restored: /home");
        assert!(done.style.add_modifier.contains(Modifier::BOLD));
    }
}
