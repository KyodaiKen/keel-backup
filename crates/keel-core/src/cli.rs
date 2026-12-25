//! keel-core CLI surface — the clap `Cli`/`Cmd` types and the command
//! dispatch shared by both binaries (`keel` and `keel-cli`).
//!
//! The TUI front door is NOT here: the [`Cmd::Tui`] token is a placeholder
//! (clap has no subcommand merging) — the `keel` binary intercepts it and
//! calls `keel-tui` directly; `keel-cli` intercepts it with a usage error
//! (and hides it from its help via [`parse_headless`], matching the old
//! feature-gated behavior).

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use crate::plan::{EventArc, RunEvent};
use crate::{detect, engine, plan, profile, progress, restore, runlog, suggest};

#[derive(Parser)]
#[command(
    name = "keel",
    version,
    about = "Profile-driven, distro-agnostic, bare-metal-capable system backups"
)]
pub struct Cli {
    /// Profile file path, or a name (looked up under ~/.config/keel/profiles/).
    #[arg(long, global = true, value_name = "PROFILE")]
    pub profile: Option<String>,

    #[command(subcommand)]
    pub cmd: Option<Cmd>,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Show detected capabilities: what could back up here, and why the rest is hidden
    Doctor,
    /// Print a starting profile YAML for this host (fill in the destination)
    Suggest {
        /// Stamp the destination with the backup drive's filesystem UUID:
        /// a block device (/dev/sdX1, whole disks fall back to their
        /// partitions), a mounted path, or an existing UUID. Resolved
        /// root-free via /dev/disk/by-uuid — no blkid, no volatile names.
        #[arg(long, value_name = "DEVICE|PATH|UUID")]
        dest: Option<String>,
    },
    /// Show the backup plan for the profile (no writes)
    Plan,
    /// Run the backup (sudo keel run)
    Run {
        /// Verify destination, plan and permissions — but write nothing
        #[arg(long)]
        dry_run: bool,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
        /// Machine mode (#11): one JSON RunEvent per line on stdout and
        /// nothing else — consumed by the TUI's elevated run. Implies --yes.
        #[arg(long)]
        json_events: bool,
    },
    /// Interactive TUI
    ///
    /// The keel (TUI) binary's front door: bare `keel` or `keel tui` runs
    /// keel-tui. keel-core never launches it (the TUI is a separate crate);
    /// keel-cli intercepts this variant and prints its usage error instead
    /// (and [`parse_headless`] hides it from keel-cli's help).
    Tui,
    /// Restore one backup day — write a self-contained RESTORE.sh (default),
    /// or plan + execute natively (--native); --scan lists the day dirs
    /// under a backup root instead
    Restore {
        /// List the backup days under a backup root (P9 day scan — the
        /// ISO front door: on a live image there is no cwd day dir, so
        /// point this at the backup SSD's mount and keel lists every day
        /// dir it finds, newest first). Lists and exits; no other restore
        /// flag may be combined with it.
        #[arg(long, value_name = "ROOT")]
        scan: Option<std::path::PathBuf>,
        /// e1: FIND the backup roots automatically — scan the mounted
        /// filesystems for day dirs AND (as root) auto-mount unmounted
        /// backup-device partitions read-only, then list every day dir
        /// found, newest first. Lists and exits (the auto-mounts are torn
        /// down on exit — Q③); no other restore flag may ride along.
        #[arg(long)]
        discover: bool,
        /// Day dir (…/YYYY-MM-DD) — or its manifest.yaml — or any dir inside it
        #[arg(long)]
        day: Option<std::path::PathBuf>,
        /// Output path (default: <daydir>/RESTORE.sh) — script mode only
        #[arg(long, short = 'o')]
        out: Option<std::path::PathBuf>,
        /// Explicit script generation (the default mode; alias for symmetry)
        #[arg(long)]
        emit_script: bool,
        /// Native restore: print the per-source plan, then run it — all
        /// five engines execute natively (tar/plain/squashfs/btrfs receive/
        /// borg extract; borg secrets come from the profile's env_file —
        /// loaded automatically (or via --profile) — or from
        /// BORG_PASSPHRASE/BORG_PASSCOMMAND in the environment; keel does
        /// not prompt).
        /// Without root, steps whose target you can't write are gracefully
        /// skipped (warned before the confirm prompt, shown as ⊘ at runtime)
        /// and the rest still runs if you wish.
        #[arg(long)]
        native: bool,
        /// Native: restore every source into this dir (overrides the
        /// manifest's captured paths)
        #[arg(long, value_name = "DIR")]
        target_dir: Option<std::path::PathBuf>,
        /// Native: only this source — 1-based index or exact name
        #[arg(long, value_name = "N|NAME")]
        source: Option<String>,
        /// Native: only this method engine for --source (btrfs-send,
        /// squashfs, tar, borg, plain)
        #[arg(long, value_name = "ENGINE")]
        method: Option<String>,
        /// Native: a per-source selection file (JSON) — the TUI restore tab
        /// writes one listing exactly which sources restore with which
        /// method/target. Mutually exclusive with --source/--method/
        /// --target-dir. The child reads it once, then deletes it.
        #[arg(long, value_name = "FILE")]
        selection: Option<std::path::PathBuf>,
        /// Native: bare-metal provisioning mode — wipe <DISK>, recreate the
        /// captured GPT layout (original partition GUIDs), mkfs with the
        /// captured labels + UUID stamps + the btrfs subvolume layout
        /// (stages a+b+c), then stop. Content re-targeting is the separate
        /// --content step. DESTRUCTIVE — the confirmation asks you to type
        /// the disk name (--yes skips).
        #[arg(long, value_name = "DISK")]
        disk: Option<std::path::PathBuf>,
        /// Native: bare-metal content re-targeting (stage d) — mount the
        /// captured partitions of the provisioned <DISK> and restore every
        /// source into them (the engine pipeline of --target-dir, with the
        /// targets re-pointed at the fresh mounts). Run AFTER --disk.
        #[arg(long, value_name = "DISK")]
        content: Option<std::path::PathBuf>,
        /// Native: bare-metal post-provisioning (stage e) — mount the
        /// restored root + boot/ESP partitions of <DISK>, rebuild the
        /// initramfs and boot config inside the restored system (chroot),
        /// queue the SELinux relabel. Run AFTER --content.
        #[arg(long, value_name = "DISK")]
        finalize: Option<std::path::PathBuf>,
        /// Native: the WHOLE bare-metal pipeline at <DISK> — provision
        /// (stages a–c) → content (d) → finalize (e+f), in one invocation.
        /// The TUI/ISO front-door command; --selection applies the
        /// per-source checkboxes to the content stage.
        #[arg(long, value_name = "DISK")]
        baremetal: Option<std::path::PathBuf>,
        /// Native: skip the confirmation prompt and execute immediately
        #[arg(short = 'y', long)]
        yes: bool,
        /// Native machine mode (increment 2): one JSON RunEvent per line on
        /// stdout and nothing else — same protocol as `keel run
        /// --json-events`; the TUI's restore child consumes this and draws
        /// the progress bars (capture parity). Implies --yes. Plain native
        /// restores only — the bare-metal stages still stream text.
        #[arg(long)]
        json_events: bool,
    },
}

