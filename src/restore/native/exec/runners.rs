//! Engine runners: the actual `std::process::Command` pipelines per engine,
//! with the spinner/bar idiom `keel run` uses. Shapes mirror the generator
//! (gen/content.rs) and the dry-run renderer — see `mod.rs` for the module
//! overview.

use std::io::{IsTerminal as _, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use super::{Step, StepEvents};
use crate::engine::proc::stderr_text;
use crate::plan::{emit, EventArc, RunEvent};

/// Spinner frames, same set as `cmd_run`'s bars.
const TICKS: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";

/// b1 (Kyo 2026-12-19): when stdout is a PIPE — the TUI's restore child,
/// CI, `| tee` — indicatif draws NOTHING, so the run looks frozen until the
/// ✔/✘ status line lands minutes later. These helpers emit throttled
/// plain-text progress lines instead (the TUI log panel streams them; the
/// ▸ prefix gets cyan via `style_restore_line`). On a TTY every method is a
/// no-op — the bars keep drawing as before.
pub(super) struct LineProgress {
    piped: bool,
    label: String,
    total: Option<u64>,
    start: Instant,
    last: Option<Instant>,
    interval: Duration,
    /// Kyo 2026-12-19: the EVENT ticks run at a separate (fast) cadence —
    /// capture parity means the TUI bars move like the capture bars (~100
    /// ms), while the ▸ TEXT lines stay at the slow cadence (a text line
    /// per 100 ms would drown the log). Two instants, two intervals.
    last_ev: Option<Instant>,
    ev_interval: Duration,
    /// Increment 2 (Kyo 2026-12-19): JSON event emitter — when Some, ticks
    /// become `RunEvent::Progress`/`Note` on the sink (the TUI draws bars,
    /// capture parity) and NO text lines print (stdout stays JSON-clean).
    events: Option<(EventArc, usize)>,
}

/// Kyo 2026-12-19: event-tick cadence — "make it like when capturing
/// (100ms)". The runners' poll loop sleeps 120 ms, so this is the
/// effective rate (poll-bound), matching the capture side.
const EV_TICK: Duration = Duration::from_millis(100);
/// Text-line cadence (▸ lines in piped non-event mode — keep slow).
const TEXT_TICK: Duration = Duration::from_secs(2);

impl LineProgress {
    /// Byte-counted shape (tar/btrfs/rsync): `total` = the source's stream
    /// size when known, else the line counts up.
    fn bytes(name: &str, engine: &str, total: Option<u64>) -> Self {
        Self::with_interval(
            format!("{name} ({engine})"),
            total,
            !std::io::stdout().is_terminal(),
            TEXT_TICK,
        )
    }
    /// Text shape (borg): the tick carries borg's own progress line — no
    /// byte counter exists on that side.
    fn text(name: &str, engine: &str) -> Self {
        Self::with_interval(
            format!("{name} ({engine})"),
            None,
            !std::io::stdout().is_terminal(),
            TEXT_TICK,
        )
    }
    fn with_interval(label: String, total: Option<u64>, piped: bool, interval: Duration) -> Self {
        LineProgress {
            piped,
            label,
            total,
            start: Instant::now(),
            last: None,
            interval,
            last_ev: None,
            ev_interval: EV_TICK,
            events: None,
        }
    }
    /// Attach the JSON event emitter (increment 2): ticks become
    /// `RunEvent::Progress`/`Note` on the sink instead of ▸ text lines.
    fn with_events(mut self, ev: &StepEvents) -> Self {
        self.events = Some((ev.sink.clone(), ev.idx));
        self
    }
    /// Throttled byte tick (call from the runner's poll loop). Event ticks
    /// run at [`EV_TICK`] (100 ms — capture parity, Kyo 2026-12-19); text
    /// ticks at the slow cadence (log spam guard).
    fn tick(&mut self, raw: u64) {
        if self.events.is_some() {
            if !self.allow_ev() {
                return;
            }
            if let Some((sink, idx)) = &self.events {
                emit(sink, &RunEvent::Progress { idx: *idx, raw, written: raw });
            }
            return;
        }
        if !self.allow() {
            return;
        }
        if !self.piped {
            return;
        }
        let line = fmt_tick(raw, self.total, self.start.elapsed());
        println!("  > {} — {line}", self.label);
    }
    /// Throttled text tick (borg's progress line verbatim).
    fn tick_text(&mut self, text: &str) {
        let t = text.trim();
        if t.is_empty() || !self.allow() {
            return;
        }
        if let Some((sink, _)) = &self.events {
            // borg has no byte counter — its progress line lands in the
            // log as a Note; the bar counts up (no total, no stall).
            emit(sink, &RunEvent::Note(t.to_string()));
            return;
        }
        if !self.piped {
            return;
        }
        println!("  > {} — {}", self.label, t);
    }
    /// Final line (always emitted in piped mode): bytes moved + elapsed.
    fn finish(&mut self, raw: Option<u64>) {
        if self.events.is_some() {
            return; // SourceDone carries the bytes
        }
        if !self.piped {
            return;
        }
        let took = crate::runlog::hum_dur(self.start.elapsed());
        let body = match raw {
            Some(n) => format!("{} in {took}", super::dryrun::human_bytes(n)),
            None => format!("done in {took}"),
        };
        println!("  > {} — {body}", self.label);
    }
    fn allow(&mut self) -> bool {
        let now = Instant::now();
        if let Some(t) = self.last {
            if now.duration_since(t) < self.interval {
                return false;
            }
        }
        self.last = Some(now);
        true
    }
    /// Event-tick throttle — separate instant from the text ticks so the
    /// two cadences never interfere.
    fn allow_ev(&mut self) -> bool {
        let now = Instant::now();
        if let Some(t) = self.last_ev {
            if now.duration_since(t) < self.ev_interval {
                return false;
            }
        }
        self.last_ev = Some(now);
        true
    }
}

/// One progress line body: "4.2 GiB / 15.6 GiB (27%) · 1m 12s" — the total
/// and percent drop out when the estimate is unknown (count-up). u128 math:
/// the raw stream can pass a low estimate without overflowing.
fn fmt_tick(raw: u64, total: Option<u64>, took: Duration) -> String {
    let r = super::dryrun::human_bytes(raw);
    let denom = match total.filter(|t| *t > 0) {
        Some(t) => {
            let pct = ((raw as u128) * 100 / (t as u128)).min(u128::from(u64::MAX));
            format!("{} / {} ({}%)", r, super::dryrun::human_bytes(t), pct)
        }
        None => r,
    };
    format!("{denom} · {}", crate::runlog::hum_dur(took))
}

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

/// `zstd -dc <art> | btrfs receive <target>`, then the received-subvol
/// rename: btrfs-progs has NO `subvolume rename`, so the received copy is
/// moved to its captured name via an instant CoW snapshot + delete — the
/// Rust twin of the shell `keel_recv_rename` idiom (helpers.rs). The new
/// subvolume is identified by diffing `btrfs subvolume list` before/after,
/// robust even when the target top level already holds other subvolumes.
/// Multi-level target names (mnt/data) get their parent dirs created.
/// A received copy whose delete fails is kept as leftover with a WARN —
/// never abort the restore over it.
pub(super) fn run_btrfs(step: &Step, mp: &MultiProgress, ev: Option<&StepEvents>) -> Result<u64> {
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

/// `borg extract <repo>::<archive>` with cwd = target. borg extract has NO
/// `-C` (verified against borg 1.4.5 — it extracts into the cwd), so the
/// dry-run shows the `cd` shape and the runner sets `current_dir`.
/// Passphrase (Kyo 2026-12-15: env-only): BORG_PASSPHRASE / BORG_PASSCOMMAND
/// must already be in keel's environment — the child inherits them; keel
/// never prompts and never injects. Gated BEFORE the bar — a missing source
/// fails with a help message on the same stderr surface indicatif draws on.
pub(super) fn run_borg(step: &Step, mp: &MultiProgress, ev: Option<&StepEvents>) -> Result<u64> {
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

/// `rsync -aHAX --numeric-ids --no-i-r --whole-file --info=progress2 <mnt>/ <target>/` with a
/// byte-counted bar fed from rsync's own progress lines. The mount point is
/// read-only, so the restore only ADDS files — no --delete. On failure the
/// pass repeats WITHOUT `-X` (xattr failure — e.g. a live env whose kernel
/// has no SELinux LSM: security.selinux → EOPNOTSUPP, Kyo field report
/// 2026-12-17 — must not abort the restore; the first pass copied the data,
/// the retry is quick and only drops labels).
fn run_rsync_into(step: &Step, mnt: &Path, bar: &ProgressBar, ev: Option<&StepEvents>) -> Result<u64> {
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
    // Piped stdout (TUI child) draws no bar — LineProgress emits throttled
    // text lines fed from rsync's own --info=progress2 bytes (b1), or JSON
    // Progress events when attached (incr. 2).
    let mut lp = LineProgress::bytes(&step.name, "squashfs", finite);
    if let Some(e) = ev {
        lp = lp.with_events(e);
    }
    let (ok1, _err1, n1) = rsync_pass(bar, &mut lp, &src, &dst, &full)?;
    bar.set_message(format!("restoring {} (squashfs)", step.name));
    if ok1 {
        lp.finish(Some(n1));
        return Ok(n1);
    }
    eprintln!(
        "  note: rsync failed — retrying WITHOUT extended attributes (filesystem may not support SELinux labels; first-boot relabel will fix the root)"
    );
    let nox = ["-aHA", "--numeric-ids", "--no-i-r", "--whole-file", "--info=progress2"];
    let (ok2, err2, n2) = rsync_pass(bar, &mut lp, &src, &dst, &nox)?;
    if !ok2 {
        bail!("`rsync` from the mounted image failed: {err2}");
    }
    // The failed first pass still moved n1 bytes — the run total counts both.
    lp.finish(Some(n1 + n2));
    Ok(n1 + n2)
}

/// One rsync pass; drains the progress lines into the bar (and the piped
/// text lines). Returns (success, last error line seen on stderr, bytes
/// transferred — rsync's progress2 field 0 of the last update).
fn rsync_pass(
    bar: &ProgressBar,
    lp: &mut LineProgress,
    src: &str,
    dst: &str,
    args: &[&str],
) -> Result<(bool, String, u64)> {
    // --no-i-r: build the full file list BEFORE copying, so the progress2
    // total is known up front and the percentage never goes backwards (Kyo
    // field report 2026-12-17: incremental recursion discovers files
    // mid-copy → % fluctuates/drops).
    // Kyo 2026-12-23: every command that runs gets a log line.
    {
        let mut argv: Vec<&str> = vec!["rsync"];
        argv.extend_from_slice(args);
        argv.push(src);
        argv.push(dst);
        crate::runlog::cmd(&argv);
    }
    let mut rs = Command::new("rsync")
        .args(args)
        .arg(src)
        .arg(dst)
        // `--info=progress2` writes \r-separated updates to STDOUT (rsync
        // 3.5.2 verified on lab-pc 2026-12-19); real errors go to stderr.
        // BOTH pipes must be drained concurrently — a null'd stdout both
        // loses all progress and hides rsync's real error output, and an
        // unread pipe deadlocks the child once its buffer fills.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn rsync")?;
    // stderr drained in parallel (concurrent-drain rule: pipes-after-wait
    // deadlocks); kept as text for the failure message.
    let err_h = rs.stderr.take().expect("stderr piped");
    let err_task = std::thread::spawn(move || {
        let mut err_h = err_h;
        let mut s = String::new();
        let _ = err_h.read_to_string(&mut s);
        s
    });
    let out_h = rs.stdout.take().expect("stdout piped");
    let mut reader = std::io::BufReader::new(out_h);
    let mut chunk: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    let mut last_n: u64 = 0;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\r' || b == b'\n' {
                        // progress2 repaints one line with \r — split on
                        // BOTH so every repaint is a parseable update.
                        if let Ok(s) = std::str::from_utf8(&chunk) {
                            if let Some(pos) = parse_rsync_progress(s) {
                                bar.set_position(pos);
                                lp.tick(pos);
                                last_n = pos;
                            }
                        }
                        chunk.clear();
                    } else {
                        chunk.push(b);
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !chunk.is_empty() {
        if let Ok(s) = std::str::from_utf8(&chunk) {
            if let Some(pos) = parse_rsync_progress(s) {
                bar.set_position(pos);
                lp.tick(pos);
                last_n = pos;
            }
        }
    }
    let st = rs.wait().context("waiting for rsync")?;
    let err_text = err_task.join().unwrap_or_default();
    let last_err = err_text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();
    let err = if st.success() {
        String::new()
    } else if last_err.is_empty() {
        format!("exit {}", st.code().map(|c| c.to_string()).unwrap_or_default())
    } else {
        last_err
    };
    Ok((st.success(), err, last_n))
}

/// Parse rsync's `--info=progress2` update → the transferred-bytes field
/// (field 0). Grouping is LOCALE-dependent: en `8,388,608B`, de
/// `314.572.800B` (dot-grouped; the rate field then flips to comma
/// decimals — irrelevant, only field 0 is parsed). Byte counts are never
/// fractional, so stripping every `.`/`,` separator is unambiguous.
/// Non-progress chunks (blank) carry no leading number.
fn parse_rsync_progress(line: &str) -> Option<u64> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    let first = t.split_whitespace().next()?;
    let digits: String = first
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',' || *c == '.')
        .collect();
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
    let n: u64 = digits.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().ok()?;
    n.checked_mul(mult)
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

#[cfg(test)]
mod tests {
    use super::{parse_rsync_progress, pick_received_subvol, fmt_tick, LineProgress};
    use std::time::Duration;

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
        // de locale (lab-pc, rsync 3.5.2): dot-grouped bytes, comma-decimal rate
        assert_eq!(
            parse_rsync_progress("    314.572.800B 100%   1,36GB/s    0:00:00 (xfr#1, to-chk=0/2)"),
            Some(314_572_800)
        );
        assert_eq!(parse_rsync_progress("      32.768B   0%       0B/s    0:00:00"), Some(32768));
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

    // Increment 2 (2026-12-19): events mode — ticks become Progress/Note
    // on the sink, text lines are suppressed, finish() stays silent
    // (SourceDone carries the bytes).
    #[test]
    fn line_progress_events_mode_emits_and_suppresses_text() {
        use crate::plan::{EventArc, RunEvent};
        use super::StepEvents;
        let events: std::sync::Arc<std::sync::Mutex<Vec<RunEvent>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: EventArc = {
            let ev = events.clone();
            std::sync::Arc::new(std::sync::Mutex::new(move |e: &RunEvent| {
                ev.lock().unwrap().push(e.clone())
            }))
        };
        let ctx = StepEvents { sink, idx: 2 };
        let mut lp =
            LineProgress::with_interval("rootfs (tar)".into(), Some(100), true, Duration::from_secs(0));
        lp = lp.with_events(&ctx);
        lp.tick(40);
        lp.tick_text("borg: working");
        lp.finish(Some(40));
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 2, "{ev:?}");
        assert!(matches!(&ev[0], RunEvent::Progress { idx: 2, raw: 40, written: 40 }), "{:?}", ev[0]);
        assert!(matches!(&ev[1], RunEvent::Note(s) if s == "borg: working"), "{:?}", ev[1]);
    }

    // b1 (2026-12-19): piped-mode progress lines — format + throttle.
    #[test]
    fn fmt_tick_with_total() {
        let s = fmt_tick(
            4 * 1024 * 1024 * 1024,
            Some(16 * 1024 * 1024 * 1024),
            Duration::from_secs(72),
        );
        assert!(s.contains("4.0 GiB / 16.0 GiB (25%)"), "{s}");
        assert!(s.ends_with("· 1m 12s"), "{s}");
    }

    #[test]
    fn fmt_tick_count_up() {
        let s = fmt_tick(2048, None, Duration::from_secs(5));
        assert_eq!(s, "2.0 KiB · 5s");
    }

    #[test]
    fn fmt_tick_pct_no_overflow() {
        // raw far past the estimate must not overflow raw*100.
        let s = fmt_tick(u64::MAX, Some(1), Duration::from_secs(1));
        assert!(s.contains('('), "{s}");
    }

    #[test]
    fn line_progress_throttles() {
        let mut lp = LineProgress::with_interval(
            "x (tar)".into(),
            Some(100),
            true,
            Duration::from_secs(60),
        );
        assert!(lp.allow(), "first tick passes");
        assert!(!lp.allow(), "second tick within interval is throttled");
    }

    #[test]
    fn line_progress_tty_noop() {
        // TTY mode: tick/finish must not print (the bars draw) and not panic.
        let mut lp = LineProgress::with_interval(
            "x (tar)".into(),
            Some(100),
            false,
            Duration::from_millis(0),
        );
        lp.tick(50);
        lp.tick_text("whatever");
        lp.finish(Some(50));
    }
}