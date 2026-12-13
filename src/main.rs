//! keel — profile-driven, distribution-agnostic system backups.
//!
//! Commands:
//!   keel                 TUI (capabilities, plan, profile, live log)
//!   keel doctor          what this system can back up — and why the rest is hidden
//!   keel suggest         print a starting profile YAML for this host
//!   keel plan            show the backup plan for the profile (no writes)
//!   keel run             run the backup (needs root; sudo keel run)
//!   keel restore         generate the self-contained RESTORE.sh for a day dir
//!
//! No machine-specific facts live in this binary: paths, UUIDs, users,
//! services all come from the profile file (and runtime detection).

mod detect;
mod engine;
mod manifest;
mod plan;
mod profile;
mod restore;
mod subvol;
mod swap;
mod progress;
mod estimate;
mod tui;
mod borg;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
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
    /// Generate the self-contained RESTORE.sh for one backup day
    Restore {
        /// Day dir (…/YYYY-MM-DD) — or its manifest.yaml — or any dir inside it
        #[arg(long)]
        day: Option<std::path::PathBuf>,
        /// Output path (default: <daydir>/RESTORE.sh)
        #[arg(long, short = 'o')]
        out: Option<std::path::PathBuf>,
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
        Some(Cmd::Restore { day, out }) => cmd_restore(day.as_deref(), out.as_deref()),
    }
}

fn cmd_restore(day: Option<&std::path::Path>, out: Option<&std::path::Path>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let mut day: std::path::PathBuf = match day {
        Some(d) => d.to_path_buf(),
        None => std::env::current_dir().context("no --day given and no cwd")?,
    };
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

    let script = restore::generate(&day)?;
    let out: std::path::PathBuf = out.map(std::path::Path::to_path_buf).unwrap_or_else(|| day.join("RESTORE.sh"));
    std::fs::write(&out, &script).with_context(|| format!("writing {}", out.display()))?;
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755)).ok();

    println!("wrote {}", out.display());
    println!();
    println!("  sanity check:  bash -n {}", out.display());
    println!("  on the live image (as root):\n    cd {}\n    ./RESTORE.sh --disk /dev/<target-disk> [--yes]", day.display());
    Ok(())
}