/// Parse the command line (the `keel` binary's entry — `tui` is listed
/// in its help, as it was in the old feature-gated full build).
pub fn parse() -> Cli {
    Cli::parse()
}

/// Parse the command line for `keel-cli`: same grammar, but the `tui`
/// subcommand is hidden from `--help` — this binary refuses it anyway
/// (usage error, exit 2), and the old feature-gated headless build never
/// listed it either.
pub fn parse_headless() -> Cli {
    let cmd = <Cli as CommandFactory>::command()
        .mut_subcommand("tui", |sc| sc.hide(true));
    let matches = cmd.get_matches();
    // get_matches() already validated everything (required args, value
    // shapes, help/version), so the conversion cannot fail.
    Cli::from_arg_matches(&matches).expect("validated by get_matches")
}

/// Run one parsed subcommand. A bare invocation (no subcommand) is the
/// TUI's job in the `keel` binary and a usage error in `keel-cli` — core
/// never launches the TUI, so both binaries intercept [`Cmd::Tui`]
/// before reaching here (the arm below is the defensive backstop).
pub fn dispatch(profile: Option<&str>, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Tui => bail!("the interactive TUI lives in the keel binary, not this one"),
        Cmd::Doctor => cmd_doctor(),
        Cmd::Suggest { dest } => cmd_suggest(dest.as_deref()),
        Cmd::Plan => cmd_plan(profile),
        Cmd::Run { dry_run, yes, json_events } => {
            cmd_run(profile, dry_run, yes, json_events)
        }
        Cmd::Restore { scan, discover, day, out, emit_script, native, target_dir, source, method, selection, disk, content, finalize, baremetal, yes, json_events } => {
            restore::cli::cmd_restore(&restore::cli::RestoreArgs {
                profile,
                scan: scan.as_deref(),
                discover,
                day: day.as_deref(),
                out: out.as_deref(),
                emit_script,
                native,
                target_dir: target_dir.as_deref(),
                source: source.as_deref(),
                method: method.as_deref(),
                selection: selection.as_deref(),
                disk: disk.as_deref(),
                content: content.as_deref(),
                finalize: finalize.as_deref(),
                baremetal: baremetal.as_deref(),
                yes,
                json_events,
            })
        }
    }
}
fn cmd_doctor() -> Result<()> {
    let caps = detect::registry();
    println!("keel doctor — capabilities on this system\n");
    for c in &caps {
        let mark = if c.applicable { "+" } else { "-" };
        let state = if c.applicable {
            if c.implemented { "ready" } else { "detected — no engine yet" }
        } else {
            "hidden"
        };
        println!("{mark} {:<14} {}", c.title, state);
        println!("    why: {}", c.reason);
        for e in &c.evidence {
            println!("    · {e}");
        }
    }
    // Swap awareness (#4): show what suggest/run will exclude.
    let swap = crate::swap::all_known();
    if swap.is_empty() {
        println!("\nSwap awareness: no swap sources detected.");
    } else {
        println!("\nSwap awareness: {} path(s) detected — `suggest` never offers them,", swap.len());
        println!("and the run skips nested targets whose tree holds active swap:");
        for s in &swap {
            println!("    · {s}");
        }
    }
    // Bare-metal companion check (#6): a root backup without a GPT dump
    // can't recreate the partition table on a fresh disk.
    if let Ok((_pp, prof)) = crate::profile::load(None) {
        if crate::profile::root_source_without_gpt(&prof) {
            println!("\n⚠ profile backs up / but has no `kind: gpt` source — the generated");
            println!("  RESTORE.sh needs the GPT dump to rebuild the partition table. Add:");
            println!("    - kind: gpt");
        }
    }
    println!("\nTip: the TUI (bare `keel`) shows only the applicable entries in the dropdown;\npress `i` there (or see above) for why the rest are hidden.");
    Ok(())
}

