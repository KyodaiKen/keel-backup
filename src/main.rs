//! keel — profile-driven, distribution-agnostic system backups.
//!
//! Commands:
//!   keel                 TUI (capabilities, plan, profile, live log)
//!   keel doctor          what this system can back up — and why the rest is hidden
//!   keel suggest         print a starting profile YAML for this host
//!   keel plan            show the backup plan for the profile (no writes)
//!   keel run             run the backup (needs root; sudo keel run)
//!   keel restore         default: generate the self-contained RESTORE.sh for
//!                        a day dir; `--native`: the Rust-driven restore —
//!                        plan first, then execute (all five engines: tar,
//!                        plain, squashfs, btrfs receive, borg extract).
//!                        Non-root: targets
//!                        you can't write are skipped gracefully, warned up
//!                        front, and the rest still runs if you wish.
//!
//! No machine-specific facts live in this binary: paths, UUIDs, users,
//! services all come from the profile file (and runtime detection).

mod detect;
mod engine;
mod manifest;
mod mounts;
mod plan;
mod profile;
mod restore;
mod runlog;
mod subvol;
mod suggest;
mod swap;
mod progress;
mod estimate;
mod tui;
mod borg;

use std::collections::BTreeMap;
use std::io::{IsTerminal as _, Write as _};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use plan::{EventArc, RunEvent};

#[derive(Parser)]
#[command(
    name = "keel",
    version,
    about = "Profile-driven, distro-agnostic, bare-metal-capable system backups"
)]
struct Cli {
    /// Profile file path, or a name (looked up under ~/.config/keel/profiles/).
    #[arg(long, global = true, value_name = "PROFILE")]
    profile: Option<String>,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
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
        /// Native: skip the confirmation prompt and execute immediately
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        None | Some(Cmd::Tui) => tui::run_app(cli.profile),
        Some(Cmd::Doctor) => cmd_doctor(),
        Some(Cmd::Suggest { dest }) => cmd_suggest(dest.as_deref()),
        Some(Cmd::Plan) => cmd_plan(cli.profile.as_deref()),
        Some(Cmd::Run { dry_run, yes, json_events }) => {
            cmd_run(cli.profile.as_deref(), dry_run, yes, json_events)
        }
        Some(Cmd::Restore { scan, day, out, emit_script, native, target_dir, source, method, selection, yes }) => {
            cmd_restore(&RestoreArgs {
                profile: cli.profile.as_deref(),
                scan: scan.as_deref(),
                day: day.as_deref(),
                out: out.as_deref(),
                emit_script,
                native,
                target_dir: target_dir.as_deref(),
                source: source.as_deref(),
                method: method.as_deref(),
                selection: selection.as_deref(),
                yes,
            })
        }
    }
}

/// One `keel restore` invocation — day scan, script mode (default) or native.
struct RestoreArgs<'a> {
    profile: Option<&'a str>,
    scan: Option<&'a std::path::Path>,
    day: Option<&'a std::path::Path>,
    out: Option<&'a std::path::Path>,
    emit_script: bool,
    native: bool,
    target_dir: Option<&'a std::path::Path>,
    source: Option<&'a str>,
    method: Option<&'a str>,
    selection: Option<&'a std::path::Path>,
    yes: bool,
}

/// Resolve a user-supplied path to the day dir: accepts the day dir
/// itself, its manifest.yaml, or any path inside it.
fn resolve_day_dir(day: &std::path::Path) -> Result<std::path::PathBuf> {
    let mut day = day.to_path_buf();
    let in_day = |p: &std::path::Path| p.join("manifest.yaml").is_file();
    if !in_day(&day) {
        if day.is_file() {
            // given the manifest.yaml itself
            if day.file_name().map(|n| n == "manifest.yaml").unwrap_or(false) {
                day = day
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .context("manifest.yaml has no day dir")?;
            }
        } else if let Some(parent) = day.parent() {
            if in_day(parent) {
                day = parent.to_path_buf();
            }
        }
    }
    if !in_day(&day) {
        bail!("{} has no manifest.yaml — is this a keel day dir? (or pass --day)", day.display());
    }
    Ok(day)
}

