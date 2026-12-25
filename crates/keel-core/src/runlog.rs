//! Persistent run logs (Kyo, 2026-12-17): every `keel run` writes a
//! timestamped log with MORE detail than the screen shows, to two places:
//!
//!   1. the backed-up machine — `/var/log/keel/keel-<ts>.log` (one file per
//!      run; the 20 newest are kept, older ones pruned). Fallback when
//!      /var/log is not writable (non-root / read-only): the XDG state dir
//!      (`$XDG_STATE_HOME/keel/logs`, else `~/.local/state/keel/logs`).
//!   2. the destination day dir — `<day>/keel-backup-run.log` (capture)
//!      or `<day>/keel-restore-run.log` (restore), 0644 from birth, APPEND
//!      mode: several runs on the same day share the log, separated by a
//!      `=== keel run … ===` banner (the day dir is per local day, like the
//!      manifest it sits next to). Per-kind names: Kyo 2026-12-20 — one
//!      shared `keel-run.log` let the two run kinds overwrite each other.
//!
//! Content beyond the screen: UTC timestamps on every line, per-source
//! elapsed times, engine argv (borg), the plan-build/confirm/failure
//! decisions, and the full (unwrapped) event text. The high-frequency
//! `Progress` events are NOT logged (they exist on screen, by the second).
//!
//! Best effort everywhere: a log that cannot be opened or written never
//! fails a run (`.ok()`/`let _ =` throughout) — the backup is the product,
//! the log is the witness.
//!
//! The global `note()` seam lets engine code (e.g. `borg::run_borg`) record
//! detail lines without threading the log through every call site; it is a
//! no-op until a run initialises it (unit tests never do).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::plan::{emit, EventArc, RunEvent};

/// Per-run local logs kept in the log dir (newest first; older pruned).
const KEEP_LOCAL_LOGS: usize = 20;

/// The run's log: local file + (once the day dir is known) destination file.
pub struct RunLog {
    local: Option<File>,
    local_path: Option<PathBuf>,
    dest: Option<File>,
    dest_path: Option<PathBuf>,
    /// Destination log file name — `keel-backup-run.log` / `keel-restore-run.log`
    /// (Kyo 2026-12-20: the shared `keel-run.log` name let capture and
    /// restore runs overwrite each other's log in the same day dir).
    dest_name: String,
    banner: String,
    start: Instant,
    dry_run: bool,
    /// Per-source start instants — SourceStart records, SourceDone/SourceFail
    /// consumes for the elapsed line (info the screen never shows).
    src_start: HashMap<usize, Instant>,
}

/// Global handle for the `note()` seam (engine detail lines). The TUI can run
/// SEVERAL backups in ONE process (the already-root in-process `spawn_run`
/// path), so this is a REPLACEABLE slot, not a once-latch: every run points
/// `note()` at its own log. `None` outside a run (idle TUI parent, tests).
static GLOBAL: OnceLock<Mutex<Option<Arc<Mutex<RunLog>>>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Arc<Mutex<RunLog>>>> {
    GLOBAL.get_or_init(|| Mutex::new(None))
}

/// Install (or replace) the run log as the global `note()` target.
pub(crate) fn init_global(log: Arc<Mutex<RunLog>>) {
    if let Ok(mut g) = slot().lock() {
        *g = Some(log);
    }
}

/// Open a run log, point the global `note()` seam at it, and hand back the
/// Arc for sink wrapping. Shared by the CLI (`cmd_run`) AND the TUI's
/// in-process run (`spawn_run`) so EVERY invocation path persists logs — the
/// TUI's already-root path used to bypass `cmd_run` entirely and log nothing
/// (Kyo field report, 2026-12-17).
pub fn begin(
    profile: Option<&Path>,
    dry_run: bool,
    json_events: bool,
    dest_name: &str,
) -> Arc<Mutex<RunLog>> {
    let log = Arc::new(Mutex::new(RunLog::open(profile, dry_run, json_events, dest_name)));
    init_global(log.clone());
    log
}

