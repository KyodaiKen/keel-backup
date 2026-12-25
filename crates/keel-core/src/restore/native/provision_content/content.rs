//! Provision CONTENT orchestration: run_content drives the whole capture
//! (layout prep -> filter -> retarget -> manifest identity -> engine runs),
//! with fresh_mount_point / mount_partitions for the temporary content mounts.
//! Split out of the monolithic provision_content.rs (refactor phase 1,
//! 2026-12-25).


use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use super::layout::{delete_placeholder_subvol, ensure_subvol_layout, redefault_after};
use super::placement::{effective_engine, filter_baremetal_selection, placement_table, retarget_day, DayPlacement};
use crate::restore::native::provision;
use crate::restore::native::load_day;

pub(crate) fn run_content(
    day_dir: &Path,
    disk: &Path,
    yes: bool,
    selection: Option<Vec<crate::restore::native::dryrun::SelectedSource>>,
    events: Option<crate::plan::EventArc>,
) -> Result<()> {
    if !crate::mounts::is_root() {
        bail!("content re-targeting needs root — re-run with sudo");
    }
    let spec = provision::load(day_dir)?.context(
        "this day carries no gpt capture — cannot re-target content at a provisioned disk (re-run the backup with a gpt source)",
    )?;
    // Placement table + manifest (shared helper — its doc says why the
    // --baremetal path needs the same table PRE-wipe).
    let DayPlacement {
        part_of,
        off_disk,
        manifest,
    } = placement_table(day_dir, &spec)?;

    // Plan + confirm: the disk is provisioned already, but writing a whole
    // system onto it is still a bare-metal operation — same posture as
    // --disk (--yes skips).
    println!();
    println!("===============================================================");
    println!("  content re-targeting at  {disk:?}");
    println!("  day: {} — {} source(s), host {}", day_dir.display(), manifest.entries.len(), manifest.host);
    println!("===============================================================");
    for s in &manifest.entries {
        if let Some(part) = part_of.get(&s.name) {
            let sv = s.subvol.as_deref().filter(|x| !x.is_empty()).map(|x| format!("/{x}")).unwrap_or_default();
            println!("  {} -> p{}{sv}", s.name, part);
        }
    }
    if !off_disk.is_empty() {
        println!();
        for (name, src) in &off_disk {
            println!(
                "  MANUAL: {name} ({src}) — no captured partition placement (keel/2 day, or a \
                 nested subvol without fs identity) — place the stream manually"
            );
        }
    }
    println!();
    if !yes {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            bail!("--content needs a terminal to confirm — re-interactive, or pass --yes");
        }
        use std::io::Write as _;
        print!("Place the content on {disk:?}? [y/N] ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            bail!("confirmation not given — aborted");
        }
    }

    // (c) again — idempotent (create fails on an existing subvol → the
    // layout stage skips? NO: it does not). Guard: only run when the disk
    // does not carry the layout yet is not knowable cheaply; `btrfs
    // subvolume create` on an existing name fails, so re-running on an
    // already-laid-out disk would bail. Stage (c) in the same invocation
    // as --disk already created them — but --content ALONE (fresh disk)
    // needs them. Resolution: run the layout stage, tolerating "already
    // exists" per subvol is stage-(c) territory — instead, detect here:
    // if every captured subvol already exists on the mounted top, skip.
    // Simplest robust route: run the layout stage ONLY when the day's
    // subvols are missing. See `ensure_subvol_layout`.
    ensure_subvol_layout(disk, &spec)?;

    // Mount every captured partition at fresh /mnt/keel-c.* points.
    // `_content_guards` is held (never read) purely for its Drop: it keeps
    // the mounts alive until run_content returns, then Q③-tears them down
    // on ANY exit path (normal, `?` error, panic). See mount_partitions.
    let (mounts, _content_guards) = mount_partitions(disk, &spec)?;
    println!("mounted {} partition(s) for content placement", mounts.len());

    // btrfs-send collision: clear the placeholders the layout stage made.
    let mut day = load_day(day_dir)?;
    // Defense in depth: the --baremetal path already filtered the
    // selection PRE-wipe (cmd_restore_baremetal); a selection arriving
    // here with off-disk or gpt/efi entries would fail the post-prune
    // resolution — drop them with a warning instead (standalone --content
    // passes None today). Runs BEFORE the retain: the pruned day no
    // longer knows the off-disk names.
    let selection = selection.map(|sel| {
        let (kept, dropped) = filter_baremetal_selection(&day, &part_of, sel);
        for (name, why) in &dropped {
            println!("  SKIP: selection '{name}' — {why}");
        }
        kept
    });
    // MANUAL (off-disk) sources leave the pipeline day — their captured
    // paths are LIVE-system paths (see the placement comment above).
    day.sources.retain(|s| s.bare_metal || part_of.contains_key(&s.name));
    // Expected stage-(c) layout per partition: EVERY captured subvol path
    // (any method — the layout stage creates them all). The placeholder
    // guard needs the full picture: root `@` legitimately contains the
    // nested-subvol tree (`@/var/lib/portables` & co — Kyo field report
    // 2026-12-20, the old "must be empty" guard bailed on exactly that).
    let mut expected: BTreeMap<u32, BTreeSet<String>> = BTreeMap::new();
    for s in &day.sources {
        let Some(part) = part_of.get(&s.name).copied() else { continue };
        let Some(sv) = s.subvol.as_deref().filter(|x| !x.is_empty()) else { continue };
        expected.entry(part).or_default().insert(sv.to_string());
    }
    // Deletion victims: the btrfs-send sources whose receive would collide
    // with a placeholder. The rename target is `<top>/<subvol>` — for the
    // root source that is `<top>/@` (the stage-(c) default subvol), for a
    // subvol source its own layout dir. Both must go before the receive
    // lands. DEEPEST FIRST: nested placeholders are deleted before their
    // ancestors, so every `btrfs subvolume delete` is a plain empty-subvol
    // delete — no reliance on btrfs's nested-subvol delete semantics.
    let mut victims: Vec<(PathBuf, String, usize, u32)> = Vec::new();
    for s in &manifest.entries {
        let Some(part) = part_of.get(&s.name).copied() else { continue };
        let src = day.sources.iter().find(|x| x.name == s.name);
        let Some(src) = src else { continue };
        if src.bare_metal {
            continue;
        }
        // The engine the executor will ACTUALLY run — the selection's method
        // override wins (matches retarget_for + build_steps_selection; Kyo
        // field report 2026-12-20). Only a REAL btrfs-send receive collides
        // with the placeholder, so a source the selection downgraded to
        // squashfs/tar/borg must NOT have its placeholder deleted.
        let Some(engine) = effective_engine(src, selection.as_deref()) else {
            continue;
        };
        if engine != "btrfs-send" {
            continue;
        }
        let Some(sv) = src.subvol.as_deref().filter(|x| !x.is_empty()) else { continue };
        let Some(top) = mounts.get(&part) else { continue };
        let depth = sv.matches('/').count();
        victims.push((top.join(sv), sv.to_string(), depth, part));
    }
    victims.sort_by_key(|v| std::cmp::Reverse(v.2));
    for (path, name, _, part) in &victims {
        let exp = expected.get(part).cloned().unwrap_or_default();
        delete_placeholder_subvol(path, name, &exp)?;
    }

    // The engine pipeline on the re-pointed day. The selection (stage g)
    // name-filters + method-overrides INSIDE prepare/build_steps. The day
    // is NOT complete anymore — off-disk sources were pruned above, so the
    // selection must carry no entry they name (filtered pre-wipe in
    // cmd_restore_baremetal, and again before the retain).
    let retargeted = retarget_day(&day, &part_of, &mounts, selection.as_deref())?;
    let opts = crate::restore::native::dryrun::NativeOpts { target_dir: None, source: None, method: None, selection };
    let prepared = crate::restore::native::exec::prepare(&retargeted, &opts)?;
    prepared.announce();
    // Increment 2 extension (Kyo field report 2026-12-19): the bare-metal
    // pipeline attaches the JSON event sink here — the content stage is
    // the LONG part of a bare-metal run, and the TUI draws the per-source
    // + run-total bars from these events (capture parity). Standalone
    // --content (CLI stepping stone) passes None and keeps the text stream.
    let prepared = match events {
        Some(sink) => prepared.with_sink(sink),
        None => prepared,
    };
    prepared.run()?;

    // Default-subvol fixup (btrfs-send root restores only) — skipped
    // silently when the selection left the root out (the received `@`
    // would not exist; the WARN below is for a REAL receive failure).
    redefault_after(&day, &part_of, &mounts, opts.selection.as_deref());

    println!();
    println!(
        "content placed at {disk:?} — next bare-metal stages: (e) ESP + chroot, (f) NVRAM, (g) TUI."
    );
    Ok(())
}