fn cmd_restore(a: &RestoreArgs) -> Result<()> {
    // Flag validation: the two modes are mutually exclusive, and the
    // native-only flags mean nothing without --native (never silently
    // ignored).
    if a.scan.is_some() {
        // --scan lists day dirs and exits — it is not a restore mode, so
        // no other restore flag may ride along (never silently ignored).
        for (flag, given) in [
            ("--day", a.day.is_some()),
            ("--native", a.native),
            ("--emit-script", a.emit_script),
            ("--out", a.out.is_some()),
            ("--target-dir", a.target_dir.is_some()),
            ("--source", a.source.is_some()),
            ("--method", a.method.is_some()),
            ("--selection", a.selection.is_some()),
            ("--yes", a.yes),
        ] {
            if given {
                bail!("{flag} cannot be combined with --scan — --scan only lists day dirs");
            }
        }
        return cmd_restore_scan(a.scan.expect("checked above"));
    }
    if a.native && a.emit_script {
        bail!("--native and --emit-script are mutually exclusive — pick one mode");
    }
    for (flag, given) in [
        ("--target-dir", a.target_dir.is_some()),
        ("--source", a.source.is_some()),
        ("--method", a.method.is_some()),
        ("--yes", a.yes),
    ] {
        if given && !a.native {
            bail!("{flag} needs --native (script mode just writes RESTORE.sh)");
        }
    }
    if a.out.is_some() && a.native {
        bail!("--out is script-mode only (where to write RESTORE.sh)");
    }

    if a.native {
        return cmd_restore_native(a);
    }

    use std::os::unix::fs::PermissionsExt as _;

    let day = match a.day {
        Some(d) => resolve_day_dir(d)?,
        None => resolve_day_dir(&std::env::current_dir().context("no --day given and no cwd")?)?,
    };

    let script = restore::generate(&day)?;
    let out: std::path::PathBuf = a.out.map(std::path::Path::to_path_buf).unwrap_or_else(|| day.join("RESTORE.sh"));
    std::fs::write(&out, &script).with_context(|| format!("writing {}", out.display()))?;
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755)).ok();

    println!("wrote {}", out.display());
    println!();
    println!("  sanity check:  bash -n {}", out.display());
    println!("  on the live image (as root):\n    cd {}\n    ./RESTORE.sh --disk /dev/<target-disk> [--yes]", day.display());
    Ok(())
}

/// P9 day scan: list the keel day dirs under a backup root, newest first.
/// The ISO front door — on a live image keel has no cwd day dir, so the
/// backup SSD's mount is the entry point and the scan finds the days.
fn cmd_restore_scan(root: &std::path::Path) -> Result<()> {
    let days = restore::scan::scan_backups(root)?;
    println!("backup root : {}", root.display());
    if days.is_empty() {
        println!(
            "no keel day dirs found (searching for manifest.yaml, max depth {})",
            restore::scan::MAX_DEPTH
        );
        return Ok(());
    }
    println!("found {} day dir(s), newest first:\n", days.len());
    for (i, d) in days.iter().enumerate() {
        let completed = d.completed_utc.as_deref().unwrap_or("?");
        let host = d.host.as_deref().unwrap_or("?");
        let state = match d.complete {
            Some(true) => "complete",
            Some(false) => "INCOMPLETE",
            None => "manifest unreadable",
        };
        let sources = match d.source_count {
            Some(n) => format!("{n} source(s)"),
            None => "? sources".to_string(),
        };
        println!(
            "  {:>2}. {}  {}  {}  {}  {}",
            i + 1,
            completed,
            host,
            state,
            sources,
            d.day_dir.display()
        );
    }
    println!("\nrestore one with: keel restore --day <path> [--native]");
    Ok(())
}

/// Load the profile's `env_file` secrets into the environment, so borg
/// steps find BORG_PASSPHRASE/BORG_PASSCOMMAND (field-test bug #04).
///
/// Explicit `--profile`: a missing/broken profile is a hard error — the
/// user asked for it. No `--profile`: native restore stays self-contained
/// (the day dir is the input), but when a default profile exists and names
/// an env_file, its secrets are loaded — the same posture `keel run` takes.
fn load_profile_secrets(profile_ref: Option<&str>) -> Result<()> {
    let prof = match profile_ref {
        Some(_) => Some(profile::load(profile_ref)?.1),
        None => profile::load(None).map(|(_, p)| p).ok(),
    };
    let Some(prof) = prof else { return Ok(()) };
    let Some(envf) = &prof.env_file else { return Ok(()) };
    // expand_home: under sudo, HOME is /root — `~` must resolve against the
    // INVOKING user's home (#11, same fix as the run path).
    let p = profile::expand_home(envf);
    let keys = profile::load_env_file(&p)?;
    eprintln!(
        "env file loaded: {} ({} secret key{})",
        p.display(),
        keys.len(),
        if keys.len() == 1 { "" } else { "s" }
    );
    Ok(())
}

