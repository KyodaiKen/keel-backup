//! Orchestration layer: probe the targets, split the steps into
//! deferred / root-skipped / runnable, announce, run. See `mod.rs` for the
//! module overview; `runners.rs` holds the engine commands.

use std::path::Path;
use std::time::Instant;

use anyhow::{bail, Result};
use indicatif::MultiProgress;

use super::runners::{current_uid, run_borg, run_btrfs, run_plain, run_squashfs, run_tar};
use super::{build_steps, Step, StepEvents};
use crate::detect::which;
use crate::plan::{emit, EventArc, RunEvent};
use crate::runlog::hum_dur;
use crate::restore::native::dryrun::NativeOpts;
use crate::restore::native::{DEFERRED_ENGINES, NativeDay};

/// A step that cannot run for the current user: the target is not writable
/// (or not creatable). Kyo's call (2026-12-15): such steps are GRACEFULLY
/// SKIPPED — warned about up front (before the confirm prompt), shown as
/// `⊘` status lines at runtime — and everything that CAN run proceeds if
/// the user wishes. Skips are not failures: they never stop the run and
/// (on their own) never make the exit code non-zero.
pub(crate) struct Skipped {
    pub(crate) name: String,
    pub(crate) engine: String,
    pub(crate) reason: String,
}

/// Resolved execution: the steps split into deferred (none since 8d — the
/// machinery stays for future engines), root-skipped (target not writable —
/// probed in `prepare`), and runnable. `announce` prints the no-root warning + skip list BEFORE
/// anything runs (the confirm prompt in main.rs comes after it, so the
/// user consents with full knowledge); `run` executes.
pub(crate) struct Prepared {
    deferred: Vec<Step>,
    skipped: Vec<Skipped>,
    runnable: Vec<Step>,
    root: bool,
    uid: Option<u32>,
    /// Increment 2 (Kyo 2026-12-19): JSON event sink — when Some, the run
    /// reports via `RunEvent`s (the TUI draws the bars, capture parity) and
    /// stdout stays JSON-clean (no text lines); when None, the human text
    /// lines print as before. Set via [`Prepared::with_sink`].
    events: Option<EventArc>,
}

impl Prepared {
    /// 8e.2 (TUI): the confirm overlay needs what `announce` would say —
    /// the skip list (name/engine/reason) and the runnable count — so the
    /// user consents BEFORE the run starts (Kyo's root-skip requirement).
    #[cfg(feature = "tui")]
    pub(crate) fn skipped(&self) -> &[Skipped] {
        &self.skipped
    }

    /// stderr announcement: the non-root fidelity note (when applicable) +
    /// the skip list. The plan itself went to stdout; warnings stay on
    /// stderr so pipes/CI logs keep them separate.
    pub(crate) fn announce(&self) {
        if !self.root {
            eprintln!(
                "note: running as {} (not root) — tar extracts without --same-owner (files get your uid); \
                 squashfs restores fall back to unsquashfs (skip xattrs, SELinux labels); plain copies may warn about ownership; \
                 btrfs receive needs root and a btrfs mount at the target",
                self.uid.map(|u| u.to_string()).unwrap_or_else(|| "?".into())
            );
        }
        if !self.skipped.is_empty() {
            let why = if self.root {
                "target(s) not writable".to_string()
            } else {
                "not running as root — target not writable".to_string()
            };
            eprintln!(
                "warning: {} source(s) will be skipped ({why}):",
                self.skipped.len()
            );
            for s in &self.skipped {
                eprintln!("  skip {} ({}) — {}", s.name, s.engine, s.reason);
            }
        }
    }

    /// Increment 2 (Kyo 2026-12-19): attach the JSON event sink — the run
    /// then reports via `RunEvent`s (capture parity: TUI bars) and stdout
    /// carries NOTHING but those events. No `Done` event fires: the
    /// consumer resolves completion from the exit code (the TUI's
    /// `finish_restore` owns the outcome, interruption included).
    pub(crate) fn with_sink(mut self, ev: EventArc) -> Self {
        self.events = Some(ev);
        self
    }

    /// stdout text line + runlog note — the println is SUPPRESSED in events
    /// mode (stdout stays JSON-clean; the consumer sees the events instead),
    /// the runlog note fires either way.
    fn say(&self, msg: &str) {
        if self.events.is_none() {
            println!("{msg}");
        }
        crate::runlog::note(msg);
    }

    /// Emit one event when the sink is attached (no-op in text mode).
    fn ev_emit(&self, e: &RunEvent) {
        if let Some(s) = &self.events {
            emit(s, e);
        }
    }

