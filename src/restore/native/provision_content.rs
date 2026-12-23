//! Bare-metal stage (d) — content re-targeting: fill the provisioned
//! layout (stages a–c) with the backup day's content.
//!
//! `--disk` runs provisioning and stops (stages a+b+c). `--content` then
//! places every source on the provisioned partitions WITHOUT touching the
//! disk again:
//!
//!   1. re-run the captured subvolume layout (stage (c), idempotent —
//!      `--content` alone must work on a disk that was provisioned by an
//!      earlier `--disk` run),
//!   2. mount every captured partition at a `/mnt/keel-c.*` point — btrfs
//!      partitions mount with `subvolid=5` (the FS TOP: the subvolume
//!      layout lives there and `btrfs receive` lands there),
//!   3. run the SAME engine pipeline as the in-system `--target-dir`
//!      restore (`exec::prepare` → announce → run), with every source's
//!      captured path rewritten to its fresh-mount target (the captured
//!      path IS the default target — `dryrun::target_of` — so the rewrite
//!      is exactly the re-point, no exec internals touched),
//!   4. MountGuard teardown on any exit (Q③); the startup sweep is the
//!      SIGKILL backstop.
//!
//! Target placement per source (mirrors the RESTORE.sh generator's
//! `IntoRoot`/`IntoRootPackaged` blocks):
//!   - captured `/`: btrfs-send receives into the FS top and renames to
//!     the captured subvol (the default subvol is re-pointed at the
//!     received `@` afterwards — OIDs shift, so it is re-resolved from
//!     `btrfs subvolume list`, never trusted from stage (c)). A NAMED
//!     root subvol with a PACKAGED engine (tar/squashfs/borg) unpacks
//!     INTO `<top>/<sv>` — RESTORE.sh-generator parity, field round 4
//!     (2026-12-17): a flat top-level packaged root leaves the stage-(c)
//!     default subvol `@` EMPTY and the first boot drops into an
//!     emergency shell (`subvol=@` resolves to nothing). A root WITHOUT
//!     a subvol (non-btrfs, or a top-level btrfs root) lands at the
//!     partition's FS top;
//!   - btrfs-send subvol source → target = the FS-top mount too: the
//!     receive lands there under a generated name and `run_btrfs` renames
//!     it ONTO `<top>/<subvol>` (the RESTORE.sh `keel_recv_rename` idiom).
//!     Receiving INTO `<top>/<subvol>` would nest the subvol one level too
//!     deep — `probe_target` recreates the deleted placeholder as a plain
//!     directory, so the received subvol would land inside it;
//!   - packaged (squashfs/tar/borg) subvol source → target =
//!     `<top>/<subvol>` (the stage-(c) layout dir; extract INTO it);
//!   - captured `/boot/efi` (ESP) → the vfat partition mount, no xattrs
//!     (the step's `esp` flag).
//!
//! Off-disk sources (keel/2 without a role match; nested subvolumes the
//! capture could not give an fs identity) are MANUAL items — RESTORE.sh
//! parity: warn loudly, drop them from the pipeline, restore everything
//! that does place. They must leave the day entirely: their captured paths
//! are LIVE-system paths and `exec::prepare` probes (creates!) every step
//! target.
//!
//! The btrfs-send collision (stage (c) pre-creates every captured
//! subvolume; `run_btrfs` renames the received subvolume ONTO the target
//! name, which fails against the existing placeholder): the pre-created
//! placeholder is DELETED before the btrfs-send step runs (option A, Kyo
//! 2026-12-19) — for the root source that is `<top>/@`, for a subvol
//! source its own layout dir. Deepest-first (nested placeholders before
//! ancestors). The delete is guarded by `layout_check`: a placeholder must
//! be pure stage-(c) layout (empty, or holding only the nested-subvol tree
//! the layout stage created — Kyo field report 2026-12-20); anything else
//! aborts the run instead of being silently destroyed.
//!
//! Stages (e) ESP + chroot post, (f) NVRAM replay and (g) the TUI disk
//! picker land on top of this module.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use super::provision;
use super::{load_day, NativeDay, NativeSource};
use crate::restore::model::{MManifest, PartitionInfo};

/// Where a source's content lands on the provisioned disk.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Placement {
    /// A partition of the captured layout (gpt.info.yaml partition number —
    /// sfdisk recreates the captured numbering, so member-device numbers
    /// ARE target numbers).
    Part(u32),
    /// No captured partition carries this source (keel/2 day without a
    /// role match, a nested subvol without fs identity, or a path outside
    /// every partition). `--content` skips these as MANUAL items (the
    /// RESTORE.sh generator does the same) and restores the rest.
    OffDisk(String),
}

/// Pure placement decision for one source. keel/3: the fs identity's first
/// member device's partition number. keel/2 (no `fs:`): the gpt.info
/// partition-role match — the captured path's first component (`/boot` →
/// role `boot`, `/` → role `root`) — so a keel/2 day still places when the
/// captured roles line up.
///
/// LAST RESORT (lab-pc field report 2026-12-19): a source the capture
/// could not give an fs identity for STILL places when the day itself says
/// it is btrfs content — `subvol:` present or a `btrfs-send` method. The
/// captured layout's btrfs partition then carries it (unique → place;
/// several → the root-role one; none/ambiguous → MANUAL). Why the gap
/// exists at all: `fs_identity` resolves via findmnt, whose positional
/// form only matches EXACT mount targets — nested subvolume paths that
/// are not separately mounted (var_lib_portables, var_lib_machines,
/// .snapshots on lab-pc) resolved to nothing → `fs: None` in the manifest
/// → role match on the first component ("var"/".snapshots" = no such
/// role) → MANUAL skip. The capture side now walks up to the containing
/// mount (`--target`), so future days carry the fs identity; this
/// fallback rescues days captured before that fix WITHOUT a re-backup.
pub(crate) fn place_source(src: &crate::restore::model::MSource, info: &PartitionInfo) -> Placement {
    if let Some(fs) = &src.fs {
        if let Some(part) = fs
            .members
            .iter()
            .filter_map(|mem| crate::restore::helpers::part_num_from_device(&mem.device))
            .next()
        {
            return Placement::Part(part);
        }
    }
    let head = src.source.trim_matches('/').split('/').next().unwrap_or("");
    let role = if head.is_empty() { "root" } else { head };
    if let Some(p) = info.partitions.iter().find(|p| p.role == role) {
        return Placement::Part(p.num);
    }
    // btrfs-content fallback: the stream/subvolume can only live on the
    // layout's btrfs partition.
    let btrfs_captured =
        src.subvol.is_some() || src.methods.iter().any(|m| m.engine == "btrfs-send");
    if btrfs_captured {
        let btrfs: Vec<_> = info
            .partitions
            .iter()
            .filter(|p| p.fstype == "btrfs")
            .collect();
        if btrfs.len() == 1 {
            return Placement::Part(btrfs[0].num);
        }
        if btrfs.len() > 1 {
            if let Some(p) = btrfs.iter().find(|p| p.role == "root") {
                return Placement::Part(p.num);
            }
        }
    }
    Placement::OffDisk(src.source.clone())
}