/// Native restore (P8): load the day, render the per-source plan, then
/// execute it. `--yes` runs straight away; interactively the same
/// `Proceed? [y/N]` confirm `keel run` uses gates the run; piped/CI
/// invocations (no terminal on stdin) get the plan and stop — the behavior
/// scripts relied on since 8a.
///
/// Before the confirm prompt, `prepare` write-probes every step's target as
/// the current uid and `announce` prints the non-root note + the list of
/// root-skipped steps — so the user consents with full knowledge (Kyo's
/// requirement, 2026-12-15). Probing creates target dirs (side effect of an
/// aborted run: empty dirs at worst, never restored data).
fn cmd_restore_native(a: &RestoreArgs) -> Result<()> {
    // Q③ (Kyo 2026-12-18): the unmount-on-ANY-exit session — run lock (so
    // the startup sweep can never touch a concurrently running keel's live
    // mounts), signal handlers (SIGINT/SIGTERM → cleanup), and the sweep of
    // stale /mnt/keel-* from uncatchable exits. Root-only: non-root restores
    // cannot mount anything and have no /run access (mounts::enter_restore_session).
    let _session = mounts::enter_restore_session()?;
    let day = match a.day {
        Some(d) => resolve_day_dir(d)?,
        None => resolve_day_dir(&std::env::current_dir().context("no --day given and no cwd")?)?,
    };
    // #04 (bedroom-pc field test): the borg step needs BORG_PASSPHRASE —
    // `keel run` loads it from the profile's env_file, restore never did.
    // Load BEFORE the plan renders so every borg-touching step sees it.
    load_profile_secrets(a.profile)?;
    let d = restore::load_day(&day)?;
    // 8e.2: the TUI's per-source selection arrives as a JSON file. Read it
    // once, then delete it — it's a one-shot handoff, not a config file.
    let selection = match a.selection {
        Some(p) => {
            let raw = std::fs::read_to_string(p)
                .with_context(|| format!("reading --selection {}", p.display()))?;
            let sf: restore::native::dryrun::SelectionFile = serde_json::from_str(&raw)
                .with_context(|| format!("parsing --selection {}", p.display()))?;
            let _ = std::fs::remove_file(p);
            Some(sf.sources)
        }
        None => None,
    };
    let opts = restore::native::dryrun::NativeOpts {
        target_dir: a.target_dir.map(std::path::Path::to_path_buf),
        source: a.source.map(str::to_string),
        method: a.method.map(str::to_string),
        selection,
    };
    let text = restore::native::dryrun::render(&d, &opts)?;
    println!("{text}");
    if !a.yes {
        if !std::io::stdin().is_terminal() {
            println!("(plan only — re-run with --yes to execute)");
            return Ok(());
        }
        // Probe + announce BEFORE the prompt: the user consents knowing
        // exactly what will run and what gets skipped for lack of root.
        let prepared = restore::native::exec::prepare(&d, &opts)?;
        prepared.announce();
        print!("Proceed? [y/N] ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let t = line.trim();
        if !t.eq_ignore_ascii_case("y") && !t.eq_ignore_ascii_case("yes") {
            println!("aborted — nothing was restored");
            return Ok(());
        }
        prepared.run()
    } else {
        restore::native::exec::execute(&d, &opts)
    }
}

fn cmd_doctor() -> Result<()> {
    let caps = detect::registry();
    println!("keel doctor — capabilities on this system\n");
    for c in &caps {
        let mark = if c.applicable { "✓" } else { "✗" };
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
    let (pp, prof) = profile::load(profile_ref)?;

    // Persistent run log (Kyo, 2026-12-17): /var/log/keel on THIS machine +
    // <day>/keel-run.log on the destination. The screen sinks get wrapped
    // below; the global note() seam carries engine detail (borg argv) and
    // failure lines. Best effort — never fails a run.
    let runlog = runlog::begin(Some(pp.as_path()), dry_run, json_events);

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

    let p = match plan::build_plan(&pp, &prof) {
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
        let r = plan::run(&p, &prof, &sink, dry_run);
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
    let res = plan::run(&p, &prof, &sink, dry_run);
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
