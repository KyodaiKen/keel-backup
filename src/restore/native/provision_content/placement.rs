//! twin: restore/gen/aux.rs `bash_aux` — placement rules, restore/TWIN.md
//! (pair "aux placement").
//!
//! Provision PLACEMENT + retargeting: where each source's content lands on
//! the provisioned disk (Placement, place_source, DayPlacement, placement_table,
//! filter_baremetal_selection) and how captured paths are retargeted onto the
//! provisioned mounts (retarget_path/for/day, effective_engine). Pure
//! decision logic — no disk writes here.
//! Split out of the monolithic provision_content.rs (refactor phase 1,
//! 2026-12-25).


use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::restore::native::provision;
use crate::restore::native::{NativeDay, NativeSource};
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
    selection: Option<&[crate::restore::native::dryrun::SelectedSource]>,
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

pub(crate) fn retarget_day(
    day: &NativeDay,
    part_of: &BTreeMap<String, u32>,
    mounts: &BTreeMap<u32, PathBuf>,
    selection: Option<&[crate::restore::native::dryrun::SelectedSource]>,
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
pub(crate) fn effective_engine(
    src: &NativeSource,
    selection: Option<&[crate::restore::native::dryrun::SelectedSource]>,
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
    sel: Vec<crate::restore::native::dryrun::SelectedSource>,
) -> (Vec<crate::restore::native::dryrun::SelectedSource>, Vec<(String, String)>) {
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