fn cmd_suggest(dest: Option<&str>) -> Result<()> {
    // Generation lives in suggest.rs so the TUI onboarding (#14) seeds from
    // the exact same code path; this wrapper only prints.
    let s = suggest::generate(dest)?;
    print!("{}", s.yaml);
    for n in &s.notes {
        eprintln!("{n}");
    }
    Ok(())
}

fn cmd_plan(profile_ref: Option<&str>) -> Result<()> {
    let (pp, prof) = profile::load(profile_ref)?;
    let p = plan::build_plan(&pp, &prof)?;
    println!("profile    : {} ({})", p.profile_name, pp.display());
    println!("destination: {}", p.destination);
    println!("day dir    : {}", p.day_dir.display());
    println!();
    for it in &p.items {
        for m in &it.methods {
            match m.kind {
                plan::MethodKind::Btrfs => println!("  {}/{}  ←  {}  [btrfs-send]", it.category, it.name, it.source.as_str()),
                plan::MethodKind::Tar => println!("  {}/{}  ←  {}  [tar+zstd]", it.category, it.name, it.source.as_str()),
                plan::MethodKind::Borg => {
                    let repo = prof.methods.borg.as_ref()
                        .map(|b| b.repo.display().to_string())
                        .unwrap_or_else(|| "<repo>".into());
                    println!("  {}  ←  {}  [borg → {}::{}]", it.name, it.source.as_str(), repo, m.artifact);
                }
                plan::MethodKind::Squashfs => println!("  {}/{}  ←  {}  [squashfs]", it.category, it.name, it.source.as_str()),
                plan::MethodKind::Plain => println!("  {}/{}  ←  {}  [plain files]", it.category, it.name, it.source.as_str()),
            }
        }
        // P10b: exclude patterns that won't take effect for the selected methods.
        for w in plan::exclude_warnings(&it.excludes, &it.methods) {
            println!("    ⚠ {}", w.replace('\n', " "));
        }
    }
    if !p.skipped.is_empty() {
        println!();
        println!("skipped (inactive — set `active: true` on the source to back it up):");
        for it in &p.skipped {
            println!("  {}  ←  {}  [inactive]", it.category, it.source);
        }
    }
    println!("\nRun it with: sudo keel run");
    Ok(())
}