/// Pure target resolution for one source: the captured path rewritten into
/// its provisioned-mount target, WITHOUT the engine split (see
/// [`retarget_for`] for the full decision).
///
/// A source WITH a captured subvolume lands in its stage-(c) layout dir
/// `<top>/<subvol>` — including a NAMED root subvol under a PACKAGED
/// engine (the archive unpacks INTO the placeholder; generator parity,
/// field round 4: a flat top-level root + default `@` = emergency shell
/// on first boot). Everything else (root without a subvol, ESP, plain
/// trees) lands at the partition mount. Pure — no commands, no mounts;
/// the placement tests run on these.
pub(crate) fn retarget_path(
    src: &NativeSource,
    part: u32,
    mounts: &BTreeMap<u32, PathBuf>,
) -> Result<PathBuf> {
    let top = mounts
        .get(&part)
        .with_context(|| format!("source '{}' lands on partition p{part}, which is not mounted", src.name))?
        .clone();
    if let Some(sv) = src.subvol.as_deref().filter(|s| !s.is_empty()) {
        return Ok(top.join(sv));
    }
    Ok(top)
}

/// Rewrite every restorable source's captured path into its fresh-mount
/// target, so `exec::prepare` (whose `target_of` default IS the captured
/// path) resolves the provisioned targets without touching exec's
/// internals. Sources without a placement keep their captured path — the
/// caller has already refused off-disk sources before getting here.
/// Per-source retarget decision (pure): where a PLACED source's captured
/// path lands on the provisioned disk.
///
/// btrfs-send sources land at the partition's FS-TOP mount: the receive
/// creates the subvol there under a generated name and `run_btrfs` renames
/// it ONTO the manifest subvol — the RESTORE.sh `keel_recv_rename` idiom
/// (field-proven). The stage-(c) placeholder is deleted before the step for
/// exactly this; receiving INTO `<top>/<subvol>` instead would nest the
/// subvol one level too deep (`probe_target` recreates the deleted dir as
/// a plain directory, so the received subvol lands inside it —
/// `<top>/<sv>/<sv>`, wrong for fstab's `subvol=`).
///
/// Everything else: [`retarget_path`] — subvol sources extract into their
/// `<top>/<subvol>` layout dir; root/ESP land at the partition mount.
fn retarget_for(
    src: &NativeSource,
    part: u32,
    mounts: &BTreeMap<u32, PathBuf>,
    selection: Option<&[super::dryrun::SelectedSource]>,
) -> Result<PathBuf> {
    // The engine the executor will ACTUALLY run (selection override wins —
    // see `effective_engine`). MUST match the placeholder-delete loop +
    // build_steps_selection or the placeholder handling diverges from the
    // restore (Kyo field report 2026-12-20).
    let btrfs_send = effective_engine(src, selection).as_deref() == Some("btrfs-send");
    if btrfs_send {
        return mounts
            .get(&part)
            .with_context(|| {
                format!("source '{}' lands on partition p{part}, which is not mounted", src.name)
            })
            .cloned();
    }
    retarget_path(src, part, mounts)
}

fn retarget_day(
    day: &NativeDay,
    part_of: &BTreeMap<String, u32>,
    mounts: &BTreeMap<u32, PathBuf>,
    selection: Option<&[super::dryrun::SelectedSource]>,
) -> Result<NativeDay> {
    let mut out = day.clone();
    for src in &mut out.sources {
        if src.bare_metal {
            continue;
        }
        let Some(part) = part_of.get(&src.name).copied() else { continue };
        src.captured = retarget_for(src, part, mounts, selection)?.display().to_string();
    }
    Ok(out)
}

/// The engine the executor will ACTUALLY run for `src`: the SELECTION's
/// per-source method override when the source is selected with one
/// (`build_steps_selection` resolves exactly that — "not the preferred
/// pick"), else the preferred method. The placeholder-delete loop and
/// `retarget_for` MUST agree with the executor's choice: they used
/// `preferred_method()` alone, which diverged whenever the selection
/// overrode a source's method. Kyo field report 2026-12-20: rootfs was
/// selected as squashfs while its preferred method is btrfs-send — the
/// delete loop removed the `@` placeholder and retarget sent rootfs to the
/// FS top, but the squashfs step extracted into the FS top, so `@` never
/// existed and finalize's `mount -o subvol=@` failed with "'@' is not a
/// valid subvolume".
fn effective_engine(
    src: &NativeSource,
    selection: Option<&[super::dryrun::SelectedSource]>,
) -> Option<String> {
    if let Some(sel) = selection {
        if let Some(entry) = sel.iter().find(|s| s.name == src.name) {
            // Honour the selection's method when the source actually has it
            // restorable (mirrors build_steps_selection's lookup + bail).
            if src
                .methods
                .iter()
                .any(|m| m.engine == entry.method && m.restorable())
            {
                return Some(entry.method.clone());
            }
        }
    }
    src.preferred_method().map(|m| m.engine.clone())
}