/// Engine-side detail line (no event semantics): goes to whichever log
/// files exist. No-op when no run log is installed (tests, idle TUI).
pub fn note(s: &str) {
    // Clone the Arc out under the slot lock, drop that lock, THEN touch the
    // RunLog — lock order is always slot → runlog, never the reverse.
    let log = slot().lock().ok().and_then(|g| (*g).clone());
    if let Some(l) = log {
        if let Ok(mut l) = l.lock() {
            l.note(s);
        }
    }
}

/// Command-level log line (Kyo 2026-12-23: "make it so every single command
/// ran is also logged"). One line per external command, argv quoted so it
/// survives copy-paste into a shell. No-op when no run log is installed.
pub fn cmd(argv: &[&str]) {
    let q: Vec<String> = argv.iter().map(|a| shell_quote(a)).collect();
    note(&format!("cmd: {}", q.join(" ")));
}

/// Minimal POSIX shell quoting: plain tokens stay bare, everything else
/// gets single-quoted (embedded quotes via the '\"' '\"' idiom).
fn shell_quote(a: &str) -> String {
    if !a.is_empty()
        && a.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-:=@%+,".contains(c))
    {
        return a.to_string();
    }
    format!("'{}'", a.replace('\'', "'\\''"))
}

impl RunLog {
    /// Open the local log and write the banner. `profile` is the profile
    /// path as loaded (for the banner only). Never fails: on any I/O error
    /// the RunLog degrades to an in-memory no-op (plus a note attempt).
    pub fn open(
        profile: Option<&Path>,
        dry_run: bool,
        json_events: bool,
        dest_name: &str,
    ) -> RunLog {
        let banner = build_banner(profile, dry_run, json_events);
        let mut log = RunLog {
            local: None,
            local_path: None,
            dest: None,
            dest_path: None,
            dest_name: dest_name.to_string(),
            banner,
            start: Instant::now(),
            dry_run,
            src_start: HashMap::new(),
        };
        if let Some(dir) = local_dir() {
            if fs::create_dir_all(&dir).is_ok() {
                let path = dir.join(format!("keel-{}.log", crate::engine::ts_utc()));
                match OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                {
                    Ok(mut f) => {
                        let _ = writeln!(f, "{}", log.banner.clone());
                        let _ = f.flush();
                        log.local = Some(f);
                        log.local_path = Some(path);
                    }
                    Err(_) => {}
                }
                // Retention AFTER the new file exists: keep the newest
                // KEEP_LOCAL_LOGS (names carry the UTC ts → lexical order is
                // chronological). Only keel's own files are ever touched.
                prune_old_logs(&dir);
            }
        }
        log
    }