    /// Run the prepared steps: deferred lines, skip lines, then each
    /// runnable step (tool check → engine run → status line). Failures and
    /// deferrals never stop the remaining sources; the summary decides the
    /// exit code — non-zero only on failed/deferred (skips were consented
    /// to via the warning + prompt, or via --yes).
    pub(crate) fn run(self) -> Result<()> {
        if self.runnable.is_empty() && self.deferred.is_empty() && self.skipped.is_empty() {
            let msg = "nothing to restore — no source has a restorable method";
            self.say(msg);
            self.ev_emit(&RunEvent::Note(msg.to_string()));
            return Ok(());
        }
        let mp = MultiProgress::new();
        let mut done: Vec<String> = Vec::new();
        let mut deferred: Vec<String> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let root = self.root;
        let run_start = Instant::now();
        let total = self.runnable.len();

        // Kyo 2026-12-19 (total-bar fix): ALL totals upfront — capture
        // parity (Bug#1 lesson): the run-total denominator must show the
        // WHOLE run's estimate from the START, not grow as each step
        // begins (the old lazy per-step emission made the early % wrong —
        // the denominator was only the sources started so far). Units:
        // tar/btrfs = the payload stream's on-disk size (what flows into
        // the decoder — "the data read is our progress indication",
        // Kyo); squashfs keeps the manifest raw estimate (kernel decoder).
        for (i, step) in self.runnable.iter().enumerate() {
            let t = match step.engine.as_str() {
                "tar" | "btrfs-send" => step.payload_size,
                "squashfs" => step.raw_total,
                _ => continue, // borg/plain count up — no total, no weight
            };
            self.ev_emit(&RunEvent::SourceTotal { idx: i, total: t.filter(|t| *t > 0) });
        }

        for step in &self.deferred {
            let (_, inc) = DEFERRED_ENGINES
                .iter()
                .find(|(e, _)| *e == step.engine)
                .expect("step classified deferred");
            let msg = format!("fail {} — {}: native execution lands in {inc}", step.name, step.engine);
            self.say(&msg);
            self.ev_emit(&RunEvent::Note(msg.clone()));
            deferred.push(step.name.clone());
        }
        for s in &self.skipped {
            let msg = format!("skip {} ({}) — {}", s.name, s.engine, s.reason);
            self.say(&msg);
            self.ev_emit(&RunEvent::Note(msg.clone()));
        }

        for (i, step) in self.runnable.iter().enumerate() {
            // b1 (Kyo 2026-12-19): per-step start line — the TUI log panel
            // gets a "now working on X" anchor instead of silence between
            // status lines. Increment 2: the same anchor travels as
            // SourceStart (the TUI renders the > line + opens the bar).
            let start_msg = format!(
                "> [{}/{}] {} ({}) -> {}",
                i + 1,
                total,
                step.name,
                step.engine,
                step.target.display()
            );
            self.say(&start_msg);
            self.ev_emit(&RunEvent::SourceStart {
                idx: i,
                label: step.name.clone(),
                engine: step.engine.clone(),
                out_rel: step.target.display().to_string(),
            });
            // (The SourceTotal for this step went out UPFRONT — see above.)
            let ctx = self
                .events
                .as_ref()
                .map(|s| StepEvents { sink: s.clone(), idx: i });
            let t0 = Instant::now();
            let need: &[&str] = match step.engine.as_str() {
                "tar" => &["zstd", "tar"],
                "btrfs-send" => &["btrfs", "zstd"],
                "borg" => &["borg"],
                // mount/umount/mktemp are util-linux/coreutils — base on every
                // Fedora install; unsquashfs only matters in the fallback path.
                "squashfs" => &["rsync"],
                "plain" => &["cp"],
                other => {
                    let msg =
                        format!("fail {}: no native command known for engine '{other}'", step.name);
                    self.say(&msg);
                    self.ev_emit(&RunEvent::SourceFail { idx: i, err: msg.clone() });
                    failed.push(step.name.clone());
                    continue;
                }
            };
            if let Some(t) = need.iter().find(|t| which(t).is_none()) {
                let msg = format!("fail {}: required tool '{t}' not found in PATH", step.name);
                self.say(&msg);
                self.ev_emit(&RunEvent::SourceFail { idx: i, err: msg.clone() });
                failed.push(step.name.clone());
                continue;
            }
            // Payload presence: every engine except borg restores from a
            // payload artifact/capture dir; borg's payload IS the repo
            // (repo+archive), so it must not be caught by the payload check.
            let payload_missing = match step.engine.as_str() {
                "borg" => step.repo.is_none() || step.archive.is_none(),
                _ => step.payload.is_none(),
            };
            if payload_missing {
                let reason = if step.engine == "borg" {
                    "manifest lists no repo/archive for this borg method"
                } else {
                    "manifest lists no payload for this method"
                };
                let msg = format!("fail {}: {reason}", step.name);
                self.say(&msg);
                self.ev_emit(&RunEvent::SourceFail { idx: i, err: msg.clone() });
                failed.push(step.name.clone());
                continue;
            }
            // Target dir + write access were probed in `prepare` — no
            // mkdir needed here.

            let res = match step.engine.as_str() {
                "tar" => run_tar(step, root, &mp, ctx.as_ref()),
                "btrfs-send" => run_btrfs(step, &mp, ctx.as_ref()),
                "borg" => run_borg(step, &mp, ctx.as_ref()),
                "squashfs" => run_squashfs(step, root, &mp, ctx.as_ref()),
                "plain" => run_plain(step, &mp, ctx.as_ref()),
                _ => unreachable!("engines filtered above"),
            };
            let took = hum_dur(t0.elapsed());
            match res {
                Ok(bytes) => {
                    let msg = format!(
                        "ok {} ({}) -> {} · {took}",
                        step.name,
                        step.engine,
                        step.target.display()
                    );
                    self.say(&msg);
                    self.ev_emit(&RunEvent::SourceOk {
                        idx: i,
                        engine: step.engine.clone(),
                        note: took.clone(),
                    });
                    // Actual bytes moved → the run-total bar numerator
                    // (keel #9 parity; borg/plain report 0 — count-up).
                    self.ev_emit(&RunEvent::SourceDone { idx: i, raw: bytes, written: bytes });
                    done.push(step.name.clone());
                }
                Err(e) => {
                    let msg = format!("fail {}: {e:#} · {took}", step.name);
                    self.say(&msg);
                    self.ev_emit(&RunEvent::SourceFail { idx: i, err: format!("{e:#}") });
                    failed.push(step.name.clone());
                }
            }
        }

        let summary = format!(
            "restored: {} · deferred: {} · failed: {} · skipped: {}",
            done.len(),
            deferred.len(),
            failed.len(),
            self.skipped.len()
        );
        if self.events.is_none() {
            println!();
            println!("{summary}");
        }
        self.ev_emit(&RunEvent::Note(summary.clone()));
        crate::runlog::note(&format!(
            "{summary} · RESTORE FINISH — took {}",
            hum_dur(run_start.elapsed())
        ));
        if !self.skipped.is_empty() && failed.is_empty() && deferred.is_empty() {
            let msg = format!(
                "hint: the skipped sources need a writable target — re-run as root, \
                 or point --target-dir somewhere you own"
            );
            if self.events.is_none() {
                println!("{msg}");
            } else {
                self.ev_emit(&RunEvent::Note(msg));
            }
        }
        if !failed.is_empty() || !deferred.is_empty() {
            bail!(
                "restore incomplete — {} failed, {} deferred (see above)",
                failed.len(),
                deferred.len()
            );
        }
        Ok(())
    }
}