/// Delete a stage-(c) pre-created subvolume before a btrfs-send step runs:
/// the receive lands under a generated name and `run_btrfs` renames it ONTO
/// the manifest subvol name, which fails against the existing placeholder
/// (the (c)/(d) collision — option A). The placeholder must be PURE stage-(c)
/// layout (`layout_check`) — empty, or holding only the nested-subvol tree
/// the layout stage itself created — so real data still aborts the run
/// instead of being silently destroyed. A missing path (stage (c) never ran,
/// or an earlier attempt already cleared it) is not an error.
///
/// E.0c field bug 2026-12-19: stage (c) ALSO sets `@` as the DEFAULT
/// subvolume, and btrfs refuses to delete the default subvolume of a
/// mounted fs — "WARNING: not deleting default subvolume", exit 1, and no
/// deletion happens. Re-point the default at the FS top (subvolid 5) first;
/// the root's `redefault_after` re-points it at the received `@` once the
/// stream lands.
fn delete_placeholder_subvol(path: &Path, name: &str, expected: &BTreeSet<String>) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    // Layout-aware guard BEFORE the delete. A stage-(c) placeholder is no
    // longer necessarily EMPTY: when the manifest carries subvols nested
    // under it (root `@` above `@/var/lib/portables` & co — Kyo field
    // report 2026-12-20, the guard bailed on exactly that), the placeholder
    // legitimately holds the layout's ancestor directories + empty nested
    // subvols. `layout_check` tolerates precisely that structure and
    // refuses anything else — files, unexpected dirs, populated subvols —
    // so real data is still never destroyed.
    layout_check(path, name, expected)?;
    // Default-subvol guard (E.0c field bug): btrfs will not delete the
    // default subvolume of a mounted fs. `path` is `<top>/<sv>` (the call
    // site joins the FS-top mount with the manifest subvol), so `top` is
    // the parent — re-point the default at the FS tree before deleting.
    let top = path
        .parent()
        .with_context(|| format!("placeholder {} has no parent directory", path.display()))?;
    if is_default_subvol(top, path)? {
        // Kyo 2026-12-23: every command that runs gets a log line.
        crate::runlog::cmd(&[
            "btrfs",
            "subvolume",
            "set-default",
            "5",
            &top.display().to_string(),
        ]);
        let st = Command::new("btrfs")
            .args(["subvolume", "set-default", "5"])
            .arg(top)
            .stderr(std::process::Stdio::piped())
            .status()
            .context("spawning `btrfs subvolume set-default 5`")?;
        if !st.success() {
            bail!(
                "`btrfs subvolume set-default 5 {}` failed — the placeholder for '{name}' \
                 is the default subvolume and could not be re-pointed (refusing to delete it)",
                top.display()
            );
        }
        println!("  ok re-pointed default subvol to the FS top — placeholder '{name}' is deletable");
    }
    // Kyo 2026-12-23: every command that runs gets a log line.
    crate::runlog::cmd(&["btrfs", "subvolume", "delete", &path.display().to_string()]);
    let out = Command::new("btrfs")
        .args(["subvolume", "delete"])
        .arg(path)
        .output()
        .context("spawning `btrfs subvolume delete`")?;
    if !out.status.success() {
        // Surface btrfs's OWN words — the pre-fix message guessed "not
        // empty" and swallowed the real reason (the default-subvol refusal).
        bail!(
            "`btrfs subvolume delete {}` failed — btrfs says: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    println!("  ok cleared placeholder subvolume {} (btrfs-send lands on the name)", path.display());
    Ok(())
}

/// Walk a placeholder subvolume's tree and verify it is PURE stage-(c)
/// layout: every entry is either an expected subvol (`expected` holds the
/// fs-top-relative manifest subvol paths, e.g. `@`, `@/var/lib/portables`)
/// or an ancestor directory of one. Expected subvols must themselves be
/// empty (the receive lands on the name — never delete real data); dirs
/// recurse under the same rule. Anything else (a file, a stray dir, a
/// populated subvol) is a refusal. Pure + recursive — unit-tested without
/// btrfs. `base` is the placeholder's own fs-top-relative path.
fn layout_check(dir: &Path, base: &str, expected: &BTreeSet<String>) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("reading placeholder subvolume {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading placeholder subvolume {}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{base}/{name}");
        let ft = entry
            .file_type()
            .with_context(|| format!("stat {}", entry.path().display()))?;
        let is_expected_subvol = expected.contains(&rel);
        let is_layout_dir = ft.is_dir() && expected.iter().any(|p| p.starts_with(&format!("{rel}/")));
        if is_expected_subvol || is_layout_dir {
            // Recurse: an expected subvol must be empty (or pure layout
            // itself), a layout dir must contain nothing unexpected.
            layout_check(&entry.path(), &rel, expected)?;
            continue;
        }
        bail!(
            "placeholder subvolume {} is NOT pure stage-(c) layout — it contains '{}'; refusing to delete it (something else lives there)",
            dir.display(),
            name
        );
    }
    Ok(())
}