    /// Open (once) the destination copy `<day>/<dest_name>` (per run kind:
    /// `keel-backup-run.log` / `keel-restore-run.log` — Kyo 2026-12-20,
    /// one shared name let capture and restore overwrite each other).
    /// Triggered by the DayDir event; dry runs never touch the
    /// destination. 0644 from birth — the log carries paths/notes, no
    /// secrets, and Kyo needs to READ it from the backup SSD after a
    /// live-env run (root-owned 0600 was unreadable to him: "I STILL see
    /// no log anywhere"). Append mode: same-day runs share the file,
    /// banner-separated.
    ///
    /// Kyo 2026-12-19: the failure is RETURNED (never fatal — a missing
    /// dest log never fails a run), but no longer silent: a restore from a
    /// read-only source mount (keel's discover auto-mounts ro) used to
    /// leave NO log anywhere persistent with no hint why. Callers surface
    /// the error (the restore CLI prints a warning line).
    pub(crate) fn open_dest(&mut self, day: &Path) -> Result<(), String> {
        if self.dest.is_some() {
            return Ok(());
        }
        let path = day.join(&self.dest_name);
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o644);
        }
        match opts.open(&path) {
            Ok(mut f) => {
                // mode() only applies at CREATE time — bump files an
                // older keel left at 0600 so they stay readable.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
                }
                let sep = format!(
                    "\n=== keel run — {} (pid {}) ===\n{}\n",
                    ts(),
                    std::process::id(),
                    self.banner.clone()
                );
                let _ = f.write_all(sep.as_bytes());
                let _ = f.flush();
                self.dest = Some(f);
                self.dest_path = Some(path);
                Ok(())
            }
            Err(e) => Err(format!("{}: {e}", path.display()))
        }
    }

    /// One event → one timestamped line in both files. `Progress` events
    /// are skipped (chatty by design; they live on screen, not in the log).
    /// `DayDir` opens the destination copy; `Done` appends the finish line.
    pub(crate) fn log_event(&mut self, e: &RunEvent) {
        if let RunEvent::DayDir(day) = e {
            if !self.dry_run {
                // Best effort here (the explicit restore-path call already
                // surfaced any failure); a retry on a read-only mount just
                // fails again, silently.
                let _ = self.open_dest(Path::new(day));
            }
        }
        let Some(body) = fmt_event(e) else { return };
        // Per-source elapsed (start → done/fail): screen never shows it.
        let extra = match e {
            RunEvent::SourceStart { idx, .. } => {
                self.src_start.insert(*idx, Instant::now());
                String::new()
            }
            RunEvent::SourceDone { idx, .. } | RunEvent::SourceFail { idx, .. } => {
                match self.src_start.remove(idx) {
                    Some(t) => format!(" · elapsed {}", hum_dur(t.elapsed())),
                    None => String::new(),
                }
            }
            _ => String::new(),
        };
        self.write_line(&format!("[{}] {body}{extra}", ts()));
        if matches!(e, RunEvent::Done) {
            let took = hum_dur(self.start.elapsed());
            let lp = self
                .local_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(none)".into());
            let dp = self
                .dest_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "(none)".into());
            self.write_line(&format!(
                "[{}] FINISH run took {took} · local log: {lp} · dest log: {dp}",
                ts()
            ));
        }
    }

    /// The two log file paths (local first, dest second) — for the
    /// "where is my log" visibility note (Kyo 2026-12-19: a restore run
    /// left no log ANYWHERE he could find; the paths now ride the event
    /// stream into the TUI log panel so they are impossible to miss).
    pub fn paths(&self) -> (Option<&Path>, Option<&Path>) {
        (self.local_path.as_deref(), self.dest_path.as_deref())
    }

    /// Non-event detail line (engine argv, prompt decisions, failures).
    pub fn note(&mut self, s: &str) {
        let line = format!("[{}] · {s}", ts());
        if let Some(f) = self.local.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
        if let Some(f) = self.dest.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }

    fn write_line(&mut self, line: &str) {
        if let Some(f) = self.local.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
        if let Some(f) = self.dest.as_mut() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }
}

/// Wrap a pipeline sink so every event is logged BEFORE it reaches the
/// screen. The backup pipeline itself (plan::run) stays log-unaware: CLI,
/// TUI-elevated child and tests all get logging by wrapping their sink.
pub fn wrap(sink: EventArc, log: Arc<Mutex<RunLog>>) -> EventArc {
    Arc::new(Mutex::new(move |e: &RunEvent| {
        if let Ok(mut l) = log.lock() {
            l.log_event(e);
        }
        emit(&sink, e);
    }))
}

// ---------------------------------------------------------------------------
// formatting
// ---------------------------------------------------------------------------

/// UTC stamp `YYYY-MM-DD HH:MM:SSZ` — keel artifacts (archive names,
/// manifests) are UTC; the log matches them so lines cross-reference.
fn ts() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = crate::engine::civil(secs);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}Z")
}