fn cmd_doctor() -> Result<()> {
    let caps = detect::registry();
    println!("keel doctor — capabilities on this system\n");
    for c in &caps {
        let mark = if c.applicable { "✓" } else { "✗" };
        let state = if c.applicable {
            if c.implemented { "ready (Phase 0)" } else { "detected, engine lands Phase 1+" }
        } else {
            "hidden"
        };
        println!("{mark} {:<14} {}", c.title, state);
        println!("    why: {}", c.reason);
        for e in &c.evidence {
            println!("    · {e}");
        }
    }
    // Swap awareness (TODO #4): show what suggest/run will exclude.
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
    // Bare-metal companion check (TODO #6): a root backup without a GPT dump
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
    let host = detect::hostname();
    let date = engine::date_local();
    let root_fs = detect::fs_type(std::path::Path::new("/"));
    let subs_all = detect::find_nested_subvolumes(&["/"]);
    // Swap awareness (TODO #4): never offer swap partitions/files/dirs as
    // sources — active swap, conventional root-level swap* paths, and fstab
    // swap entries with path specs.
    let swap_paths = crate::swap::all_known();
    let (subs, subs_swap) = crate::swap::split_swap(&subs_all, &swap_paths);

    let mut srcs = String::new();
    if matches!(root_fs.as_deref(), Some("btrfs")) {
        srcs.push_str("  - path: /\n    category: os\n    name: rootfs\n");
        for s in &subs {
            let name = s.trim_start_matches('/').replace('/', "_");
            let cat = if s == "/home" { "home" } else { "extra" };
            srcs.push_str(&format!("  - path: {s}\n    category: {cat}\n    name: {name}\n"));
        }
    } else {
        srcs.push_str("  # No btrfs subvolumes detected — non-btrfs trees are backed up with\n  # methods: [tar] (whole-tree tar+zstd) and/or [borg].\n  # e.g.  - path: /boot\n  #        category: boot\n  #        methods: [tar]\n");
    }

    // Bare-metal sources (TODO #6): the generated RESTORE.sh hard-requires
    // the GPT dump (partition table + GUIDs) to recreate the layout on a
    // fresh disk, and a bootable clone needs the ESP / separate /boot trees.
    // Suggest them here instead of leaving them to be discovered by hand.
    let root_dev = detect::device_of("/");
    let mut baremetal = String::new();
    let mut added_boot = false;
    let mut added_esp = false;
    // Separate /boot partition? Same device as / means it is part of the root
    // filesystem — already covered by the root source above.
    if let Some(boot_dev) = detect::device_of("/boot") {
        if root_dev.as_deref().map(|r| r != boot_dev).unwrap_or(true) {
            baremetal.push_str(&format!(
                "  # separate /boot partition ({boot_dev}) — not covered by the root source\n  - path: /boot\n    category: boot\n    name: boot\n"
            ));
            added_boot = true;
        }
    }
    // EFI system partition (bootloader files themselves).
    if let Some(esp_dev) = detect::device_of("/boot/efi") {
        if root_dev.as_deref().map(|r| r != esp_dev).unwrap_or(true) {
            baremetal.push_str("  # EFI system partition — the bootloader files themselves\n  - path: /boot/efi\n    category: boot\n    name: esp\n");
            added_esp = true;
        }
    }
    // GPT layout of the root disk — always offered; RESTORE.sh needs it.
    let root_disk = detect::disk_for_mountpoint("/").unwrap_or_else(|| "<auto>".into());
    baremetal.push_str(&format!(
        "  # GPT partition layout of the disk holding / ({root_disk}) — RESTORE.sh\n  # hard-requires this dump to recreate the partition table.\n  - kind: gpt\n"
    ));
    // UEFI NVRAM boot variables — only meaningful with efibootmgr present.
    let has_efi = detect::which("efibootmgr").is_some();
    if has_efi {
        baremetal.push_str("  # UEFI NVRAM boot variables (efibootmgr -v)\n  - kind: efi\n");
    } else {
        baremetal.push_str("  # UEFI NVRAM boot variables: efibootmgr not on PATH. On a UEFI machine:\n  #   sudo dnf install efibootmgr   (or your distro's equivalent)\n  # and add:  - kind: efi\n");
    }
    srcs.push('\n');
    srcs.push_str(&baremetal);

    // Destination candidate (TODO #5): --dest stamps the backup drive's fs
    // UUID as a `kind: uuid` candidate instead of leaving `candidates: []`
    // for the user to fill in by hand.
    let candidates = match dest {
        Some(d) => {
            let uuid = detect::fs_uuid_for(d).ok_or_else(|| {
                anyhow!(
                    "--dest {d:?}: no filesystem UUID found — is it a block device, \n\
                     a mounted path, or an existing UUID? (network mounts have no fs \n\
                     UUID; use `kind: path` in the profile by hand)"
                )
            })?;
            format!("  candidates:\n    - kind: uuid\n      uuid: \"{uuid}\"\n")
        }
        None => "  candidates: []\n".to_string(),
    };

    let yaml = format!(
        r#"# keel profile — generated by `keel suggest` on {host} ({date}).
# Nothing here is personal to a machine: adjust paths/UUIDs to taste.
# Secrets (e.g. borg passphrases) go into the env_file, NEVER into this file.

name: {host}
description: daily system backup

# Locked-away file with KEY=VALUE lines, e.g. BORG_PASSPHRASE=... (chmod 600)
# env_file: ~/secrets/keel.env

destination:
  # Tried in order until one mounts and passes the write test.
  #   kind: uuid   →  - kind: uuid
  #                  uuid: "1234-abcd-..."
  #   kind: path   →  an already-mounted directory (used as-is)
  #   kind: device →  - kind: device
  #                   device: /dev/sdX
  #   kind: label  →  - kind: label
  #                  label: BACKUP
{candidates}
  mount_point: /mnt/backup
  backups_dir: backups
  min_free: 50G

sources:
  # Per-source extras (all optional):
  #   name: home                  # manifest label (defaults to the path name)
  #   category: home              # day-dir subdirectory (os/home/boot/…)
  #   methods: [btrfs, borg, tar, squashfs]  # default: btrfs on subvolumes, tar elsewhere
  #   excludes: ["ollama-models/blobs"]      # tar globs / borg patterns; squashfs simple names expand per depth; btrfs streams are whole-subvolume
  # Tree extras beyond that: `path` (required), `name`, `category`.
  # Non-tree sources (kind:):  pg_dump {{database, user, host, port, run_as}}
  #                             podman_save {{images, commit {{container, tag}}, run_as}}
  #                             systemd_state {{}}
  #                             gpt {{device}} · efi {{}} · creds {{include}}
{srcs}
engines:
  zstd_level: 6
  zstd_threads: null   # null = auto

# methods:      # method settings (sources opt in via `methods: [btrfs, borg, tar, squashfs]`)
#   borg:
#     repo: /mnt/backup/borg-backups        # shared repo on the backup drive
#     passphrase_file: ~/secrets/borg.bp    # 0400, one line; opens pre-existing repos
#     compression: zstd,6
#     keep_daily: 2
#     keep_weekly: 4
#     keep_monthly: 12

retention:
  keep: 4              # keep the newest 4 day directories for this host
"#
    );
    print!("{yaml}");
    if matches!(root_fs.as_deref(), Some("btrfs")) {
        eprintln!("\n# detected btrfs on / — sources pre-filled ({n} nested subvolume(s))", n = subs.len());
        if !subs_swap.is_empty() {
            eprintln!("# skipped (swap-related): {}", subs_swap.join(", "));
        }
    } else {
        eprintln!("\n# no btrfs detected on / ({root_fs:?}) — use methods: [tar] for those trees");
    }
    let mut bm = vec!["gpt"];
    if has_efi {
        bm.push("efi");
    }
    if added_boot {
        bm.push("/boot tree");
    }
    if added_esp {
        bm.push("ESP tree");
    }
    eprintln!("# bare-metal sources added: {}", bm.join(", "));
    if let Some(d) = dest {
        eprintln!("# destination stamped from --dest {d:?}");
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
    }
    println!("\nRun it with: sudo keel run");
    Ok(())
}