/// Is `path` the default subvolume of the btrfs mounted at `top`?
/// Runs `btrfs subvolume get-default <top>` and compares the reported
/// FS-top-relative path with the placeholder's file name. A failing
/// get-default (no default recorded, unreadable fs) means "not the
/// default" — there is nothing to re-point.
fn is_default_subvol(top: &Path, path: &Path) -> Result<bool> {
    let out = Command::new("btrfs")
        .args(["subvolume", "get-default"])
        .arg(top)
        .output()
        .context("spawning `btrfs subvolume get-default`")?;
    if !out.status.success() {
        return Ok(false);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let rel = default_subvol_path(&stdout);
    Ok(rel == Some(path.file_name().and_then(|s| s.to_str()).unwrap_or("")))
}

/// Pure parse of `btrfs subvolume get-default <top>` stdout: the subvol
/// path RELATIVE to the FS top (`@`), or `None` when the default is the FS
/// tree itself ("ID 5 (FS_TREE)" — no path field) or the output is
/// unparseable. Field-tested 2026-12-19 (lab-pc E.0c).
fn default_subvol_path(stdout: &str) -> Option<&str> {
    stdout.split(" path ").nth(1).map(str::trim)
}

/// Re-point the default subvolume at the received root subvol after the
/// pipeline: the receive created a NEW subvol (the stage-(c) `@` was
/// deleted before it), so the default must move to the received one — a
/// btrfs root without a valid default does NOT boot. Best-effort with loud
/// WARNs: the content IS on disk; the default-subvol fix is a boot concern
/// the user can finish by hand (`btrfs subvolume set-default <oid> <top>`).
fn redefault_root_subvol(top: &Path, root_sv: &str) {
    let out = Command::new("btrfs")
        .args(["subvolume", "list"])
        .arg(top)
        .stderr(std::process::Stdio::piped())
        .output();
    let Ok(out) = out else {
        eprintln!("  WARN: `btrfs subvolume list` failed on {} — cannot re-point the default subvolume", top.display());
        return;
    };
    if !out.status.success() {
        eprintln!("  WARN: `btrfs subvolume list` on {} failed — cannot re-point the default subvolume", top.display());
        return;
    }
    let oids = provision::parse_subvol_oids(&String::from_utf8_lossy(&out.stdout));
    let Some(oid) = oids.get(root_sv) else {
        eprintln!(
            "  WARN: received subvol '{root_sv}' not found in `btrfs subvolume list {}` — \
             the default subvolume still points at the deleted placeholder; \
             a btrfs root WITHOUT a valid default does NOT boot",
            top.display()
        );
        return;
    };
    let st = Command::new("btrfs")
        .args(["subvolume", "set-default", &oid.to_string()])
        .arg(top)
        .stderr(std::process::Stdio::piped())
        .status();
    match st {
        Ok(s) if s.success() => println!("  ok default subvolume re-pointed at '{root_sv}' (ID {oid})"),
        _ => eprintln!(
            "  WARN: `btrfs subvolume set-default {oid}` on {} failed — \
             a btrfs root WITHOUT a valid default does NOT boot",
            top.display()
        ),
    }
}

/// The default-subvol fixup for a btrfs-send root restore: resolve the
/// root source's partition + subvol name, then re-point. No-op for every
/// other shape (tar/squashfs root restores need no default-subvol move —
/// the top already IS the default).
fn redefault_after(
    day: &NativeDay,
    part_of: &BTreeMap<String, u32>,
    mounts: &BTreeMap<u32, PathBuf>,
    selection: Option<&[super::dryrun::SelectedSource]>,
) {
    // Root source: captured `/` (the only path whose trimmed form is
    // empty — comparing against "/" after trimming never matches).
    let Some(root) = day.sources.iter().find(|s| s.captured.trim_end_matches('/').is_empty()) else {
        return;
    };
    // Stage g: a selection without the root means nothing was received
    // into `@` — re-pointing is impossible AND the "not found" WARN
    // below would be a false alarm. Skip silently.
    if let Some(sel) = selection {
        if !sel.iter().any(|s| s.name == root.name) {
            return;
        }
    }
    let Some(m) = root.preferred_method() else { return };
    if m.engine != "btrfs-send" {
        return;
    }
    let Some(sv) = root.subvol.as_deref().filter(|s| !s.is_empty()) else { return };
    let Some(part) = part_of.get(&root.name).copied() else { return };
    let Some(top) = mounts.get(&part) else { return };
    redefault_root_subvol(top, sv);
}

/// Stage (d): fill the provisioned disk with the day's content. The disk
/// is NOT touched again (no wipe/mkfs — stages a/b are done). Re-runs the
/// subvolume layout (idempotent), mounts every captured partition, clears
/// the btrfs-send placeholders, and runs the engine pipeline with every
/// target re-pointed at the fresh mounts.
///
/// `selection` (stage g, the TUI's checkbox handoff): when given, ONLY
/// these sources run (name-filtered + method-overridden by the executor's
/// selection machinery); `None` restores everything that places. The
/// targets are ALWAYS the re-pointed mount paths — a selection entry's
/// `target` would name a LIVE-system path, so bare-metal callers send
/// `target: None` (the TUI does).
/// Everything the placement stage needs: the source → partition table, the
/// off-disk (MANUAL) entries, and the parsed manifest (the banner and the
/// placeholder-clear loop want host/entries).
pub(crate) struct DayPlacement {
    pub(crate) part_of: BTreeMap<String, u32>,
    /// (name, captured-source) pairs with no partition placement — keel/2
    /// without a role match, or nested subvols the capture could not give
    /// an fs identity for.
    pub(crate) off_disk: Vec<(String, String)>,
    pub(crate) manifest: MManifest,
}

/// The placement table for a day: which captured source lands on which
/// partition of the provisioned disk, and which are MANUAL (off-disk).
/// Shared by the content stage AND the pre-wipe selection filter of
/// `--baremetal` — lab-pc field bug 2026-12-19: the content stage drops
/// off-disk sources from the pipeline day, so a selection carrying them
/// must be filtered BEFORE the wipe, not discovered missing AFTER it.
pub(crate) fn placement_table(
    day_dir: &Path,
    spec: &provision::ProvisionSpec,
) -> Result<DayPlacement> {
    let mtext = std::fs::read_to_string(day_dir.join("manifest.yaml"))
        .with_context(|| format!("reading {}", day_dir.join("manifest.yaml").display()))?;
    let manifest: MManifest = serde_yaml::from_str(&mtext).context("parsing manifest.yaml")?;

    // Placement table: source name → partition number. Off-disk sources
    // (keel/2 without a role match; nested subvolumes the capture could
    // not give an fs identity) are MANUAL items — RESTORE.sh parity: warn
    // loudly, skip them, restore everything that DOES place. They are
    // dropped from the pipeline day below (their captured paths point at
    // the LIVE system — prepare probes/creates every step target).
    let mut part_of: BTreeMap<String, u32> = BTreeMap::new();
    let mut off_disk: Vec<(String, String)> = Vec::new();
    for s in &manifest.entries {
        if s.kind == "gpt" || s.kind == "efi" {
            continue; // bare-metal: the layout already carries them
        }
        match place_source(s, &spec.info) {
            Placement::Part(n) => {
                part_of.insert(s.name.clone(), n);
            }
            Placement::OffDisk(src) => off_disk.push((s.name.clone(), src)),
        }
    }
    Ok(DayPlacement {
        part_of,
        off_disk,
        manifest,
    })
}

/// Split a bare-metal selection into (restorable, dropped-with-reason).
/// gpt/efi layout items and off-disk (MANUAL) sources can never be
/// restored by the bare-metal pipeline — the layout already carries
/// gpt/efi, and off-disk streams have no partition placement. RESTORE.sh
/// parity: warn + skip them, never fail the run (lab-pc field bug
/// 2026-12-19: the TUI selection carried var_lib_portables & co; the
/// post-prune resolution bailed AFTER the wipe). Names unknown to the day
/// are KEPT — that is a stale selection, and failing fast before the wipe
/// is `validate_selection`'s job.
pub(crate) fn filter_baremetal_selection(
    day: &NativeDay,
    part_of: &BTreeMap<String, u32>,
    sel: Vec<super::dryrun::SelectedSource>,
) -> (Vec<super::dryrun::SelectedSource>, Vec<(String, String)>) {
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for s in sel {
        match day.sources.iter().find(|x| x.name == s.name) {
            None => kept.push(s), // stale — validate_selection's territory
            Some(src) if src.bare_metal => dropped.push((
                s.name,
                "gpt/efi layout item — the pipeline places it from the capture".to_string(),
            )),
            Some(_) if part_of.contains_key(s.name.as_str()) => kept.push(s),
            Some(_) => dropped.push((
                s.name,
                "no partition placement (MANUAL) — place the stream manually".to_string(),
            )),
        }
    }
    (kept, dropped)
}

pub(crate) fn run_content(
    day_dir: &Path,
    disk: &Path,
    yes: bool,
    selection: Option<Vec<super::dryrun::SelectedSource>>,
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
    let opts = super::dryrun::NativeOpts { target_dir: None, source: None, method: None, selection };
    let prepared = super::exec::prepare(&retargeted, &opts)?;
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

/// Stage (c), made re-runnable for stage (d): create only the subvols the
/// disk does not carry yet. `--content` alone (fresh disk) needs the full
/// layout; `--content` after `--disk` (same invocation or an earlier run)
/// must not bail on "subvolume already exists". Per partition: mount the
/// top, list the existing subvols, create the missing ones, set-default `@`
/// when it is among them (and only then — an existing layout may already
/// have the default pointed at the received root).
fn ensure_subvol_layout(disk: &Path, spec: &provision::ProvisionSpec) -> Result<()> {
    if spec.subvols.is_empty() {
        return Ok(());
    }
    let mut by_part: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
    for s in &spec.subvols {
        by_part.entry(s.part).or_default().push(&s.name);
    }
    for (num, names) in by_part {
        let dev = provision::resolve_part_disk(disk, num)?;
        let mnt = fresh_mount_point()?;
        // Kyo 2026-12-23: every command that runs gets a log line.
        crate::runlog::cmd(&[
            "mount",
            "-o",
            "subvolid=5",
            &dev.display().to_string(),
            &mnt.display().to_string(),
        ]);
        let m = Command::new("mount")
            .args(["-o", "subvolid=5"])
            .arg(&dev)
            .arg(&mnt)
            .stderr(std::process::Stdio::piped())
            .output()
            .context("failed to spawn mount")?;
        if !m.status.success() {
            let _ = std::fs::remove_dir(&mnt);
            bail!(
                "mount of {} (subvolid=5) failed: {}",
                dev.display(),
                String::from_utf8_lossy(&m.stderr).trim()
            );
        }
        let guard = crate::mounts::MountGuard::new(mnt.clone(), true);
        let existing: Vec<String> = Command::new("btrfs")
            .args(["subvolume", "list"])
            .arg(&mnt)
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.split_whitespace().last().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        // Same nested-subvol handling as stage (c)'s run_subvol_layout:
        // parents first, parent directory created before the create call
        // (Kyo field report 2026-12-19: `@/var/lib/portables` died with
        // ENOENT on a fresh FS top — no parent dir existed).
        let mut ordered: Vec<&str> = names.clone();
        ordered.sort_by_key(|n| n.matches('/').count());
        for name in ordered {
            if existing.iter().any(|e| e == name) {
                continue;
            }
            let target = mnt.join(name);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating the parent directory of subvol {name}"))?;
            }
            provision::run_must(
                &["btrfs", "subvolume", "create", &target.display().to_string()],
                &format!("btrfs subvolume create {name}"),
            )?;
            println!("  ok subvol {name} (on {})", dev.display());
        }
        drop(guard);
    }
    Ok(())
}

/// A fresh `/mnt/keel-c.XXXXXX` mount point (the stage-(d) convention —
/// the sweep recognizes every /mnt/keel-* prefix).
fn fresh_mount_point() -> Result<PathBuf> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restore::model::{InfoPart, MMethod, MSource, MFsIdentity, MFsMember};
    use crate::restore::native::NativeMethod;

    fn info() -> PartitionInfo {
        PartitionInfo {
            disk: "/dev/nvme0n1".into(),
            size_bytes: Some(1_000_000_000_000),
            partitions: vec![
                InfoPart { num: 1, uuid: Some("71DD-7353".into()), fstype: "vfat".into(), role: "boot".into() },
                InfoPart { num: 2, uuid: Some("d8ed24d6".into()), fstype: "btrfs".into(), role: "root".into() },
            ],
        }
    }

    fn msrc(name: &str, source: &str, kind: &str, subvol: Option<&str>, members: &[&str]) -> MSource {
        MSource {
            name: name.into(),
            source: source.into(),
            category: "os".into(),
            kind: kind.into(),
            fs: if members.is_empty() {
                None
            } else {
                Some(MFsIdentity {
                    fstype: "btrfs".into(),
                    uuid: "d8ed24d6".into(),
                    label: None,
                    members: members.iter().map(|m| MFsMember { device: (*m).to_string() }).collect(),
                    data_raid: None,
                    meta_raid: None,
                })
            },
            subvol: subvol.map(|s| s.into()),
            methods: vec![],
        }
    }

    fn nsrc(name: &str, captured: &str, subvol: Option<&str>) -> NativeSource {
        NativeSource {
            name: name.into(),
            captured: captured.into(),
            category: "os".into(),
            kind: "tree".into(),
            subvol: subvol.map(|s| s.into()),
            methods: vec![],
            bare_metal: false,
            esp: captured.trim_end_matches('/') == "/boot/efi",
        }
    }

    fn mounts() -> BTreeMap<u32, PathBuf> {
        let mut m = BTreeMap::new();
        m.insert(1u32, PathBuf::from("/mnt/keel-c.aaa"));
        m.insert(2u32, PathBuf::from("/mnt/keel-c.bbb"));
        m
    }

    fn part_of() -> BTreeMap<String, u32> {
        let mut p = BTreeMap::new();
        p.insert("rootfs".to_string(), 2u32);
        p.insert("home".to_string(), 2u32);
        p.insert("efi".to_string(), 1u32);
        p
    }

    #[test]
    fn place_source_uses_fs_member_device() {
        let s = msrc("rootfs", "/", "tree", Some("@"), &["/dev/nvme0n1p2"]);
        assert_eq!(place_source(&s, &info()), Placement::Part(2));
        let e = msrc("efi", "/boot/efi", "efi", None, &["/dev/nvme0n1p1"]);
        assert_eq!(place_source(&e, &info()), Placement::Part(1));
    }

    #[test]
    fn place_source_keel2_falls_back_to_role() {
        // no fs: identity → the captured path's head matches the role
        let s = msrc("root", "/", "tree", None, &[]);
        assert_eq!(place_source(&s, &info()), Placement::Part(2)); // role "root"
        let e = msrc("efi", "/boot/efi", "tree", None, &[]);
        assert_eq!(place_source(&e, &info()), Placement::Part(1)); // role "boot"
    }

    #[test]
    fn place_source_off_disk_when_no_match() {
        // No fs identity, no role match, NO btrfs signal → MANUAL (a tar
        // -only tree from an unresolvable path stays manual — placing it
        // on the root partition would be a guess).
        let s = msrc("odd", "/srv/odd", "tree", None, &[]);
        assert_eq!(place_source(&s, &info()), Placement::OffDisk("/srv/odd".into()));
    }

    /// lab-pc field report 2026-12-19: nested subvolume paths that are not
    /// separately mounted lost their fs identity at capture time (positional
    /// findmnt only matches exact mount targets) → `fs: None` in the
    /// manifest. The btrfs signal (btrfs-send method / subvol name) still
    /// places them on the layout's btrfs partition instead of skipping.
    fn mmethod(engine: &str) -> MMethod {
        MMethod {
            engine: engine.into(),
            ok: true,
            stream_rel: None,
            extra: BTreeMap::new(),
            archive: None,
            repo: None,
            error: None,
            raw_bytes: None,
            snapshot: None,
        }
    }

    #[test]
    fn place_source_btrfs_signal_places_on_btrfs_partition() {
        // /var/lib/portables — head "var" has no role, but the day carries
        // a btrfs-send method → the unique btrfs partition (p2).
        let mut s = msrc("var_lib_portables", "/var/lib/portables", "tree", None, &[]);
        s.methods = vec![mmethod("btrfs-send"), mmethod("tar")];
        assert_eq!(place_source(&s, &info()), Placement::Part(2));
        // /.snapshots — head ".snapshots" has no role → same fallback.
        let mut s = msrc("snapshots", "/.snapshots", "tree", None, &[]);
        s.methods = vec![mmethod("btrfs-send")];
        assert_eq!(place_source(&s, &info()), Placement::Part(2));
        // subvol: present but no btrfs-send method (keel/2-shaped day)
        // → the subvol name alone is the btrfs signal.
        let s = msrc("machines", "/var/lib/machines", "tree", Some("var/lib/machines"), &[]);
        assert_eq!(place_source(&s, &info()), Placement::Part(2));
    }

    #[test]
    fn place_source_btrfs_signal_ambiguous_or_absent_stays_manual() {
        // Several btrfs partitions, no root-role one → ambiguous → MANUAL.
        let info2 = PartitionInfo {
            disk: "/dev/nvme0n1".into(),
            size_bytes: Some(1_000_000_000_000),
            partitions: vec![
                InfoPart { num: 1, uuid: None, fstype: "vfat".into(), role: "boot".into() },
                InfoPart { num: 2, uuid: None, fstype: "btrfs".into(), role: "data".into() },
                InfoPart { num: 3, uuid: None, fstype: "btrfs".into(), role: "home".into() },
            ],
        };
        let mut s = msrc("x", "/var/lib/x", "tree", None, &[]);
        s.methods = vec![mmethod("btrfs-send")];
        assert_eq!(place_source(&s, &info2), Placement::OffDisk("/var/lib/x".into()));
        // …but with a root-role btrfs among them, root wins.
        let info3 = PartitionInfo {
            disk: "/dev/nvme0n1".into(),
            size_bytes: Some(1_000_000_000_000),
            partitions: vec![
                InfoPart { num: 1, uuid: None, fstype: "vfat".into(), role: "boot".into() },
                InfoPart { num: 2, uuid: None, fstype: "btrfs".into(), role: "data".into() },
                InfoPart { num: 3, uuid: None, fstype: "btrfs".into(), role: "root".into() },
            ],
        };
        assert_eq!(place_source(&s, &info3), Placement::Part(3));
        // No btrfs partition at all (ext4 root) → MANUAL even with the
        // signal — there is nowhere btrfs to place it.
        let info4 = PartitionInfo {
            disk: "/dev/nvme0n1".into(),
            size_bytes: Some(1_000_000_000_000),
            partitions: vec![InfoPart {
                num: 1,
                uuid: None,
                fstype: "ext4".into(),
                role: "root".into(),
            }],
        };
        assert_eq!(place_source(&s, &info4), Placement::OffDisk("/var/lib/x".into()));
    }

    #[test]
    fn retarget_root_named_subvol_lands_in_layout_dir() {
        // Packaged root engines (tar/squashfs/borg) unpack INTO the
        // stage-(c) placeholder — generator parity, field round 4
        // (2026-12-17): flat top-level root + default subvol `@` boots
        // into an EMPTY @ → emergency shell.
        let s = nsrc("rootfs", "/", Some("@"));
        let t = retarget_path(&s, 2, &mounts()).unwrap();
        assert_eq!(t, PathBuf::from("/mnt/keel-c.bbb/@"));
    }

    #[test]
    fn retarget_root_without_subvol_lands_at_fs_top() {
        // Non-btrfs / top-level btrfs root: no subvol → the partition
        // mount itself.
        let s = nsrc("rootfs", "/", None);
        let t = retarget_path(&s, 2, &mounts()).unwrap();
        assert_eq!(t, PathBuf::from("/mnt/keel-c.bbb"));
    }

    #[test]
    fn retarget_subvol_lands_in_layout_dir() {
        let s = nsrc("home", "/home", Some("@home"));
        let t = retarget_path(&s, 2, &mounts()).unwrap();
        assert_eq!(t, PathBuf::from("/mnt/keel-c.bbb/@home"));
    }

    #[test]
    fn retarget_esp_lands_at_partition_mount() {
        let s = nsrc("efi", "/boot/efi", None);
        let t = retarget_path(&s, 1, &mounts()).unwrap();
        assert_eq!(t, PathBuf::from("/mnt/keel-c.aaa"));
    }

    #[test]
    fn retarget_unmounted_partition_errors() {
        let s = nsrc("x", "/srv", None);
        assert!(retarget_path(&s, 9, &mounts()).is_err());
    }

    /// nsrc + one restorable method (the engine split needs preferred_method).
    fn nsrc_m(name: &str, captured: &str, subvol: Option<&str>, engine: &str) -> NativeSource {
        let mut s = nsrc(name, captured, subvol);
        s.methods.push(NativeMethod {
            engine: engine.into(),
            ok: true,
            payload: Some(PathBuf::from("/day/payload.zst")),
            payload_present: true,
            repo: None,
            archive: None,
            snapshot: None,
            error: None,
            raw_bytes: None,
        });
        s
    }

    #[test]
    fn retarget_for_btrfs_send_subvol_lands_at_fs_top() {
        // E.0c field finding 2026-12-19: the receive target MUST be the FS
        // top (receive + rename onto the subvol — keel_recv_rename parity).
        // <top>/<sv> would nest the subvol one level too deep, because
        // probe_target recreates the deleted placeholder as a plain dir.
        let s = nsrc_m("home", "/home", Some("@home"), "btrfs-send");
        let t = retarget_for(&s, 2, &mounts(), None).unwrap();
        assert_eq!(t, PathBuf::from("/mnt/keel-c.bbb"));
    }

    #[test]
    fn retarget_for_btrfs_send_root_still_at_fs_top() {
        let s = nsrc_m("rootfs", "/", Some("@"), "btrfs-send");
        let t = retarget_for(&s, 2, &mounts(), None).unwrap();
        assert_eq!(t, PathBuf::from("/mnt/keel-c.bbb"));
    }

    #[test]
    fn retarget_for_packaged_subvol_lands_in_layout_dir() {
        // squashfs/tar/borg extract INTO the stage-(c) placeholder.
        let s = nsrc_m("home", "/home", Some("@home"), "squashfs");
        let t = retarget_for(&s, 2, &mounts(), None).unwrap();
        assert_eq!(t, PathBuf::from("/mnt/keel-c.bbb/@home"));
    }

    #[test]
    fn retarget_for_btrfs_send_without_subvol_lands_at_fs_top() {
        let s = nsrc_m("var_lib_portables", "/var/lib/portables", None, "btrfs-send");
        let t = retarget_for(&s, 2, &mounts(), None).unwrap();
        assert_eq!(t, PathBuf::from("/mnt/keel-c.bbb"));
    }

    #[test]
    fn retarget_for_selection_override_follows_executor_engine() {
        // Kyo field report 2026-12-20 (lab-pc): rootfs selected as squashfs
        // while its preferred method is btrfs-send — retarget MUST follow
        // the SELECTION (what build_steps_selection runs), not preferred_method.
        // squashfs-selected root → layout dir (extract into placeholder);
        // btrfs-send-selected home → FS top (receive + rename).
        use crate::restore::native::dryrun::SelectedSource;
        let mut s = nsrc_m("rootfs", "/", Some("@"), "btrfs-send");
        s.methods.push(NativeMethod {
            engine: "squashfs".into(),
            ok: true,
            payload: Some(PathBuf::from("/day/root.squashfs")),
            payload_present: true,
            repo: None,
            archive: None,
            snapshot: None,
            error: None,
            raw_bytes: None,
        });
        // preferred_method() = btrfs-send (ENGINE_ORDER first) — but the
        // selection says squashfs → retarget must land in the layout dir.
        let sel = vec![SelectedSource { name: "rootfs".into(), method: "squashfs".into(), target: None }];
        let t = retarget_for(&s, 2, &mounts(), Some(&sel)).unwrap();
        assert_eq!(t, PathBuf::from("/mnt/keel-c.bbb/@"), "selection override must win");
        // No selection → preferred method (btrfs-send) → FS top.
        let t2 = retarget_for(&s, 2, &mounts(), None).unwrap();
        assert_eq!(t2, PathBuf::from("/mnt/keel-c.bbb"));
        // Selection naming a source NOT in the day / unknown method → falls
        // back to preferred (build_steps_selection bails later on unknown).
        let sel2 = vec![SelectedSource { name: "other".into(), method: "tar".into(), target: None }];
        let t3 = retarget_for(&s, 2, &mounts(), Some(&sel2)).unwrap();
        assert_eq!(t3, PathBuf::from("/mnt/keel-c.bbb"));
    }

    // default_subvol_path: pure parse of `btrfs subvolume get-default`
    // stdout (E.0c field bug — real outputs from lab-pc 2026-12-19).
    #[test]
    fn default_subvol_path_parses_named_subvol() {
        assert_eq!(
            default_subvol_path("ID 256 gen 9 top level 5 path @\n"),
            Some("@")
        );
        assert_eq!(
            default_subvol_path("ID 260 gen 9 top level 5 path @home"),
            Some("@home")
        );
    }

    #[test]
    fn default_subvol_path_fs_tree_is_none() {
        // After `set-default 5`, get-default prints "ID 5 (FS_TREE)" —
        // no path field → None → "not a placeholder's name" → no re-point.
        assert_eq!(default_subvol_path("ID 5 (FS_TREE)"), None);
        assert_eq!(default_subvol_path(""), None);
        // Deliberately free of the " path " delimiter (an earlier version
        // of this test said "...path field" and matched the delimiter).
        assert_eq!(default_subvol_path("command failed: no such subvolume"), None);
    }

    #[test]
    fn retarget_day_rewrites_captured_paths() {
        let day = NativeDay {
            day_dir: PathBuf::from("/day"),
            host: "testbox".into(),
            completed_utc: "2026-12-18T00:00:00Z".into(),
            complete: true,
            sources: vec![
                NativeSource {
                    name: "gpt".into(),
                    captured: "/dev/nvme0n1".into(),
                    category: "os".into(),
                    kind: "gpt".into(),
                    subvol: None,
                    methods: vec![],
                    bare_metal: true,
                    esp: false,
                },
                nsrc("rootfs", "/", Some("@")),
                nsrc("home", "/home", Some("@home")),
                nsrc("efi", "/boot/efi", None),
            ],
        };
        let out = retarget_day(&day, &part_of(), &mounts(), None).unwrap();
        let cap = |n: &str| out.sources.iter().find(|s| s.name == n).unwrap().captured.clone();
        assert_eq!(cap("gpt"), "/dev/nvme0n1"); // bare-metal untouched
        // Root WITH a named subvol → the layout dir (packaged engines
        // unpack INTO the placeholder — generator parity, field round 4;
        // a btrfs-send root short-circuits to the FS top in retarget_for,
        // never reaching retarget_path).
        assert_eq!(cap("rootfs"), "/mnt/keel-c.bbb/@");
        assert_eq!(cap("home"), "/mnt/keel-c.bbb/@home");
        assert_eq!(cap("efi"), "/mnt/keel-c.aaa");
    }

    #[test]
    fn parse_subvol_oids_reused_for_redefault() {
        // the redefault fixup leans on stage (c)'s parser — pin the shape
        let oids = provision::parse_subvol_oids("ID 256 gen 45 top level 5 path @\nID 257 gen 46 top level 5 path @home");
        assert_eq!(oids.get("@"), Some(&256));
        assert_eq!(oids.get("@home"), Some(&257));
    }

    // --- stage (g) field-bug regression (lab-pc 2026-12-19): a TUI
    // selection carrying off-disk / gpt-efi sources must be filtered out
    // — resolving them against the pruned pipeline day bailed AFTER the
    // wipe ("selection: no source 'var_lib_portables' in this day"). ---
    fn nsrc_f(name: &str, kind: &str, bare_metal: bool) -> NativeSource {
        NativeSource {
            name: name.into(),
            captured: "/x".into(),
            category: "os".into(),
            kind: kind.into(),
            subvol: None,
            methods: vec![],
            bare_metal,
            esp: false,
        }
    }

    #[test]
    fn filter_baremetal_selection_drops_unplaceable_keeps_placed() {
        use crate::restore::native::dryrun::SelectedSource;
        let d = NativeDay {
            day_dir: PathBuf::from("/day"),
            host: "lab-pc".into(),
            completed_utc: String::new(),
            complete: true,
            sources: vec![
                nsrc_f("rootfs", "tree", false),
                nsrc_f("var_lib_portables", "tree", false),
                nsrc_f("gpt-nvme0n1", "gpt", true),
            ],
        };
        let mut part_of = BTreeMap::new();
        part_of.insert("rootfs".to_string(), 2u32);
        let sel = vec![
            SelectedSource { name: "rootfs".into(), method: "btrfs-send".into(), target: None },
            SelectedSource { name: "var_lib_portables".into(), method: "tar".into(), target: None },
            SelectedSource { name: "gpt-nvme0n1".into(), method: "gpt".into(), target: None },
            SelectedSource { name: "stale-src".into(), method: "tar".into(), target: None },
        ];
        let (kept, dropped) = filter_baremetal_selection(&d, &part_of, sel);
        let kept_names: Vec<&str> = kept.iter().map(|s| s.name.as_str()).collect();
        // placed kept; unknown-to-day kept (validate_selection's job — it
        // bails pre-wipe on stale names, this filter must not hide them).
        assert_eq!(kept_names, vec!["rootfs", "stale-src"], "placed + unknown kept");
        let dropped_names: Vec<&str> = dropped.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(dropped_names, vec!["var_lib_portables", "gpt-nvme0n1"], "off-disk + gpt dropped");
        assert!(dropped.iter().all(|(_, why)| !why.is_empty()));
    }

    // silence unused-import warnings for test-only helpers
    #[allow(dead_code)]
    fn _unused() {
        let _ = MMethod::default();
        let _ = NativeMethod {
            engine: String::new(),
            ok: false,
            payload: None,
            payload_present: false,
            repo: None,
            archive: None,
            snapshot: None,
            error: None,
            raw_bytes: None,
        };
    }
}