/// Event → log line body. `None` = not logged (Progress: per-second noise).
fn fmt_event(e: &RunEvent) -> Option<String> {
    let body = match e {
        RunEvent::Note(s) => format!("NOTE     {s}"),
        RunEvent::Destination(s) => format!("DEST     {s}"),
        RunEvent::DayDir(s) => format!("DAYDIR   {s}"),
        RunEvent::Sizing { done, total } => format!("SIZING   {done}/{total} sources sized"),
        RunEvent::SourceStart { idx, label, engine, out_rel } => {
            format!("START    [{idx}] {label} → {out_rel} ({engine})")
        }
        RunEvent::Progress { .. } => return None,
        RunEvent::SourceTotal { idx, total } => match total {
            Some(t) => format!("ESTIMATE [{idx}] {t} B raw estimated"),
            None => format!("ESTIMATE [{idx}] count-up (no estimate)"),
        },
        RunEvent::SourceOk { idx, engine, note } => format!("OK       [{idx}] {engine}: {note}"),
        RunEvent::SourceFail { idx, err } => format!("FAIL     [{idx}] {err}"),
        RunEvent::SourceDone { idx, raw, written } => {
            format!("SRCDONE  [{idx}] {raw} B raw → {written} B written")
        }
        RunEvent::Manifest(s) => format!("MANIFEST {s}"),
        RunEvent::Retained(s) => format!("RETAIN   {s}"),
        RunEvent::Done => "FINISH   run complete".to_string(),
    };
    Some(body)
}

pub(crate) fn hum_dur(el: Duration) -> String {
    let s = el.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    }
}

fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

fn build_banner(profile: Option<&Path>, dry_run: bool, json_events: bool) -> String {
    let argv: Vec<String> = std::env::args().collect();
    format!(
        "=== keel run log — all timestamps UTC ===\n\
         start:   {}\n\
         keel:    {} · pid {}\n\
         argv:    {}\n\
         uid:     {} · host: {}\n\
         profile: {}\n\
         mode:    dry-run={dry_run} json-events={json_events}",
        ts(),
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        argv.join(" "),
        crate::detect::euid(),
        hostname(),
        profile
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(auto-picked)".into()),
    )
}

// ---------------------------------------------------------------------------
// local log dir + retention
// ---------------------------------------------------------------------------

/// `/var/log/keel` first (FHS; `keel run` requires root anyway), then the
/// XDG state dir fallback for non-root / read-only-/var contexts.
fn local_dir() -> Option<PathBuf> {
    let v = PathBuf::from("/var/log/keel");
    if fs::create_dir_all(&v).is_ok() {
        return Some(v);
    }
    if let Ok(x) = std::env::var("XDG_STATE_HOME") {
        if !x.is_empty() {
            return Some(PathBuf::from(x).join("keel").join("logs"));
        }
    }
    if let Ok(h) = std::env::var("HOME") {
        if !h.is_empty() {
            return Some(PathBuf::from(h).join(".local").join("state").join("keel").join("logs"));
        }
    }
    None
}