fn cmd_run(profile_ref: Option<&str>, dry_run: bool, yes: bool, json_events: bool) -> Result<()> {
    let (pp, prof) = profile::load(profile_ref)?;
    let p = plan::build_plan(&pp, &prof)?;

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
        return plan::run(&p, &prof, &sink, dry_run);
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
        if !yes {
            print!("Proceed? [y/N] ");
            std::io::stdout().flush().ok();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            if !line.trim().eq_ignore_ascii_case("y") && !line.trim().eq_ignore_ascii_case("yes") {
                bail!("aborted by user");
            }
        }
    }

    // One progress counter per source: finite once the preflight size
    // estimate (SourceTotal) lands, count-up otherwise. The bar lives from
    // SourceStart until SourceDone — multi-stream sources (base + nested
    // subvolumes) share one bar with cumulative byte offsets.
    let mp = MultiProgress::new();
    let bars: Vec<(usize, ProgressBar)> = if dry_run {
        Vec::new()
    } else {
        p.items
            .iter()
            .map(|it| {
                let b = mp.add(ProgressBar::new(u64::MAX));
                b.set_style(
                    ProgressStyle::with_template(
                        "{spinner} {msg}  |  {bytes} raw  →  {prefix}"
                    )
                    .unwrap()
                    .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"),
                );
                (it.idx, b)
            })
            .collect()
    };
    let bars2: Vec<(usize, ProgressBar)> = bars.clone();

    // Run-total bar (keel #9): added LAST so MultiProgress draws it at the
    // bottom — Σ finite estimates (length) vs Σ actual raw bytes moved
    // (position). Engines without a byte signal (borg/plain) contribute 0
    // and stay honestly unfilled.
    let total_bar: Option<ProgressBar> = if dry_run {
        None
    } else {
        let b = mp.add(ProgressBar::new(u64::MAX));
        b.set_style(
            ProgressStyle::with_template("{spinner} {msg}  |  {bytes}  →  {prefix}")
                .unwrap()
                .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"),
        );
        b.set_message("RUN TOTAL".to_string());
        Some(b)
    };

    // Per-source progress state owned by the sink closure (FnMut state):
    // finite total estimate + start instant (the ETA rate base spans all
    // streams of one source) + the current raw position (run-total weight).
    let mut totals: BTreeMap<usize, u64> = BTreeMap::new();
    let mut starts: BTreeMap<usize, Instant> = BTreeMap::new();
    let mut cur_raw: BTreeMap<usize, u64> = BTreeMap::new();
    let mut run_total: u64 = 0;
    let mut run_done_raw: u64 = 0;
    let run_start = Instant::now();

    // Paint the run-total bar from the accumulated state (kept in one place:
    // every event that changes the numerics refreshes it).
    fn paint_total(tb: &Option<ProgressBar>, run_total: u64, done: u64, elapsed: Duration) {
        let Some(tb) = tb else { return };
        if run_total == 0 {
            tb.set_length(u64::MAX); // count-up until estimates land
        } else {
            tb.set_length(run_total);
        }
        tb.set_position(done);
        let mut prefix = format!("{} moved", engine::human(done));
        if run_total > 0 {
            if let Some(p) = progress::pct(done, run_total) {
                prefix = format!("{prefix} · {p:.0}%");
                if let Some(e) = progress::eta(done, run_total, elapsed) {
                    prefix = format!("{prefix} · ETA {}", progress::fmt_duration(e));
                }
            }
        }
        tb.set_prefix(prefix);
    }

    let sink: EventArc = Arc::new(Mutex::new(move |e: &RunEvent| {
        let in_flight: u64 = cur_raw.values().sum();
        match e {
            RunEvent::Note(s) => println!("   · {s}"),
            RunEvent::Destination(s) => println!("   ▸ {s}"),
            RunEvent::DayDir(s) => println!("   ▸ day dir: {s}"),
            RunEvent::SourceStart { idx, label, engine, out_rel } => {
                starts.entry(*idx).or_insert_with(Instant::now);
                if let Some((_, b)) = bars2.iter().find(|(i, _)| i == idx) {
                    b.enable_steady_tick(Duration::from_millis(120));
                    b.set_message(format!("{label} → {out_rel} ({engine})"));
                    b.set_prefix(String::new());
                }
            }
            RunEvent::SourceTotal { idx, total } => {
                if let Some(t) = total {
                    totals.insert(*idx, *t);
                    run_total += t;
                    if let Some((_, b)) = bars2.iter().find(|(i, _)| i == idx) {
                        b.set_length(*t);
                    }
                    paint_total(&total_bar, run_total, run_done_raw + in_flight, run_start.elapsed());
                }
            }
            RunEvent::Progress { idx, raw, written } => {
                cur_raw.insert(*idx, *raw);
                if let Some((_, b)) = bars2.iter().find(|(i, _)| i == idx) {
                    b.set_position(*raw);
                    let start = starts.get(idx).copied().unwrap_or_else(Instant::now);
                    let snap = progress::snapshot(*raw, totals.get(idx).copied(), start);
                    let mut prefix = format!("{} compressed", engine::human(*written));
                    if let Some(p) = snap.pct {
                        prefix = format!("{prefix} · {p:.0}%");
                        if let Some(e) = snap.eta {
                            prefix = format!("{prefix} · ETA {}", progress::fmt_duration(e));
                        }
                    }
                    b.set_prefix(prefix);
                }
                let inflight = cur_raw.values().sum::<u64>();
                paint_total(&total_bar, run_total, run_done_raw + inflight, run_start.elapsed());
            }
            // Per-stream completion: the line prints once per stream, but the
            // bar only completes when EVERY stream of the source is done.
            RunEvent::SourceOk { engine, note, .. } => {
                println!("   ✔ done [{engine}]: {note}");
            }
            RunEvent::SourceFail { idx, err } => {
                if let Some((_, b)) = bars2.iter().find(|(i, _)| i == idx) {
                    b.finish_and_clear();
                }
                totals.remove(idx);
                starts.remove(idx);
                cur_raw.remove(idx);
                eprintln!("   ✘ failed: {err}");
            }
            RunEvent::SourceDone { idx, raw, .. } => {
                if let Some((_, b)) = bars2.iter().find(|(i, _)| i == idx) {
                    b.finish_and_clear();
                }
                totals.remove(idx);
                starts.remove(idx);
                cur_raw.remove(idx);
                // Actual bytes moved → run-total numerator (keel #9).
                run_done_raw += raw;
                let inflight = cur_raw.values().sum::<u64>();
                paint_total(&total_bar, run_total, run_done_raw + inflight, run_start.elapsed());
            }
            RunEvent::Manifest(s) => println!("   ▸ manifest: {s}"),
            RunEvent::Retained(s) => println!("   ▸ {s}"),
            RunEvent::Done => {
                // Final frame: the run-total bar completes before mp.clear()
                // wipes the display.
                if run_total > 0 {
                    paint_total(&total_bar, run_total, run_total, run_start.elapsed());
                }
                println!("   ✔ run complete");
            }
        }
    }));

    let res = plan::run(&p, &prof, &sink, dry_run);
    mp.clear().ok();
    res
}

// (no extra imports needed at the bottom)
