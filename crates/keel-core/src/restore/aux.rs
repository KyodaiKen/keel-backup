//! Aux-source placement planning: classify every captured tree
//! source (other than the OS root and /boot*) into a restore placement.

use crate::restore::model::{pick_artifact, MSource};

/// What the generated RESTORE.sh should do with one captured tree source
/// beyond the OS root itself (which `generate` handles separately).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AuxPlan {
    /// Same filesystem as the OS root, single-level subvolume → receive the
    /// stream on the OS disk and rename the received subvolume to `subvol`
    /// (fstab mounts it by that name; a stream left under the snapshot's
    /// name silently breaks the first boot).
    IntoRoot {
        name: String,
        source: String,
        artifact: String,
        subvol: String,
    },
    /// Same filesystem as the OS root, but the day has no btrfs stream —
    /// only a packaged artifact (#19). The script creates the
    /// subvolume on the OS disk and unpacks the archive into it, so a
    /// squashfs/tar-only capture is still placed fully automatically.
    IntoRootPackaged {
        name: String,
        source: String,
        artifact: String,
        /// Packager of the artifact: `tar` or `squashfs`.
        engine: String,
        subvol: String,
    },
    /// Different filesystem → build a fresh FS on user-selected target
    /// disk(s) (`--fs-disk <name>=/dev/…`, one per member), recreate the
    /// captured RAID profile, stamp the captured UUID, receive the stream.
    /// A top-level capture (subvol None) is flattened so the FS top holds
    /// the data — fstab mounts subvol=/ by default.
    FreshFs {
        name: String,
        source: String,
        artifact: String,
        uuid: String,
        fstype: String,
        label: Option<String>,
        members: usize,
        data_raid: Option<String>,
        meta_raid: Option<String>,
        /// Captured subvolume name (None = top-level capture → flatten).
        subvol: Option<String>,
        /// #19: when the day has no btrfs stream, this carries the
        /// packaged engine (`tar`/`squashfs`) of `artifact` — the script
        /// creates the subvolume (or unpacks straight in, top-level) and
        /// unpacks the archive instead of receiving a stream.
        packaged: Option<String>,
    },
    /// Same filesystem as the OS root, non-btrfs (ext4/xfs directory tree):
    /// the tree belongs inside the restored root, not on its own disk — the
    /// whole-tree archive is unpacked into `$MROOT/<target>` after the OS
    /// restore (`target` = source path without the leading `/`).
    IntoRootFs {
        name: String,
        source: String,
        artifact: String,
        /// Packager of the artifact: `tar` or `squashfs`.
        engine: String,
        fstype: String,
        /// Path relative to `$MROOT` (e.g. `/srv` → `srv`).
        target: String,
    },
    /// Separate non-btrfs filesystem (ext4/xfs) → build a fresh single-device
    /// FS on a user-selected target disk (`--fs-disk <name>=/dev/…`), stamp
    /// the captured UUID + label, then unpack the tar (or unsquashfs) artifact
    /// into it. The tree capture is whole-tree (tar from the mount root), so
    /// no flattening/renaming is needed — the archive unpacks straight in.
    FreshGeneric {
        name: String,
        source: String,
        artifact: String,
        /// Packager of the artifact: `tar` or `squashfs`.
        engine: String,
        fstype: String,
        uuid: String,
        label: Option<String>,
    },
    /// borg-only capture on the SAME filesystem as the OS root, single-level
    /// subvolume (Kyo field bug 2026-12-18: home/data were borg-only and got
    /// marked MANUAL "by design" — but with repo discovery + pre-wipe
    /// validation in place, a borg archive is a first-class placement
    /// artifact). The script creates the subvolume on the OS disk and
    /// extracts the archive into it.
    IntoRootBorg {
        name: String,
        source: String,
        /// Captured repo path (normalized at plan time; re-discovered at
        /// restore time when the backup disk is mounted elsewhere).
        repo: String,
        archive: String,
        /// Leading path components to strip on extract (the snapshot
        /// path's component count — `/.keel-rootfs` → 1, `/mnt/.keel-x` →
        /// 2, `/boot/efi` → 2). 0 = keel/2, unknown shape, extract as-is.
        strip: usize,
        /// Subvolume name to create on the OS disk (fstab mounts by it).
        subvol: String,
    },
    /// borg-only capture on a SEPARATE btrfs filesystem → fresh target
    /// disk(s) (`--fs-disk`), captured RAID profile + UUID stamped, the
    /// subvolume created (or the tree unpacked straight in, top-level) and
    /// the borg archive extracted into it.
    FreshFsBorg {
        name: String,
        source: String,
        repo: String,
        archive: String,
        /// Leading path components to strip on extract (see IntoRootBorg).
        strip: usize,
        uuid: String,
        label: Option<String>,
        members: usize,
        data_raid: Option<String>,
        meta_raid: Option<String>,
        /// Captured subvolume name (None = top-level capture → unpack in).
        subvol: Option<String>,
    },
    /// borg-only non-btrfs tree on the SAME filesystem as the OS root →
    /// extract into `$MROOT/<target>` after the OS restore.
    IntoRootFsBorg {
        name: String,
        source: String,
        repo: String,
        archive: String,
        /// Leading path components to strip on extract (see IntoRootBorg).
        strip: usize,
        /// Path relative to `$MROOT` (e.g. `/srv` → `srv`).
        target: String,
    },
    /// borg-only non-btrfs tree on a separate filesystem → fresh single-
    /// device FS on a user-selected target disk, captured UUID + label
    /// stamped, the borg archive extracted into it.
    FreshGenericBorg {
        name: String,
        source: String,
        repo: String,
        archive: String,
        /// Leading path components to strip on extract (see IntoRootBorg).
        strip: usize,
        fstype: String,
        uuid: String,
        label: Option<String>,
    },
    /// Cannot be placed automatically — the script prints a manual hint.
    Manual {
        name: String,
        source: String,
        reason: String,
    },
}