/// A fresh `/mnt/keel-c.XXXXXX` mount point (the stage-(d) convention —
/// the sweep recognizes every /mnt/keel-* prefix).
pub(crate) fn fresh_mount_point() -> Result<PathBuf> {
    let mk = Command::new("mktemp")
        .args(["-d", "/mnt/keel-c.XXXXXX"])
        .output()
        .context("failed to spawn mktemp")?;
    if !mk.status.success() {
        bail!("could not create a mount point under /mnt — run as root, or check /mnt exists and is writable");
    }
    Ok(PathBuf::from(String::from_utf8_lossy(&mk.stdout).trim().to_string()))
}

/// Mount every captured partition (swap — `is_swap` — carries no
/// content: skipped). btrfs partitions mount with `subvolid=5` (the FS
/// top). Returns partition number → mount point, plus the MountGuards.
/// The caller MUST hold the guards until after the last use of the
/// mounts: their Drop performs the Q③ teardown (umount + rmdir) on ANY
/// exit (normal return, `?` error, panic).
fn mount_partitions(
    disk: &Path,
    spec: &provision::ProvisionSpec,
) -> Result<(BTreeMap<u32, PathBuf>, Vec<crate::mounts::MountGuard>)> {
    let mut mounts: BTreeMap<u32, PathBuf> = BTreeMap::new();
    let mut guards: Vec<crate::mounts::MountGuard> = Vec::new();
    for m in &spec.mkfs {
        if provision::is_swap(&m.fstype) {
            continue; // swap carries no content (mkfs_specs normalizes "" → "swap")
        }
        let dev = provision::resolve_part_disk(disk, m.num)?;
        let mnt = fresh_mount_point()?;
        let mnt_str = mnt.display().to_string();
        let mut args: Vec<&str> = Vec::new();
        if m.fstype == "btrfs" {
            args.push("-o");
            args.push("subvolid=5");
        }
        args.push(mnt_str.as_str());
        // Kyo 2026-12-23: every command that runs gets a log line.
        let dev_s = dev.display().to_string();
        {
            let mut argv: Vec<&str> = Vec::with_capacity(args.len() + 2);
            argv.push("mount");
            argv.push(&dev_s);
            argv.extend_from_slice(&args);
            crate::runlog::cmd(&argv);
        }
        let mres = Command::new("mount")
            .arg(&dev)
            .args(&args)
            .stderr(std::process::Stdio::piped())
            .output()
            .context("failed to spawn mount")?;
        if !mres.status.success() {
            let _ = std::fs::remove_dir(&mnt);
            bail!(
                "mount of {} (p{}) failed: {}",
                dev.display(),
                m.num,
                String::from_utf8_lossy(&mres.stderr).trim()
            );
        }
        // Q③: hand the guard back to the caller instead of leaking it —
        // the caller holds the guards until run_content returns, so their
        // Drop tears the mounts down on ANY exit. (An earlier version did
        // `mem::forget` expecting a process-end `cleanup_all`, but
        // cleanup_all is only wired to the signal handlers, so the normal
        // exit leaked the mounts — E.0c field finding 2026-12-19.)
        let guard = crate::mounts::MountGuard::new(mnt.clone(), true);
        guards.push(guard);
        println!("  ok p{} ({}) mounted at {}", m.num, m.fstype, mnt.display());
        mounts.insert(m.num, mnt);
    }
    Ok((mounts, guards))
}