fn cmd_run(profile_ref: Option<&str>, dry_run: bool, yes: bool, json_events: bool) -> Result<()> {
    // UX1: mount_destination can ADOPT an already-mounted destination and
    // rewrite mount_point — the profile must stay mutable through the run.
    let (pp, mut prof) = profile::load(profile_ref)?;

    // Persistent run log (Kyo, 2026-12-17): /var/log/keel on THIS machine +
    // <day>/keel-backup-run.log on the destination (per-kind name, Kyo
    // 2026-12-20). The screen sinks get wrapped below; the global note()
    // seam carries engine detail (borg argv) and failure lines. Best
    // effort — never fails a run.
    let runlog = runlog::begin(Some(pp.as_path()), dry_run, json_events, "keel-backup-run.log");

    // #02: nothing referenced + no default profile → keel auto-picked the
    // most recently modified named profile. Make that visible (stderr only —
    // the JSON stdout channel stays clean for the TUI's event parser).
    if profile_ref.is_none()
        && std::env::var("KEEL_PROFILE").is_err()
        && pp
            .parent()
            .and_then(|d| d.file_name())
            .is_some_and(|n| n == "profiles")
    {
        let name = pp
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| pp.display().to_string());
        eprintln!(
            "keel: no default profile — using '{name}' (most recently modified; \
             pick another with --profile or the TUI picker)"
        );
    }

    // #13: snapshot safety net — single-run lock (the startup sweep must never
    // touch a RUNNING keel's snapshots), SIGINT handler (SnapGuard's Drop never
    // runs on a signal-style death), and the startup sweep of stale `.keel-*`
    // snapshots. All skipped on --dry-run (it creates no snapshots).
    //
    // This runs BEFORE build_plan on purpose (Kyo field round 2026-12-17, #6):
    // a plan-build failure (e.g. a borg misconfig) used to return before the
    // sweep ever ran, so leftovers from an interrupted run survived every
    // later attempt. Parents are derived straight from the profile sources —
    // snapshots are siblings of their source tree (send::snapshot_dest).
    let _run_lock = if dry_run {
        None
    } else {
        let lock = engine::cleanup::RunLock::acquire()?;
        engine::cleanup::install_interrupt_handler()?;
        let mut parents: Vec<std::path::PathBuf> = Vec::new();
        for spec in &prof.sources {
            if let profile::SourceSpec::Tree { path, .. } = spec {
                let parent = path
                    .parent()
                    .filter(|x| !x.as_os_str().is_empty())
                    .unwrap_or(std::path::Path::new("/"));
                parents.push(parent.to_path_buf());
            }
        }
        let (n, failed) = engine::cleanup::sweep_stale(&parents);
        if n > 0 {
            eprintln!("keel: swept {n} stale .keel-* snapshot(s) from an interrupted run");
        }
        // Honest reporting (Bug 20a7115:3): a failed sweep delete (e.g.
        // EBUSY from an orphaned stream of a SIGKILLed run) used to vanish
        // silently — the user learned about the leftover only by finding it.
        for (p, e) in &failed {
            eprintln!(
                "keel: WARNING — could not delete stale snapshot {} ({e}); \
                 remove it manually if it persists (`btrfs subvolume delete {}`)",
                p.display(),
                p.display()
            );
        }
        Some(lock)
    };

    let mut p = match plan::build_plan(&pp, &prof) {
        Ok(p) => p,
        Err(e) => {
            if let Ok(mut l) = runlog.lock() {
                l.note(&format!("plan build FAILED: {e:#}"));
            }
            return Err(e);
        }
    };

    if json_events {
        // #11 machine mode: exactly one JSON RunEvent per line on stdout —
        // the TUI's elevated child consumes this. No banner, no bars, no
        // prompt (a machine consumer already confirmed). Diagnostics and
        // errors still go to stderr via anyhow; the exit code carries
        // success.
        let sink: EventArc = Arc::new(Mutex::new(|e: &RunEvent| {
            let mut out = std::io::stdout();
            if let Ok(s) = serde_json::to_string(e) {
                let _ = writeln!(out, "{s}");
                let _ = out.flush();
            }
        }));
        let sink = runlog::wrap(sink, runlog.clone());
        let r = plan::run(&mut p, &mut prof, &sink, dry_run);
        if let Err(e) = &r {
            if let Ok(mut l) = runlog.lock() {
                l.note(&format!("RUN FAILED: {e:#}"));
            }
        }
        // #13: the run is over — a SIGINT from here on must NOT fire the
        // cleanup-and-exit-130 handler over a finished run.
        engine::cleanup::mark_finished();
        return r;
    }

    if !dry_run {
        println!(
            "keel will back up:\n  {} source(s) → {}{}",
            p.items.len(),
            p.day_dir.display(),
            if prof.retention.keep.is_some() {
                format!("\n  retention: keep {}", prof.retention.keep.unwrap())
            } else {
                "".into()
            }
        );
        // P10b: surface exclude/method incompatibilities BEFORE the confirm.
        for it in &p.items {
            for w in plan::exclude_warnings(&it.excludes, &it.methods) {
                println!("  ⚠ {}: {}", it.name, w.replace('\n', " "));
            }
        }
        if !yes {
            print!("Proceed? [y/N] ");
            std::io::stdout().flush().ok();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            if !line.trim().eq_ignore_ascii_case("y") && !line.trim().eq_ignore_ascii_case("yes") {
                if let Ok(mut l) = runlog.lock() {
                    l.note("aborted by user at the confirm prompt");
                }
                bail!("aborted by user");
            }
            if let Ok(mut l) = runlog.lock() {
                l.note("user confirmed at the prompt");
            }
        }
    }

    // Progress rendering (field-test [m:3784]): the CLI replicates the TUI
    // bar design — ANSI bar glyphs (green fill on a dark-grey background
    // track) embedded in the message, per-source bars stacked above a
    // RUN TOTAL bar. Bars are created LAZILY on SourceStart: eagerly-created
    // bars painted the empty `⠋   |  0 B raw  →  ` remnants for every
    // not-yet-started source (the junk lines in the field test).
    // MultiProgress draws in insertion order; each source bar is inserted
    // BEFORE the total bar, so the total always draws last.
    let mp = MultiProgress::new();
    let src_style = ProgressStyle::with_template("{spinner} {msg}")
        .unwrap()
        .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏");
    let total_style = src_style.clone();
    let mut bars: BTreeMap<usize, ProgressBar> = BTreeMap::new();
    let mut labels: BTreeMap<usize, String> = BTreeMap::new();
    let mut total_bar: Option<ProgressBar> = None;

    // Per-source progress state owned by the sink closure (FnMut state):
    // finite total estimate + start instant (the ETA rate base spans all
    // streams of one source) + the current raw position (run-total weight)
    // + the current written bytes (compressed/dedup liveness signal).
    let mut totals: BTreeMap<usize, u64> = BTreeMap::new();
    let mut starts: BTreeMap<usize, Instant> = BTreeMap::new();
    let mut cur_raw: BTreeMap<usize, u64> = BTreeMap::new();
    let mut cur_written: BTreeMap<usize, u64> = BTreeMap::new();
    let mut run_total: u64 = 0;
    let mut run_done_raw: u64 = 0;
    let mut run_done_written: u64 = 0;
    let run_start = Instant::now();

    // The CLI bar width (fixed — the TUI flexes to the terminal; the CLI
    // keeps every line stable).
    const CLI_BAR_W: usize = 30;
    // Fixed label column (field-test 85904c0:1): the RUN TOTAL bar must sit
    // at the SAME horizontal position as the per-source bar at all times.
    // Long source labels are middle-ellipsis-truncated to fit.
    const CLI_LABEL_W: usize = 44;

    // Middle-ellipsis truncate: keep the head AND the tail, shorten the
    // middle (`/mnt/data → extra/mnt_data.squashfs (squashfs)` keeps both
    // its ends). Display-width = char count (labels carry no wide glyphs).
    fn ellipsize_mid(s: &str, w: usize) -> String {
        if s.chars().count() <= w {
            return s.to_string();
        }
        if w <= 1 {
            return "…".repeat(w);
        }
        let n = s.chars().count();
        let head = (w - 1) / 2;
        let tail = w - 1 - head;
        let mut out: String = s.chars().take(head).collect();
        out.push('…');
        out.extend(s.chars().skip(n - tail).take(tail));
        out
    }

    // Per-source bar message: fixed-width (ellipsized) label + ANSI bar +
    // TUI-style stats (`%  raw / total  written  ETA`) when the estimate is
    // finite, else the count-up fallback (no byte signal). The label column
    // is FIXED so the bar aligns with the RUN TOTAL bar (85904c0:1).
    fn source_msg(label: &str, raw: u64, written: u64, total: Option<u64>, start: Instant) -> String {
        let snap = progress::snapshot(raw, total, start);
        // No `▸ ` prefix here: it would push the source bar 2 columns right
        // of the RUN TOTAL bar (85904c0:1 alignment). The bar column is
        // fixed for BOTH lines: spinner + 1 + CLI_LABEL_W + 2.
        let lbl = ellipsize_mid(label, CLI_LABEL_W);
        let pad = CLI_LABEL_W.saturating_sub(lbl.chars().count());
        let mut s = format!(
            "{lbl}{}  {}",
            " ".repeat(pad),
            progress::ansi_bar(snap.pct, CLI_BAR_W)
        );
        match snap.pct {
            Some(p) => {
                let eta_s = snap
                    .eta
                    .map(progress::fmt_duration)
                    .unwrap_or_else(|| "—".into());
                s.push_str(&format!(
                    "  {p:>3.0}%  {} / {}  written {}  ETA {eta_s}",
                    engine::human(raw),
                    total.map(engine::human).unwrap_or_else(|| "?".into()),
                    engine::human(written)
                ));
            }
            None => {
                s.push_str(&format!(
                    "  {} streamed  (no byte signal)",
                    engine::human(u64::max(written, raw))
                ));
            }
        }
        s
    }

    // Paint the run-total bar from the accumulated state (kept in one place:
    // every event that changes the numerics refreshes it). The message
    // carries the TUI-style ANSI bar; the old `→` split showed the SAME raw
    // number on both sides (field-test confusion) — now it reads: bar, %,
    // raw moved / total, written (compressed/dedup), ETA.
    fn paint_total(
        tb: &Option<ProgressBar>,
        run_total: u64,
        done_raw: u64,
        done_written: u64,
        elapsed: Duration,
    ) {
        let Some(tb) = tb else { return };
        // Fixed label column (85904c0:1): "RUN TOTAL" padded to CLI_LABEL_W
        // so the bar starts at the same horizontal position as every
        // per-source bar.
        let lbl = "RUN TOTAL";
        let pad = CLI_LABEL_W.saturating_sub(lbl.chars().count());
        match progress::pct(done_raw, run_total) {
            Some(p) => {
                let mut stats = format!(
                    "{lbl}{}  {}  {p:>3.0}%  {} / {}  written {}",
                    " ".repeat(pad),
                    progress::ansi_bar(Some(p), CLI_BAR_W),
                    engine::human(done_raw),
                    engine::human(run_total),
                    engine::human(done_written)
                );
                if let Some(e) = progress::eta(done_raw, run_total, elapsed) {
                    stats.push_str(&format!("  ETA {}", progress::fmt_duration(e)));
                }
                tb.set_message(stats);
            }
            None => {
                tb.set_message(format!(
                    "{lbl}{}  {}  {} moved  (no finite estimate)",
                    " ".repeat(pad),
                    progress::ansi_bar(None, CLI_BAR_W),
                    engine::human(done_raw)
                ));
            }
        }
    }

    let sink_mp = mp.clone();
    let sink: EventArc = Arc::new(Mutex::new(move |e: &RunEvent| {
        // Every plain-text line goes through `mp.suspend`: indicatif erases
        // its frames, runs the closure, then redraws. Raw `println!` beside
        // live bars interleaved with the bar repaints — the repeated junk
        // frames in the field test. `suspend` executes `f` even when the draw
        // target is hidden (piped runs), so stdout keeps every event line.
        let in_flight: u64 = cur_raw.values().sum();
        match e {
            RunEvent::Note(s) => sink_mp.suspend(|| println!("   · {s}")),
            RunEvent::Destination(s) => sink_mp.suspend(|| println!("   ▸ {s}")),
            RunEvent::DayDir(s) => sink_mp.suspend(|| println!("   ▸ day dir: {s}")),
            RunEvent::Sizing { done, total } => {
                // Upfront sizing pass (Bug#1): visible progress while the
                // tree walks run, before any stream starts.
                sink_mp.suspend(|| println!("   · sizing source {done}/{total}…"));
            }
            RunEvent::SourceStart { idx, label, engine, out_rel } => {
                starts.entry(*idx).or_insert_with(Instant::now);
                let lbl = format!("{label} → {out_rel} ({engine})");
                labels.insert(*idx, lbl.clone());
                if !dry_run {
                    // Lazy bar creation (field-test [m:3784]): the run-total
                    // bar is born with the first source; every source bar
                    // inserts ABOVE it so the total draws last.
                    if total_bar.is_none() {
                        let tb = sink_mp.add(ProgressBar::new(u64::MAX));
                        tb.set_style(total_style.clone());
                        tb.enable_steady_tick(Duration::from_millis(120));
                        total_bar = Some(tb);
                        paint_total(&total_bar, run_total, 0, 0, run_start.elapsed());
                    }
                    let start = starts.get(idx).copied().unwrap_or_else(Instant::now);
                    if let Some(b) = bars.get(idx) {
                        // Multi-method source: ONE bar shared across the
                        // streams (cumulative byte offsets — old shared-bar
                        // semantics). Re-label it; do NOT create a second
                        // bar (the old one would orphan in the MultiProgress
                        // ordering, frozen mid-run).
                        b.set_message(source_msg(
                            &lbl,
                            *cur_raw.get(idx).unwrap_or(&0),
                            *cur_written.get(idx).unwrap_or(&0),
                            totals.get(idx).copied(),
                            start,
                        ));
                    } else if let Some(tb) = total_bar.as_ref() {
                        let pb = ProgressBar::hidden();
                        pb.set_style(src_style.clone());
                        let pb = sink_mp.insert_before(tb, pb);
                        pb.enable_steady_tick(Duration::from_millis(120));
                        pb.set_message(source_msg(&lbl, 0, 0, totals.get(idx).copied(), start));
                        bars.insert(*idx, pb);
                    }
                }
            }
            RunEvent::SourceTotal { idx, total } => {
                if let Some(t) = total {
                    totals.insert(*idx, *t);
                    run_total += t;
                    if let (Some(b), Some(l)) = (bars.get(idx), labels.get(idx)) {
                        let start = starts.get(idx).copied().unwrap_or_else(Instant::now);
                        b.set_message(source_msg(
                            l,
                            *cur_raw.get(idx).unwrap_or(&0),
                            *cur_written.get(idx).unwrap_or(&0),
                            Some(*t),
                            start,
                        ));
                    }
                    paint_total(&total_bar, run_total, run_done_raw + in_flight, run_done_written, run_start.elapsed());
                }
            }
            RunEvent::Progress { idx, raw, written } => {
                cur_raw.insert(*idx, *raw);
                cur_written.insert(*idx, *written);
                if let (Some(b), Some(l)) = (bars.get(idx), labels.get(idx)) {
                    let start = starts.get(idx).copied().unwrap_or_else(Instant::now);
                    b.set_message(source_msg(l, *raw, *written, totals.get(idx).copied(), start));
                }
                let inflight = cur_raw.values().sum::<u64>();
                paint_total(&total_bar, run_total, run_done_raw + inflight, run_done_written, run_start.elapsed());
            }
            // Per-stream completion: the line prints once per stream, but the
            // bar only completes when EVERY stream of the source is done.
            RunEvent::SourceOk { engine, note, .. } => {
                sink_mp.suspend(|| println!("   ✔ done [{engine}]: {note}"));
            }
            RunEvent::SourceFail { idx, err } => {
                if let Some(b) = bars.remove(idx) {
                    b.finish_and_clear();
                }
                totals.remove(idx);
                starts.remove(idx);
                cur_raw.remove(idx);
                cur_written.remove(idx);
                labels.remove(idx);
                sink_mp.suspend(|| eprintln!("   ✘ failed: {err}"));
            }
            RunEvent::SourceDone { idx, raw, written } => {
                if let Some(b) = bars.remove(idx) {
                    b.finish_and_clear();
                }
                totals.remove(idx);
                starts.remove(idx);
                cur_raw.remove(idx);
                cur_written.remove(idx);
                labels.remove(idx);
                // Actual bytes moved → run-total numerator (keel #9);
                // written (compressed/dedup) → the run-total right side.
                run_done_raw += raw;
                run_done_written += written;
                let inflight = cur_raw.values().sum::<u64>();
                paint_total(&total_bar, run_total, run_done_raw + inflight, run_done_written, run_start.elapsed());
            }
            RunEvent::Manifest(s) => sink_mp.suspend(|| println!("   ▸ manifest: {s}")),
            RunEvent::Retained(s) => sink_mp.suspend(|| println!("   ▸ {s}")),
            RunEvent::Done => {
                // Final frame: the run-total bar completes before mp.clear()
                // wipes the display.
                if run_total > 0 {
                    paint_total(&total_bar, run_total, run_total, run_done_written, run_start.elapsed());
                }
                sink_mp.suspend(|| println!("   ✔ run complete"));
            }
        }
    }));

    let sink = runlog::wrap(sink, runlog.clone());
    let res = plan::run(&mut p, &mut prof, &sink, dry_run);
    if let Err(e) = &res {
        if let Ok(mut l) = runlog.lock() {
            l.note(&format!("RUN FAILED: {e:#}"));
        }
    }
    engine::cleanup::mark_finished();
    mp.clear().ok();
    res
}

// (no extra imports needed at the bottom)