#[cfg(test)]
mod layout_check_tests {
    use super::layout_check;
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    fn exp(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn mk(p: &Path) {
        fs::create_dir_all(p).unwrap();
    }

    /// The Kyo 2026-12-20 field case: root `@` placeholder holding the
    /// stage-(c) nested-subvol layout (`var/lib/portables`, `var/lib/
    /// machines`, `.snapshots`) — pure layout, must PASS.
    #[test]
    fn nested_subvol_layout_passes() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-ok-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp.join("var/lib/portables"));
        mk(&tmp.join("var/lib/machines"));
        mk(&tmp.join(".snapshots"));
        let e = exp(&["@", "@/var/lib/portables", "@/var/lib/machines", "@/.snapshots", "@/home"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_ok(), "pure stage-(c) layout must pass: {r:?}");
    }

    #[test]
    fn empty_placeholder_passes() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp);
        let e = exp(&["@", "@/var/lib/portables"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_ok(), "empty placeholder must pass: {r:?}");
    }

    #[test]
    fn stray_file_refused() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-file-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp);
        fs::write(tmp.join("secret.txt"), b"x").unwrap();
        let e = exp(&["@", "@/var/lib/portables"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_err(), "a file inside the placeholder must refuse");
        assert!(r.unwrap_err().to_string().contains("secret.txt"));
    }

    #[test]
    fn stray_dir_refused() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp.join("etc"));
        let e = exp(&["@", "@/var/lib/portables"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_err(), "a dir that is not an ancestor of any expected subvol must refuse");
    }

    #[test]
    fn populated_expected_subvol_refused() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-pop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp.join("var/lib/portables"));
        fs::write(tmp.join("var/lib/portables/data.img"), b"x").unwrap();
        let e = exp(&["@", "@/var/lib/portables"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_err(), "a populated expected subvol holds real data — must refuse");
    }

    #[test]
    fn populated_unexpected_subvol_refused() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-popu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        // `var/lib/portables` is NOT in expected → it is a stray dir, and
        // even empty it refuses; with content it must refuse doubly.
        mk(&tmp.join("var/lib/portables"));
        fs::write(tmp.join("var/lib/portables/x"), b"x").unwrap();
        let e = exp(&["@", "@/machines"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_err(), "unexpected subtree must refuse");
    }
}