/// (repo, archive, strip) of the first successful borg method of a source —
/// the aux borg placement fallback (field bug 2026-12-18). The repo is
/// normalized (clean_repo): a trailing-slash path breaks the RESTORE.sh
/// basename derivation. `strip` = the snapshot path's component count
/// (the archive stores full paths — `/mnt/.keel-x` needs strip 2, a
/// hardcoded 1 nested the contents one level too deep; Kyo field bug
/// 2026-12-18).
fn pick_borg(s: &MSource) -> Option<(String, String, usize)> {
    s.methods
        .iter()
        .find(|m| m.ok && m.engine == "borg" && m.repo.is_some() && m.archive.is_some())
        .map(|m| {
            (
                crate::manifest::clean_repo(m.repo.as_deref().unwrap()),
                m.archive.clone().unwrap(),
                crate::restore::model::borg_strip_components(&s.kind, m.snapshot.as_deref()),
            )
        })
}

/// Classify every capturable tree source (other than the OS root and the
/// /boot* trees, which `generate` handles) into a restore placement.
///
/// `root_uuid` is the filesystem UUID of the OS-root entry's `fs` identity
/// (None on keel/2 manifests or when resolution failed) — it is what tells
/// a same-fs subvolume (rename in place) from a separate filesystem (fresh
/// target disks).
pub(crate) fn plan_aux(entries: &[MSource], root_uuid: Option<&str>) -> Vec<AuxPlan> {
    let mut out = Vec::new();
    for s in entries {
        // bare-metal kinds and the OS/boot trees have their own sections
        if matches!(s.kind.as_str(), "gpt" | "efi" | "creds") {
            continue;
        }
        if s.source == "/" || s.source.starts_with("/boot") {
            continue;
        }
        // keel/2 manifests have kind "" — fall back to "has a packager".
        let is_tree = s.kind == "tree"
            || (s.kind.is_empty()
                && s.methods
                    .iter()
                    .any(|m| matches!(m.engine.as_str(), "btrfs-send" | "tar" | "squashfs")));
        if !is_tree {
            continue;
        }

        let fs = match &s.fs {
            Some(f) => f,
            None => {
                out.push(AuxPlan::Manual {
                    name: s.name.clone(),
                    source: s.source.clone(),
                    reason: "no filesystem identity in the manifest (keel/2 day?) — place the stream manually".into(),
                });
                continue;
            }
        };

        // A btrfs subvolume name can never be empty, so `Some("")` / whitespace
        // is a data error meaning "top-level / unknown". Normalize to None so we
        // never emit an empty `subvol=` mount option or an empty rename target.
        let subvol = s.subvol.as_deref().map(str::trim).filter(|v| !v.is_empty());

        if fs.fstype == "btrfs" {
            // The btrfs planner places btrfs streams; a packaged-only day
            // (squashfs/tar, #19) is still auto-placeable — the
            // subvolume gets created and the archive unpacked into it; a
            // borg-only day (field bug 2026-12-18) extracts the archive
            // into the placed subvolume instead. Priority: btrfs-send →
            // squashfs/tar → borg (borg needs repo + passphrase at restore
            // time, so it sits last).
            let packaged = pick_artifact(s, &["squashfs", "tar"]);
            let (artifact, pack_engine) = match pick_artifact(s, &["btrfs-send"]) {
                Some((_, a)) => (a, None),
                None => match &packaged {
                    Some((e, a)) => (a.clone(), Some(e.clone())),
                    None => {
                        if let Some((repo, archive, strip)) = pick_borg(s) {
                            let root_uuid = match root_uuid {
                                Some(u) => u,
                                None => {
                                    out.push(AuxPlan::Manual {
                                        name: s.name.clone(),
                                        source: s.source.clone(),
                                        reason: "no root filesystem UUID in the manifest — cannot tell same-fs subvolume from separate filesystem".into(),
                                    });
                                    continue;
                                }
                            };
                            if fs.uuid == root_uuid {
                                match subvol {
                                    Some(sv) if !sv.contains('/') => out.push(AuxPlan::IntoRootBorg {
                                        name: s.name.clone(),
                                        source: s.source.clone(),
                                        repo,
                                        archive,
                                        strip,
                                        subvol: sv.to_string(),
                                    }),
                                    Some(sv) => out.push(AuxPlan::Manual {
                                        name: s.name.clone(),
                                        source: s.source.clone(),
                                        reason: format!("nested subvolume path '{sv}' — create the subvolume chain manually, then `borg extract --strip-components N` (N = the capture path's component count) the archive into it"),
                                    }),
                                    None => out.push(AuxPlan::Manual {
                                        name: s.name.clone(),
                                        source: s.source.clone(),
                                        reason: "top-level capture on the OS filesystem — its content is already part of the rootfs capture".into(),
                                    }),
                                }
                            } else {
                                let members = fs.members.len().max(1);
                                out.push(AuxPlan::FreshFsBorg {
                                    name: s.name.clone(),
                                    source: s.source.clone(),
                                    repo,
                                    archive,
                                    strip,
                                    uuid: fs.uuid.clone(),
                                    label: fs.label.clone(),
                                    members,
                                    data_raid: fs.data_raid.clone(),
                                    meta_raid: fs.meta_raid.clone(),
                                    subvol: subvol.map(|v| v.to_string()),
                                });
                            }
                            continue;
                        }
                        let reason = if s.methods.iter().any(|m| m.ok && m.engine == "borg") {
                            "borg capture incomplete (no repo/archive recorded) — extract it from the repo manually (borg extract <repo>::<archive>)".to_string()
                        } else if s.methods.iter().any(|m| m.ok) {
                            let found: Vec<&str> = s.methods.iter().filter(|m| m.ok).map(|m| m.engine.as_str()).collect();
                            format!("btrfs source but this day only has {} artifact(s) — re-capture with a btrfs stream, or place {} manually", found.join(", "), found.join(", "))
                        } else {
                            "no successful method produced a restorable artifact".to_string()
                        };
                        out.push(AuxPlan::Manual { name: s.name.clone(), source: s.source.clone(), reason });
                        continue;
                    }
                },
            };
            let root_uuid = match root_uuid {
                Some(u) => u,
                None => {
                    out.push(AuxPlan::Manual {
                        name: s.name.clone(),
                        source: s.source.clone(),
                        reason: "no root filesystem UUID in the manifest — cannot tell same-fs subvolume from separate filesystem".into(),
                    });
                    continue;
                }
            };

            if fs.uuid == root_uuid {
                // Same filesystem as the OS root: a named single-level subvolume
                // can be renamed into place after receiving (or, for a
                // packaged-only day, created + unpacked into — #19).
                match subvol {
                    Some(sv) if !sv.contains('/') => {
                        if let Some(eng) = pack_engine {
                            out.push(AuxPlan::IntoRootPackaged {
                                name: s.name.clone(),
                                source: s.source.clone(),
                                artifact,
                                engine: eng,
                                subvol: sv.to_string(),
                            });
                        } else {
                            out.push(AuxPlan::IntoRoot {
                                name: s.name.clone(),
                                source: s.source.clone(),
                                artifact,
                                subvol: sv.to_string(),
                            });
                        }
                    }
                    Some(sv) => out.push(AuxPlan::Manual {
                        name: s.name.clone(),
                        source: s.source.clone(),
                        reason: format!("nested subvolume path '{sv}' — create the subvolume chain manually after receiving"),
                    }),
                    None => out.push(AuxPlan::Manual {
                        name: s.name.clone(),
                        source: s.source.clone(),
                        reason: "top-level capture on the OS filesystem — its content is already part of the rootfs stream".into(),
                    }),
                }
            } else {
                // Separate filesystem → fresh target disks, captured UUID stamped.
                let members = fs.members.len().max(1);
                out.push(AuxPlan::FreshFs {
                    name: s.name.clone(),
                    source: s.source.clone(),
                    artifact,
                    uuid: fs.uuid.clone(),
                    fstype: fs.fstype.clone(),
                    label: fs.label.clone(),
                    members,
                    data_raid: fs.data_raid.clone(),
                    meta_raid: fs.meta_raid.clone(),
                    subvol: subvol.map(|v| v.to_string()),
                    packaged: pack_engine,
                });
            }
        } else if matches!(fs.fstype.as_str(), "ext4" | "xfs") {
            // Separate single-device ext4/xfs → fresh target disk, UUID +
            // label stamped, tar/squashfs artifact unpacked straight in.
            let (engine, artifact) = match pick_artifact(s, &["tar", "squashfs"]) {
                Some(pair) => pair,
                None => {
                    // borg fallback (field bug 2026-12-18) — same placement
                    // rules as the tar/squashfs paths below.
                    if let Some((repo, archive, strip)) = pick_borg(s) {
                        if let Some(ru) = root_uuid {
                            if fs.uuid == ru {
                                out.push(AuxPlan::IntoRootFsBorg {
                                    name: s.name.clone(),
                                    source: s.source.clone(),
                                    repo,
                                    archive,
                                    strip,
                                    target: s.source.trim_start_matches('/').to_string(),
                                });
                                continue;
                            }
                        }
                        if fs.members.len() != 1 {
                            out.push(AuxPlan::Manual {
                                name: s.name.clone(),
                                source: s.source.clone(),
                                reason: format!("{} devices under a {} filesystem — a stacked array (mdraid/LVM/zpool); assemble it manually, then `borg extract` the archive into it", fs.members.len(), fs.fstype),
                            });
                            continue;
                        }
                        out.push(AuxPlan::FreshGenericBorg {
                            name: s.name.clone(),
                            source: s.source.clone(),
                            repo,
                            archive,
                            strip,
                            fstype: fs.fstype.clone(),
                            uuid: fs.uuid.clone(),
                            label: fs.label.clone(),
                        });
                        continue;
                    }
                    let reason = if s.methods.iter().any(|m| m.ok && m.engine == "borg") {
                        "borg capture incomplete (no repo/archive recorded) — extract it from the repo manually (borg extract <repo>::<archive>)".to_string()
                    } else if s.methods.iter().any(|m| m.ok) {
                        let found: Vec<&str> = s.methods.iter().filter(|m| m.ok).map(|m| m.engine.as_str()).collect();
                        format!("{} filesystem — restore needs a tar/squashfs/borg archive, this day only has: {}", fs.fstype, found.join(", "))
                    } else {
                        format!("{} filesystem — no successful method produced a restorable artifact", fs.fstype)
                    };
                    out.push(AuxPlan::Manual { name: s.name.clone(), source: s.source.clone(), reason });
                    continue;
                }
            };
            // Same filesystem as the OS root: the tree belongs inside the
            // restored root, not on its own disk — unpack the whole-tree
            // archive into $MROOT<source> after the OS restore.
            if let Some(ru) = root_uuid {
                if fs.uuid == ru {
                    out.push(AuxPlan::IntoRootFs {
                        name: s.name.clone(),
                        source: s.source.clone(),
                        artifact,
                        engine,
                        fstype: fs.fstype.clone(),
                        target: s.source.trim_start_matches('/').to_string(),
                    });
                    continue;
                }
            }
            // ext4/xfs are single-device; >1 member means a stacked array
            // (mdraid/LVM/zpool) under the FS — assembly is out of scope.
            if fs.members.len() != 1 {
                out.push(AuxPlan::Manual {
                    name: s.name.clone(),
                    source: s.source.clone(),
                    reason: format!("{} devices under a {} filesystem — a stacked array (mdraid/LVM/zpool); assemble it manually, then re-run restore with --fs-disk {}=<assembled device>", fs.members.len(), fs.fstype, s.name),
                });
                continue;
            }
            out.push(AuxPlan::FreshGeneric {
                name: s.name.clone(),
                source: s.source.clone(),
                artifact,
                engine,
                fstype: fs.fstype.clone(),
                uuid: fs.uuid.clone(),
                label: fs.label.clone(),
            });
        } else {
            // zfs / f2fs / ufs / … — no generator yet; give the exact manual
            // path (create + mount the FS on the target, then unpack).
            let reason = match pick_artifact(s, &["tar", "squashfs"]) {
                Some((eng, a)) => format!(
                    "{} filesystem — no automatic generator; on the target create/mount the {} filesystem, then unpack {a} ({eng}) into it",
                    fs.fstype, fs.fstype
                ),
                None => {
                    if s.methods.iter().any(|m| m.ok && m.engine == "borg") {
                        "only a borg archive — offsite by design; extract it from the repo manually (borg extract <repo>::<archive>)".to_string()
                    } else {
                        format!("{} filesystem — no successful method produced a restorable artifact", fs.fstype)
                    }
                }
            };
            out.push(AuxPlan::Manual { name: s.name.clone(), source: s.source.clone(), reason });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restore::model::{MFsIdentity, MFsMember, MMethod, MSource};

    fn fs_member(dev: &str) -> MFsMember {
        MFsMember { device: dev.into() }
    }

    fn btrfs_fs(uuid: &str, members: Vec<MFsMember>, data: Option<&str>, meta: Option<&str>) -> MFsIdentity {
        MFsIdentity {
            fstype: "btrfs".into(),
            uuid: uuid.into(),
            label: None,
            members,
            data_raid: data.map(|s| s.into()),
            meta_raid: meta.map(|s| s.into()),
        }
    }

    fn tree_src(name: &str, source: &str, fs: Option<MFsIdentity>, subvol: Option<&str>, engine: &str, ok: bool) -> MSource {
        MSource {
            name: name.into(),
            source: source.into(),
            category: "data".into(),
            kind: "tree".into(),
            fs,
            subvol: subvol.map(|s| s.into()),
            methods: vec![MMethod {
                engine: engine.into(),
                ok,
                stream_rel: if ok { Some("data/x.zst".into()) } else { None },
                extra: Default::default(),
                ..Default::default()
            }],
        }
    }

    /// keel/3 borg-only source: no stream, but repo + archive recorded.
    fn borg_src(name: &str, source: &str, fs: Option<MFsIdentity>, subvol: Option<&str>, repo: &str, archive: &str) -> MSource {
        let mut s = tree_src(name, source, fs, subvol, "borg", true);
        // borg carries no day-dir stream — the archive lives in the repo
        s.methods[0].stream_rel = None;
        s.methods[0].repo = Some(repo.into());
        s.methods[0].archive = Some(archive.into());
        s
    }

    const ROOT_UUID: &str = "c9128c9a-51e9-42fd-aaaa-7874cff6d0f3";

    #[test]
    fn plan_aux_same_fs_subvol_is_into_root() {
        // A named subvolume on the same filesystem as the OS root → rename in place.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("home", "/home", Some(fs), Some("home"), "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert_eq!(plans.len(), 1);
        match &plans[0] {
            AuxPlan::IntoRoot { name, subvol, artifact, .. } => {
                assert_eq!(name, "home");
                assert_eq!(subvol, "home");
                assert_eq!(artifact, "data/x.zst");
            }
            other => panic!("expected IntoRoot, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_same_fs_squashfs_only_is_packaged_into_root() {
        // #19: no btrfs stream, but an ok squashfs artifact on the OS
        // filesystem → create the subvolume + unsquashfs into it.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("mnt_data", "/mnt/data", Some(fs), Some("data"), "squashfs", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert_eq!(plans.len(), 1);
        match &plans[0] {
            AuxPlan::IntoRootPackaged { name, engine, subvol, artifact, source, .. } => {
                assert_eq!(name, "mnt_data");
                assert_eq!(source, "/mnt/data");
                assert_eq!(engine, "squashfs");
                assert_eq!(subvol, "data");
                assert_eq!(artifact, "data/x.zst");
            }
            other => panic!("expected IntoRootPackaged, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_btrfs_stream_wins_over_packaged() {
        // Both methods ok → the btrfs stream stays preferred (receive+rename);
        // the packaged variant is only the fallback.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        let mut src = tree_src("home", "/home", Some(fs), Some("home"), "btrfs-send", true);
        src.methods.push(MMethod {
            engine: "squashfs".into(),
            ok: true,
            stream_rel: Some("data/home.squashfs".into()),
            extra: Default::default(),
            ..Default::default()
        });
        let plans = plan_aux(&[src], Some(ROOT_UUID));
        assert!(matches!(plans[0], AuxPlan::IntoRoot { .. }), "got {:?}", plans[0]);
    }

    #[test]
    fn plan_aux_separate_fs_squashfs_only_is_packaged_fresh() {
        // #19: separate btrfs device, squashfs-only day → FreshFs with
        // the packaged engine carried along (create subvol + unpack).
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc",
            vec![fs_member("/dev/nvme1n1p4")], None, None);
        let entries = vec![tree_src("data", "/mnt/data2", Some(fs), Some("data"), "squashfs", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert_eq!(plans.len(), 1);
        match &plans[0] {
            AuxPlan::FreshFs { packaged, subvol, artifact, .. } => {
                assert_eq!(packaged.as_deref(), Some("squashfs"));
                assert_eq!(subvol.as_deref(), Some("data"));
                assert_eq!(artifact, "data/x.zst");
            }
            other => panic!("expected FreshFs, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_separate_fs_is_fresh() {
        // A different filesystem (the data array) → fresh target disks.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc",
            vec![fs_member("/dev/nvme0n1"), fs_member("/dev/nvme2n1")],
            Some("raid0"), Some("raid1"));
        let entries = vec![tree_src("data", "/mnt/data", Some(fs), None, "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert_eq!(plans.len(), 1);
        match &plans[0] {
            AuxPlan::FreshFs { name, members, data_raid, meta_raid, uuid, .. } => {
                assert_eq!(name, "data");
                assert_eq!(*members, 2);
                assert_eq!(data_raid.as_deref(), Some("raid0"));
                assert_eq!(meta_raid.as_deref(), Some("raid1"));
                assert_eq!(uuid, "4e9169ee-0de2-4cb8-bab9-a1b109ea26cc");
            }
            other => panic!("expected FreshFs, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_empty_subvol_is_treated_as_top_level() {
        // `subvol: ""` (a data error — btrfs names are never empty) on a
        // separate fs must normalize to top-level (FreshFs subvol None), not
        // an empty rename target.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc",
            vec![fs_member("/dev/nvme0n1"), fs_member("/dev/nvme2n1")],
            Some("raid0"), Some("raid1"));
        let entries = vec![tree_src("data", "/mnt/data", Some(fs), Some(""), "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::FreshFs { subvol, .. } => assert!(subvol.is_none(), "empty subvol → top-level, got {subvol:?}"),
            other => panic!("expected FreshFs, got {other:?}"),
        }
        // Same on the OS filesystem → top-level → Manual (content in rootfs stream).
        let fs_root = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("x", "/mnt/x", Some(fs_root), Some("   "), "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "whitespace subvol on root fs → manual");
    }

    #[test]
    fn plan_aux_nested_subvol_is_manual() {
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("machines", "/var/lib/machines", Some(fs), Some("var/lib/machines"), "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "nested subvol needs manual placement");
    }

    #[test]
    fn plan_aux_top_level_on_root_fs_is_manual() {
        // Top-level capture on the OS filesystem → already in the rootfs stream.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![tree_src("roottop", "/mnt/sometop", Some(fs), None, "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "top-level on root fs is manual");
    }

    #[test]
    fn plan_aux_skips_os_boot_and_bare_metal() {
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![
            tree_src("rootfs", "/", Some(fs.clone()), Some("root"), "btrfs-send", true),
            tree_src("boot", "/boot", Some(fs.clone()), None, "btrfs-send", true),
            MSource { name: "gpt".into(), source: "/dev/nvme1n1".into(), category: "os".into(), kind: "gpt".into(), fs: None, subvol: None, methods: vec![] },
            MSource { name: "efi".into(), source: "efi".into(), category: "os".into(), kind: "efi".into(), fs: None, subvol: None, methods: vec![] },
            MSource { name: "creds".into(), source: "creds".into(), category: "extra".into(), kind: "creds".into(), fs: None, subvol: None, methods: vec![] },
        ];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(plans.is_empty(), "OS/boot/bare-metal/creds must not appear: {plans:?}");
    }

    #[test]
    fn plan_aux_borg_only_separate_fs_is_fresh_borg() {
        // Field bug 2026-12-18: a borg-only capture is a first-class
        // placement artifact (was: Manual "offsite by design"). Separate
        // btrfs filesystem → FreshFsBorg with the RAID profile carried.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc", vec![fs_member("/dev/nvme0n1")], Some("raid0"), Some("raid1"));
        let entries = vec![borg_src("data", "/mnt/data", Some(fs), None, "/mnt/backup/borg-test/", "test-data-2026")];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::FreshFsBorg { repo, archive, strip, subvol, data_raid, .. } => {
                assert_eq!(repo, "/mnt/backup/borg-test", "repo normalized (clean_repo)");
                assert_eq!(archive, "test-data-2026");
                assert_eq!(*strip, 1, "keel/3 tree, no snapshot recorded → legacy strip-1 fallback");
                assert!(subvol.is_none());
                assert_eq!(data_raid.as_deref(), Some("raid0"));
            }
            other => panic!("expected FreshFsBorg, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_borg_strip_follows_snapshot_path_components() {
        // Field bug 2026-12-18 (latent): borg archives store the FULL
        // capture path — `/mnt/.keel-mnt_data` has TWO components, so a
        // hardcoded strip-1 nested the contents one level too deep (the
        // ESP `/boot/efi` case: `efi/efi/...` → unbootable ESP).
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc", vec![fs_member("/dev/nvme0n1")], None, None);
        let mut s = borg_src("data", "/mnt/data", Some(fs), None, "/mnt/backup/borg-test", "test-data");
        s.methods[0].snapshot = Some("/mnt/.keel-mnt_data".into());
        let plans = plan_aux(&[s], Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::FreshFsBorg { strip, .. } => assert_eq!(*strip, 2, "2-component snapshot path → strip 2"),
            other => panic!("expected FreshFsBorg, got {other:?}"),
        }
        // Single-component snapshot → strip 1 (the rootfs/home case).
        let fs2 = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        let mut s2 = borg_src("home", "/home", Some(fs2), Some("home"), "/mnt/backup/borg-test", "test-home");
        s2.methods[0].snapshot = Some("/.keel-home".into());
        let plans2 = plan_aux(&[s2], Some(ROOT_UUID));
        match &plans2[0] {
            AuxPlan::IntoRootBorg { strip, .. } => assert_eq!(*strip, 1),
            other => panic!("expected IntoRootBorg, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_borg_only_same_fs_subvol_is_into_root_borg() {
        // Kyo's actual field shape: /home + /mnt/data as named subvols on
        // the OS btrfs, borg-only → IntoRootBorg (create subvol + extract).
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], Some("single"), Some("single"));
        let entries = vec![
            borg_src("home", "/home", Some(fs.clone()), Some("home"), "/mnt/backup/borg-test", "test-home-2026"),
            borg_src("mnt_data", "/mnt/data", Some(fs), Some("data"), "/mnt/backup/borg-test", "test-mnt_data-2026"),
        ];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert_eq!(plans.len(), 2);
        match &plans[0] {
            AuxPlan::IntoRootBorg { name, subvol, repo, archive, .. } => {
                assert_eq!(name, "home");
                assert_eq!(subvol, "home");
                assert_eq!(repo, "/mnt/backup/borg-test");
                assert_eq!(archive, "test-home-2026");
            }
            other => panic!("expected IntoRootBorg, got {other:?}"),
        }
        match &plans[1] {
            AuxPlan::IntoRootBorg { name, subvol, .. } => {
                assert_eq!(name, "mnt_data");
                assert_eq!(subvol, "data");
            }
            other => panic!("expected IntoRootBorg, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_btrfs_stream_wins_over_borg() {
        // Priority: btrfs-send → squashfs/tar → borg. A day carrying both a
        // btrfs stream and a borg archive places via the stream.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        let mut s = tree_src("home", "/home", Some(fs), Some("home"), "btrfs-send", true);
        let mut bm = MMethod { engine: "borg".into(), ok: true, stream_rel: None, extra: Default::default(), ..Default::default() };
        bm.repo = Some("/mnt/backup/borg".into());
        bm.archive = Some("test-home".into());
        s.methods.push(bm);
        let plans = plan_aux(&[s], Some(ROOT_UUID));
        assert!(matches!(plans[0], AuxPlan::IntoRoot { .. }), "got {:?}", plans[0]);
    }

    #[test]
    fn plan_aux_borg_without_repo_or_archive_stays_manual() {
        // A failed/incomplete borg method (no repo/archive recorded) cannot
        // be placed → manual hint, but the reason must say WHY.
        let fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        let entries = vec![tree_src("home", "/home", Some(fs), Some("home"), "borg", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::Manual { reason, .. } => assert!(reason.contains("incomplete"), "reason should explain: {reason}"),
            other => panic!("expected Manual, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_ext4_borg_placements() {
        // ext4 on the OS root fs → IntoRootFsBorg; ext4 elsewhere →
        // FreshGenericBorg.
        let mut fs_same = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        fs_same.fstype = "ext4".into();
        let plans = plan_aux(&[borg_src("srv", "/srv", Some(fs_same), None, "/mnt/backup/borg", "test-srv")], Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::IntoRootFsBorg { target, repo, strip, .. } => {
                assert_eq!(target, "srv");
                assert_eq!(repo, "/mnt/backup/borg");
                assert_eq!(*strip, 1);
            }
            other => panic!("expected IntoRootFsBorg, got {other:?}"),
        }
        let mut fs_sep = btrfs_fs("ext4-uuid", vec![fs_member("/dev/sdb1")], None, None);
        fs_sep.fstype = "ext4".into();
        fs_sep.label = Some("srvdx".into());
        let plans = plan_aux(&[borg_src("srv", "/srv", Some(fs_sep), None, "/mnt/backup/borg", "test-srv")], Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::FreshGenericBorg { fstype, uuid, label, .. } => {
                assert_eq!(fstype, "ext4");
                assert_eq!(uuid, "ext4-uuid");
                assert_eq!(label.as_deref(), Some("srvdx"));
            }
            other => panic!("expected FreshGenericBorg, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_missing_root_uuid_is_manual() {
        // keel/2 manifest or unresolved root UUID → cannot classify.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc", vec![fs_member("/dev/nvme0n1")], Some("raid0"), Some("raid1"));
        let entries = vec![tree_src("data", "/mnt/data", Some(fs), None, "btrfs-send", true)];
        let plans = plan_aux(&entries, None);
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "no root uuid → manual");
    }

    #[test]
    fn plan_aux_no_fs_identity_is_manual() {
        // keel/2 manifest without an `fs` block → manual placement.
        let entries = vec![tree_src("data", "/mnt/data", None, None, "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "no fs identity → manual");
    }

    #[test]
    fn plan_aux_non_btrfs_without_tar_is_manual() {
        // xfs source whose only artifact is a btrfs stream (nonsensical combo,
        // but a hand-edited/old manifest could carry it) → manual naming xfs.
        let mut fs = btrfs_fs("some-uuid", vec![fs_member("/dev/sda1")], None, None);
        fs.fstype = "xfs".into();
        let entries = vec![tree_src("x", "/mnt/x", Some(fs), None, "btrfs-send", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::Manual { reason, .. } => assert!(reason.contains("xfs"), "hint should name the fstype: {reason}"),
            other => panic!("expected Manual, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_xfs_with_tar_is_fresh_generic() {
        // Separate xfs filesystem with a tar archive → automatic single-device
        // restore block (FreshGeneric), UUID + label carried through.
        let mut fs = btrfs_fs("xfs-uuid-123", vec![fs_member("/dev/sda2")], None, None);
        fs.fstype = "xfs".into();
        fs.label = Some("datadx".into());
        let entries = vec![tree_src("x", "/mnt/x", Some(fs), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::FreshGeneric { engine, fstype, uuid, label, artifact, .. } => {
                assert_eq!(engine, "tar");
                assert_eq!(fstype, "xfs");
                assert_eq!(uuid, "xfs-uuid-123");
                assert_eq!(label.as_deref(), Some("datadx"));
                assert!(!artifact.is_empty());
            }
            other => panic!("expected FreshGeneric, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_ext4_prefers_tar_over_squashfs() {
        // Both archives present → tar wins (priority order, not manifest order).
        let mut fs = btrfs_fs("ext4-uuid", vec![fs_member("/dev/sdb1")], None, None);
        fs.fstype = "ext4".into();
        let mut s = tree_src("srv", "/srv", Some(fs), None, "squashfs", true);
        s.methods.insert(
            0,
            MMethod { engine: "squashfs".into(), ok: true, stream_rel: Some("extra/srv.squashfs".into()), extra: Default::default(), ..Default::default() },
        );
        // methods = [squashfs(manifest-first), tar]; tar must still win.
        s.methods.push(MMethod { engine: "tar".into(), ok: true, stream_rel: Some("extra/srv.tar.zst".into()), extra: Default::default(), ..Default::default() });
        let plans = plan_aux(&[s], Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::FreshGeneric { engine, .. } => assert_eq!(engine, "tar", "tar preferred over squashfs"),
            other => panic!("expected FreshGeneric, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_ext4_same_fs_as_root_is_into_root_fs() {
        // ext4 aux on the SAME filesystem as the OS root lives inside the
        // restored root — unpack into $MROOT/<source path>, not its own disk.
        let mut fs = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        fs.fstype = "ext4".into();
        let entries = vec![tree_src("srv", "/srv", Some(fs), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::IntoRootFs { engine, fstype, target, artifact, .. } => {
                assert_eq!(engine, "tar");
                assert_eq!(fstype, "ext4");
                assert_eq!(target, "srv", "leading slash stripped");
                assert!(!artifact.is_empty());
            }
            other => panic!("expected IntoRootFs, got {other:?}"),
        }
        // Nested source path keeps its structure.
        let mut fs2 = btrfs_fs(ROOT_UUID, vec![fs_member("/dev/nvme1n1p3")], None, None);
        fs2.fstype = "xfs".into();
        let entries = vec![tree_src("varlib", "/var/lib/data", Some(fs2), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::IntoRootFs { target, .. } => assert_eq!(target, "var/lib/data"),
            other => panic!("expected IntoRootFs, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_ext4_multi_member_is_manual() {
        // >1 member under ext4 = stacked array (mdraid/LVM) — out of scope.
        let mut fs = btrfs_fs("ext4-uuid", vec![fs_member("/dev/md0")], None, None);
        fs.fstype = "ext4".into();
        fs.members = vec![fs_member("/dev/md0"), fs_member("/dev/sdb1")];
        let entries = vec![tree_src("x", "/mnt/x", Some(fs), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::Manual { reason, .. } => assert!(reason.contains("stacked"), "reason should explain: {reason}"),
            other => panic!("expected Manual, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_zfs_is_manual_with_hint() {
        // zfs has no generator yet — manual hint must name zfs + the artifact.
        let mut fs = btrfs_fs("tank-uuid", vec![fs_member("/dev/sda")], None, None);
        fs.fstype = "zfs".into();
        let entries = vec![tree_src("tankdata", "/tank/data", Some(fs), None, "tar", true)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        match &plans[0] {
            AuxPlan::Manual { reason, .. } => {
                assert!(reason.contains("zfs"), "hint should name the fstype: {reason}");
                assert!(reason.contains("unpack"), "hint should say how to unpack: {reason}");
            }
            other => panic!("expected Manual, got {other:?}"),
        }
    }

    #[test]
    fn plan_aux_failed_method_is_manual() {
        // No successful packaged method → nothing to restore.
        let fs = btrfs_fs("4e9169ee-0de2-4cb8-bab9-a1b109ea26cc", vec![fs_member("/dev/nvme0n1")], Some("raid0"), Some("raid1"));
        let entries = vec![tree_src("data", "/mnt/data", Some(fs), None, "btrfs-send", false)];
        let plans = plan_aux(&entries, Some(ROOT_UUID));
        assert!(matches!(&plans[0], AuxPlan::Manual { .. }), "failed method → manual");
    }
}