/// Can this uid write into the target? `create_dir_all` + a probe file
/// (removed right away). Failure = the step needs root (or the target is
/// unwritable, e.g. a read-only filesystem) — a skip, not a failure.
fn probe_target(target: &Path, uid: Option<u32>) -> Result<(), String> {
    std::fs::create_dir_all(target)
        .map_err(|e| format!("target {} not creatable: {e}", target.display()))?;
    let probe = target.join(".keel-restore-probe");
    std::fs::write(&probe, b"").map_err(|e| {
        format!(
            "target {} not writable as uid {} — needs root ({e})",
            target.display(),
            uid.map(|u| u.to_string()).unwrap_or_else(|| "?".into())
        )
    })?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Resolve + probe: split the steps into deferred / root-skipped / runnable.
/// Side effect: target dirs of the runnable steps are created here (the
/// probe needs them); an aborted run may leave empty target dirs behind but
/// never restores anything.
pub(crate) fn prepare(day: &NativeDay, opts: &NativeOpts) -> Result<Prepared> {
    let steps = build_steps(day, opts)?;
    let uid = current_uid();
    let root = uid == Some(0);
    let mut deferred = Vec::new();
    let mut skipped = Vec::new();
    let mut runnable = Vec::new();
    for step in steps {
        // Deferred engines are never probed — they won't run in this build
        // anyway, and labelling them "needs root" would be a lie.
        if DEFERRED_ENGINES.iter().any(|(e, _)| *e == step.engine) {
            deferred.push(step);
            continue;
        }
        match probe_target(&step.target, uid) {
            Ok(()) => runnable.push(step),
            Err(reason) => skipped.push(Skipped {
                name: step.name.clone(),
                engine: step.engine.clone(),
                reason,
            }),
        }
    }
    Ok(Prepared { deferred, skipped, runnable, root, uid, events: None })
}

/// One-shot convenience (tests, `--yes`): prepare → announce → run. The
/// interactive path in main.rs splits the calls so the announcement lands
/// BEFORE the confirm prompt.
pub(crate) fn execute(day: &NativeDay, opts: &NativeOpts) -> Result<()> {
    let prepared = prepare(day, opts)?;
    prepared.announce();
    prepared.run()
}