/// Delete the oldest `keel-*.log` files beyond `KEEP_LOCAL_LOGS`. Only
/// keel's own timestamped files match; best effort, never fatal.
fn prune_old_logs(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut logs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| {
                    n.starts_with("keel-") && n.ends_with(".log") && n.len() == "keel-.log".len() + 19
                })
        })
        .collect();
    if logs.len() <= KEEP_LOCAL_LOGS {
        return;
    }
    logs.sort(); // keel-YYYY-MM-DD-HH-MM-SS.log → lexical = chronological
    let excess = logs.len() - KEEP_LOCAL_LOGS;
    for p in logs.iter().take(excess) {
        let _ = fs::remove_file(p);
    }
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap_or_default()
    }

    #[test]
    fn fmt_event_basics() {
        assert!(fmt_event(&RunEvent::Progress { idx: 0, raw: 1, written: 2 }).is_none(), "Progress must not be logged");
        let s = fmt_event(&RunEvent::Note("hello".into())).unwrap();
        assert!(s.contains("NOTE") && s.contains("hello"));
        let s = fmt_event(&RunEvent::SourceStart { idx: 2, label: "/home".into(), engine: "tar".into(), out_rel: "home/home.tar.zst".into() }).unwrap();
        assert!(s.contains("[2]") && s.contains("/home") && s.contains("home/home.tar.zst") && s.contains("tar"));
        assert!(fmt_event(&RunEvent::Done).unwrap().contains("run complete"));
    }

    #[test]
    fn ts_format() {
        let t = ts();
        assert_eq!(t.len(), 20, "YYYY-MM-DD HH:MM:SSZ, got {t}");
        assert!(t.ends_with('Z'));
    }

    #[test]
    fn events_land_in_both_files_and_dest_opens_on_daydir() {
        let tmp = std::env::temp_dir().join(format!("keel-runlog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let day = tmp.join("2026-12-17");
        fs::create_dir_all(&day).unwrap();

        // Direct construction (bypasses /var/log): local = None is fine,
        // the dest side is what this test exercises.
        let mut log = RunLog {
            local: None,
            local_path: None,
            dest: None,
            dest_path: None,
            dest_name: "keel-backup-run.log".into(),
            banner: "BANNER".into(),
            start: Instant::now(),
            dry_run: false,
            src_start: HashMap::new(),
        };
        log.log_event(&RunEvent::DayDir(day.display().to_string()));
        log.log_event(&RunEvent::Note("first line".into()));
        log.log_event(&RunEvent::SourceStart { idx: 0, label: "/".into(), engine: "btrfs-send".into(), out_rel: "os/rootfs.zst".into() });
        log.log_event(&RunEvent::SourceDone { idx: 0, raw: 10, written: 5 });
        log.log_event(&RunEvent::Done);

        let dest = day.join("keel-backup-run.log");
        assert!(dest.is_file(), "dest log created on DayDir");
        #[cfg(unix)]
        {
            let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644, "dest log readable from birth (Kyo 2026-12-20), got {mode:o}");
        }
        let body = read(&dest);
        assert!(body.contains("=== keel run —"), "run banner separator");
        assert!(body.contains("BANNER"));
        assert!(body.contains("NOTE     first line"));
        assert!(body.contains("elapsed"), "SourceDone carries the elapsed line");
        assert!(!body.contains("Progress"));
        assert!(body.contains("FINISH   run complete"));
        assert!(body.contains("FINISH run took"), "finish summary line");
        // Append semantics: a second "run" on the same day adds, not replaces.
        let _ = log.open_dest(&day); // no-op: dest already open
        drop(log);
        let mut log2 = RunLog {
            local: None, local_path: None, dest: None, dest_path: None,
            dest_name: "keel-backup-run.log".into(),
            banner: "BANNER2".into(), start: Instant::now(), dry_run: false,
            src_start: HashMap::new(),
        };
        let _ = log2.open_dest(&day);
        log2.log_event(&RunEvent::Note("second run".into()));
        let body = read(&dest);
        assert!(body.contains("BANNER") && body.contains("BANNER2"), "same-day runs append");
        assert!(body.contains("first line") && body.contains("second run"));

        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn dry_run_never_touches_destination() {
        let tmp = std::env::temp_dir().join(format!("keel-runlog-dry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mut log = RunLog {
            local: None, local_path: None, dest: None, dest_path: None,
            dest_name: "keel-backup-run.log".into(),
            banner: "B".into(), start: Instant::now(), dry_run: true,
            src_start: HashMap::new(),
        };
        log.log_event(&RunEvent::DayDir(tmp.display().to_string()));
        assert!(!tmp.join("keel-backup-run.log").exists(), "dry run writes nothing to the destination");
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn wrap_logs_and_forwards() {
        let tmp = std::env::temp_dir().join(format!("keel-runlog-wrap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        // Collector sink: records every event it receives.
        let collector: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let c2 = collector.clone();
        let sink: EventArc = Arc::new(Mutex::new(move |e: &RunEvent| {
            if let Ok(mut v) = c2.lock() {
                v.push(format!("{e:?}"));
            }
        }));
        let log = Arc::new(Mutex::new(RunLog {
            local: None, local_path: None, dest: None, dest_path: None,
            dest_name: "keel-backup-run.log".into(),
            banner: "B".into(), start: Instant::now(), dry_run: false,
            src_start: HashMap::new(),
        }));
        let wrapped = wrap(sink, log.clone());
        emit(&wrapped, &RunEvent::Note("via wrap".into()));
        emit(&wrapped, &RunEvent::Progress { idx: 0, raw: 1, written: 1 });
        let v = collector.lock().unwrap();
        assert_eq!(v.len(), 2, "sink sees every event, logged or not");
        assert!(v[0].contains("via wrap"));
    }

    #[test]
    fn retention_prunes_old_logs() {
        let dir = std::env::temp_dir().join(format!("keel-runlog-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 25 fake old logs + 1 within KEEP_LOCAL_LOGS budget.
        for i in 0..25 {
            let name = format!("keel-2026-12-{i:02}-00-00-00.log");
            fs::write(dir.join(name), b"x").unwrap();
        }
        fs::write(dir.join("not-a-keel-log.txt"), b"x").unwrap();
        prune_old_logs(&dir);
        let left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(left.contains(&"not-a-keel-log.txt".to_string()), "foreign files untouched");
        let logs: Vec<&String> = left.iter().filter(|n| n.starts_with("keel-")).collect();
        assert_eq!(logs.len(), KEEP_LOCAL_LOGS, "pruned to budget, got {}", logs.len());
        assert!(!left.contains(&"keel-2026-12-00-00-00-00.log".to_string()), "oldest gone");
        assert!(left.contains(&"keel-2026-12-24-00-00-00.log".to_string()), "newest kept");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn note_follows_the_latest_initialized_log() {
        // The TUI can run several backups in ONE process (already-root
        // in-process path), so init_global must REPLACE, not latch —
        // otherwise run #2's engine notes leak into run #1's log file.
        let tmp = std::env::temp_dir().join(format!("keel-runlog-note-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let mk = |name: &str| {
            let f = fs::File::create(tmp.join(name)).unwrap();
            Arc::new(Mutex::new(RunLog {
                local: Some(f),
                local_path: None,
                dest: None,
                dest_path: None,
                dest_name: "keel-backup-run.log".into(),
                banner: "B".into(),
                start: Instant::now(),
                dry_run: false,
                src_start: HashMap::new(),
            }))
        };
        let l1 = mk("one.log");
        let l2 = mk("two.log");
        init_global(l1.clone());
        note("first");
        init_global(l2.clone()); // re-init = a second run in the same process
        note("second");
        let one = read(&tmp.join("one.log"));
        let two = read(&tmp.join("two.log"));
        assert!(one.contains("first"), "run #1 note landed in log #1");
        assert!(!one.contains("second"), "run #2 note must NOT leak into log #1");
        assert!(two.contains("second"), "after re-init, notes land in log #2");
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn hum_dur_bands() {
        assert_eq!(hum_dur(Duration::from_secs(9)), "9s");
        assert_eq!(hum_dur(Duration::from_secs(83)), "1m 23s");
        assert_eq!(hum_dur(Duration::from_secs(3725)), "1h 02m");
    }

    #[test]
    fn shell_quote_keeps_plain_bare_and_quotes_everything_else() {
        // Plain tokens (paths, flags, numbers) stay unquoted for readability.
        assert_eq!(shell_quote("mount"), "mount");
        assert_eq!(shell_quote("-o"), "-o");
        assert_eq!(shell_quote("subvolid=5"), "subvolid=5");
        assert_eq!(shell_quote("/dev/nvme0n1p1"), "/dev/nvme0n1p1");
        assert_eq!(shell_quote("123"), "123");
        // Whitespace / shell metacharacters force single quotes.
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("$(rm)"), "'$(rm)'");
    }

    #[test]
    fn cmd_writes_a_single_quoted_argv_line() {
        let tmp = std::env::temp_dir().join(format!("keel-cmd-test-{}", std::process::id()));
        fs::create_dir_all(&tmp).ok();
        let log = tmp.join("cmd.log");
        let l = Arc::new(Mutex::new(RunLog {
            local: Some(fs::File::create(&log).unwrap()),
            local_path: None,
            dest: None,
            dest_path: None,
            dest_name: "cmd.log".into(),
            banner: "B".into(),
            start: Instant::now(),
            dry_run: false,
            src_start: HashMap::new(),
        }));
        init_global(l);
        cmd(&["mount", "-o", "subvolid=5", "/dev/sda1", "/mnt/x y"]);
        let body = read(&log);
        assert!(body.contains("cmd: mount -o subvolid=5 /dev/sda1 '/mnt/x y'"), "got: {body}");
        fs::remove_dir_all(&tmp).ok();
    }
}
