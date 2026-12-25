//! Offline path REMAP + manifest identity: re-root the profile's absolute
//! tree sources at the offline mount, swap btrfs methods for the read-only
//! world, and stamp every source's LIVE path as its manifest identity.
//! Pure profile/plan transforms. Split out of the monolithic offline.rs
//! (refactor phase 1, 2026-12-25).


use std::path::{Path, PathBuf};

use keel_core::profile::{self, SourceSpec};
use keel_core::suggest;

use super::mount::OfflineEsp;

/// B1 manifest identity (Kyo 2026-12-22): give every tree source the LIVE
/// path as its manifest `source:` and the filesystem-top subvolume name as
/// its `subvol:`. The capture reads `tree` — the offline mount — but the
/// manifest identity RESTORE.sh and the restore side key on must describe
/// the SOURCE machine ("/" for the OS, "/home", …); the live-path
/// resolution in `run` would otherwise find the LIVE USB's own subvolumes.
/// The fs identity block resolves from the mount path at run time (correct
/// device) and is untouched.
pub(crate) fn apply_offline_manifest_identity(
    plan: &mut keel_core::plan::Plan,
    mp: &Path,
    root_subvol: Option<&str>,
    top_level: bool,
    esp: Option<&OfflineEsp>,
) {
    let map = suggest::offline_fstab_map_at(mp, root_subvol);
    for it in plan.items.iter_mut() {
        let Some(tree) = it.tree.as_deref() else { continue };
        // The ESP mount is NOT under the root mount — it is its own
        // partition. Its manifest identity is the SOURCE system's live
        // path (/boot, /boot/efi — from that system's fstab), because
        // the restore side keys boot placement on `source:` under /boot.
        // Unresolved (no fstab match) → keep the mount path (the picker
        // already warned) and leave the item untouched.
        if let Some(e) = esp {
            if tree == e.mnt.as_path() {
                if let Some(live) = &e.live {
                    it.manifest_source = Some(live.clone());
                }
                continue;
            }
        }
        let Ok(rel) = tree.strip_prefix(mp) else { continue };
        let rel = rel.to_string_lossy().trim_start_matches('/').to_string();
        it.manifest_source = Some(if rel.is_empty() {
            "/".to_string()
        } else {
            suggest::offline_live_path(&rel, root_subvol, &map, top_level)
        });
        it.manifest_subvol = if rel.is_empty() {
            // The mount itself is the root: its subvolume is the default.
            root_subvol.map(|s| s.trim_start_matches('/').to_string())
        } else {
            // Subvolume root under the mount → its filesystem-top name
            // ("@home", "@/var/lib/portables" → "@var/lib/portables").
            keel_core::detect::subvol_path_from_top(tree)
        };
    }
}

/// Pure: clone the profile, re-root every ABSOLUTE tree source path at
/// `mnt` (`/` becomes the mount point itself), give a device-less GPT
/// source the offline disk (eb158ad#B3: auto-detection resolves "/" on the
/// LIVE host — wrong disk, and it fails outright on an overlay root), and
/// swap the tree methods for the read-only offline world (df2315e#B2).
/// An EXPLICIT GPT device is a deliberate choice and passes through.
/// Relative creds paths and pg/podman/systemd-state sources pass through
/// untouched — the remap is for the live filesystem trees only.
///
/// Kyo 1aaca6d#B2: `disk` is the picker row's WHOLE disk (passed in, not
/// re-derived from the mountinfo — the round-trip could hand back the
/// partition name, which fails the plan's /sys/block check).
///
/// Kyo df2315e#B1: a plan may ALREADY carry paths from a previous offline
/// remap (saved after mounting) — those get the stale `/mnt/keel-offline-*`
/// prefix REPLACED with `mnt`, not prepended onto (the old behaviour built
/// a nonexistent nested path and the plan could not run).
///
/// Kyo df2315e#B2: `btrfs` leaves the method list — the ro mount can never
/// satisfy a snapshot stream, and the btrfs PACKAGER needs one. Replaced
/// by the seed rule: squashfs AND tar when `sqfs_ok` (mksquashfs on
/// PATH — the live ISO's mksquashfs crashed on the rootfs capture twice,
/// Kyo 2026-12-23 B3 round 4; tar is the rescue so the source always
/// ends with a successful method), tar alone otherwise. Other methods
/// (borg, tar, …) pass through.
pub(crate) fn remap_profile_paths(
    prof: &profile::Profile,
    mnt: &Path,
    disk: &str,
    sqfs_ok: bool,
) -> profile::Profile {
    let mut out = prof.clone();
    for s in out.sources.iter_mut() {
        match s {
            SourceSpec::Tree {
                path,
                methods,
                ..
            } => {
                if path.is_absolute() {
                    *path = remap_tree_path(path, mnt);
                }
                if let Some(mlist) = methods {
                    let mut kept: Vec<String> = Vec::new();
                    let mut had_btrfs = false;
                    for m in mlist {
                        if m.eq_ignore_ascii_case("btrfs") {
                            had_btrfs = true;
                        } else {
                            kept.push(m.clone());
                        }
                    }
                    let mut changed = had_btrfs;
                    if had_btrfs && kept.is_empty() {
                        // B3 round 4 (Kyo 2026-12-23): seed squashfs AND
                        // tar when mksquashfs is present — the live ISO's
                        // mksquashfs crashed on the rootfs capture
                        // (free(): invalid pointer); tar is the rescue so
                        // the source always ends with a successful method.
                        // RESTORE.sh prefers squashfs.
                        if sqfs_ok {
                            kept.push("squashfs".to_string());
                        }
                        kept.push("tar".to_string());
                    } else if kept.iter().any(|m| m.eq_ignore_ascii_case("squashfs"))
                        && !kept.iter().any(|m| m.eq_ignore_ascii_case("tar"))
                    {
                        // B3 round 4 follow-up: a plan SAVED after an
                        // earlier offline remap carries the single-method
                        // [squashfs] seed — the btrfs-only swap above never
                        // fires for it, so it would re-enter the run with no
                        // fallback. Any squashfs-bearing list without tar
                        // gets the rescue appended (offline world only).
                        kept.push("tar".to_string());
                        changed = true;
                    }
                    if changed {
                        *methods = Some(kept);
                    }
                }
            }
            SourceSpec::Gpt { device, .. } => {
                if device.is_none() {
                    *device = Some(PathBuf::from(disk));
                }
            }
            _ => {}
        }
    }
    out
}

/// Re-root ONE absolute tree path at the offline mount (df2315e#B1):
/// `/` becomes the mount itself; a path already under a stale
/// `/mnt/keel-offline-*` mount gets that prefix REPLACED (saved plans
/// carry the previous remap); an ESP mount (`<old-disk>-esp`) remaps to
/// the NEW mount's sibling ESP point; any other absolute path is
/// relative to `/`.
fn remap_tree_path(path: &Path, mnt: &Path) -> PathBuf {
    if path == Path::new("/") {
        return mnt.to_path_buf();
    }
    let s = path.to_string_lossy().into_owned();
    const PREFIX: &str = "/mnt/keel-offline-";
    if let Some(rest) = s.strip_prefix(PREFIX) {
        // ESP mount remap (field bug 2026-12-23): `<old-disk>-esp` with
        // no separator → the NEW mount's sibling ESP point
        // (`/mnt/keel-offline-<new-disk>-esp`). Kernel disk names never
        // contain '-', so the suffix is unambiguous.
        if let Some(base) = rest.strip_suffix("-esp") {
            if !base.is_empty() && !base.contains('/') {
                return PathBuf::from(format!("{}-esp", mnt.display()));
            }
        }
        // `rest` = `<old-disk-segment>/<in-disk path>` — or the whole old
        // mount point when there is no separator (re-root at `mnt`).
        return match rest.find('/') {
            Some(i) => mnt.join(&rest[i + 1..]),
            None => mnt.to_path_buf(),
        };
    }
    mnt.join(s.strip_prefix('/').unwrap_or(s.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(path: &str) -> SourceSpec {
        SourceSpec::Tree {
            active: true,
            path: PathBuf::from(path),
            category: "os".into(),
            name: None,
            methods: None,
            excludes: Vec::new(),
            subvolumes: keel_core::profile::SubvolumeSelection::All,
            per: Vec::new(),
        }
    }

    // Profile/SourceSpec have NO Default impls — construct manually.
    fn prof_with(sources: Vec<SourceSpec>) -> profile::Profile {
        profile::Profile {
            name: "test".into(),
            description: None,
            env_file: None,
            destination: profile::Destination {
                candidates: vec![],
                mount_point: PathBuf::from("/mnt/test-dest"),
                backups_dir: "backups".into(),
                min_free: None,
            },
            sources,
            engines: Default::default(),
            methods: Default::default(),
            retention: Default::default(),
        }
    }

    #[test]
    fn remap_prepends_absolute_tree_paths() {
        let p = prof_with(vec![
            tree("/"),
            tree("/home"),
            tree("/etc"),
            SourceSpec::Creds {
                active: true,
                include: Vec::new(),
                methods: None,
                name: Some("creds".into()),
                category: "creds".into(),
            },
        ]);
        let mnt = Path::new("/mnt/keel-offline-sda2");
        let out = remap_profile_paths(&p, mnt, "sda", false);
        let paths: Vec<String> = out
            .sources
            .iter()
            .filter_map(|s| match s {
                SourceSpec::Tree { path, .. } => Some(path.display().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(paths, vec!["/mnt/keel-offline-sda2", "/mnt/keel-offline-sda2/home", "/mnt/keel-offline-sda2/etc"]);
    }

    #[test]
    fn remap_leaves_relative_paths_alone() {
        // A relative tree path (not a live-fs absolute) passes through —
        // the remap only rewrites ABSOLUTE paths.
        let p = prof_with(vec![tree("relative/path")]);
        let out = remap_profile_paths(&p, Path::new("/mnt/x"), "sda", false);
        match &out.sources[0] {
            SourceSpec::Tree { path, .. } => assert_eq!(path, Path::new("relative/path")),
            _ => unreachable!(),
        }
    }

    fn tree_methods(path: &str, methods: Vec<String>) -> SourceSpec {
        SourceSpec::Tree {
            active: true,
            path: PathBuf::from(path),
            category: "os".into(),
            name: None,
            methods: Some(methods),
            excludes: Vec::new(),
            subvolumes: keel_core::profile::SubvolumeSelection::All,
            per: Vec::new(),
        }
    }

    /// Kyo df2315e#B2: offline backups do not need snapshots — a saved plan
    /// pinned `btrfs` (the live host's method) gets the seed-rule replacement
    /// (squashfs + tar when mksquashfs is on PATH, tar alone otherwise);
    /// other methods pass through.
    #[test]
    fn remap_swaps_btrfs_method_for_offline() {
        let p = prof_with(vec![
            tree_methods("/", vec!["btrfs".into()]),
            tree_methods("/home", vec!["btrfs".into(), "borg".into()]),
            tree_methods("/etc", vec!["tar".into()]),
        ]);
        let out =
            remap_profile_paths(&p, Path::new("/mnt/keel-offline-sda"), "sda", false);
        let m: Vec<Vec<String>> = out
            .sources
            .iter()
            .filter_map(|s| match s {
                SourceSpec::Tree { methods, .. } => methods.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(m[0], vec!["tar".to_string()], "[btrfs] -> [tar] (no mksquashfs)");
        assert_eq!(m[1], vec!["borg".to_string()], "[btrfs, borg] -> [borg]");
        assert_eq!(m[2], vec!["tar".to_string()], "tar passes through");
        let out2 =
            remap_profile_paths(&p, Path::new("/mnt/keel-offline-sda"), "sda", true);
        match &out2.sources[0] {
            SourceSpec::Tree { methods, .. } => assert_eq!(
                methods,
                &Some(vec!["squashfs".to_string(), "tar".to_string()]),
                "[btrfs] -> [squashfs, tar] (mksquashfs present; tar = B3-round-4 rescue)"
            ),
            _ => unreachable!(),
        }
    }

    /// B3 round 4 follow-up: a plan SAVED after an earlier offline remap
    /// carries the single-method [squashfs] seed — the btrfs swap never
    /// fires for it, so the tar rescue must still be appended or the run
    /// re-enters with no fallback. Lists already carrying tar, or without
    /// squashfs, stay untouched.
    #[test]
    fn remap_appends_tar_rescue_to_saved_squashfs_lists() {
        let p = prof_with(vec![
            tree_methods("/", vec!["squashfs".into()]),
            tree_methods("/home", vec!["squashfs".into(), "borg".into()]),
            tree_methods("/etc", vec!["tar".into()]),
            tree_methods("/var", vec!["borg".into()]),
        ]);
        let out = remap_profile_paths(&p, Path::new("/mnt/keel-offline-sda"), "sda", true);
        let m: Vec<Vec<String>> = out
            .sources
            .iter()
            .filter_map(|s| match s {
                SourceSpec::Tree { methods, .. } => methods.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(
            m[0],
            vec!["squashfs".to_string(), "tar".to_string()],
            "[squashfs] -> [squashfs, tar] (saved single-method seed)"
        );
        assert_eq!(
            m[1],
            vec!["squashfs".to_string(), "borg".to_string(), "tar".to_string()],
            "rescue appended, the user's methods stay"
        );
        assert_eq!(m[2], vec!["tar".to_string()], "no squashfs -> untouched");
        assert_eq!(m[3], vec!["borg".to_string()], "borg-only -> untouched");
    }

    /// Kyo df2315e#B1: a saved plan carries the PREVIOUS remap — the stale
    /// `/mnt/keel-offline-*` prefix gets REPLACED, not prepended onto (the
    /// old behaviour built a nonexistent nested path).
    #[test]
    fn remap_replaces_stale_offline_prefix() {
        let p = prof_with(vec![
            tree("/mnt/keel-offline-sdb/home"),
            tree("/mnt/keel-offline-sdb"),
            tree("/var"),
        ]);
        let out = remap_profile_paths(&p, Path::new("/mnt/keel-offline-sda"), "sda", false);
        let paths: Vec<String> = out
            .sources
            .iter()
            .filter_map(|s| match s {
                SourceSpec::Tree { path, .. } => Some(path.display().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            paths,
            vec![
                "/mnt/keel-offline-sda/home",
                "/mnt/keel-offline-sda",
                "/mnt/keel-offline-sda/var",
            ]
        );
    }

    /// B1 manifest identity: the offline plan's tree sources carry MOUNT
    /// paths (the capture reads them), but the manifest identity must be
    /// the LIVE path — RESTORE.sh keys on `source == "/"` and failed with
    /// "no restorable OS capture" when the manifest said
    /// `/mnt/keel-offline-nvme0n1` (Kyo 2026-12-22).
    #[test]
    fn offline_manifest_identity_maps_mount_paths_to_live() {
        let mp = PathBuf::from("/mnt/keel-offline-nvme0n1");
        let item = |idx: usize, rel: Option<&str>| keel_core::plan::PlanItem {
            idx,
            name: format!("n{idx}"),
            source: rel.map(|r| mp.join(r).to_string_lossy().into_owned()).unwrap_or_default(),
            tree: rel.map(|r| mp.join(r)),
            excludes: Vec::new(),
            spec: tree(rel.unwrap_or("")),
            category: "os".into(),
            methods: Vec::new(),
            manifest_source: None,
            manifest_subvol: None,
        };
        let mut plan = keel_core::plan::Plan {
            profile_path: PathBuf::from("/x"),
            profile_name: "t".into(),
            destination: "d".into(),
            day_dir: PathBuf::from("/y"),
            items: vec![item(0, Some("")), item(1, Some("@home")), item(2, Some("@var/lib/portables"))],
            skipped: Vec::new(),
        };
        // No fstab inside the test mount → heuristic mapping (@name → /name).
        apply_offline_manifest_identity(&mut plan, &mp, Some("@"), true, None);
        assert_eq!(plan.items[0].manifest_source.as_deref(), Some("/"), "the mount root IS /");
        assert_eq!(plan.items[0].manifest_subvol.as_deref(), Some("@"), "root subvol from findmnt");
        assert_eq!(plan.items[1].manifest_source.as_deref(), Some("/home"));
        assert_eq!(plan.items[2].manifest_source.as_deref(), Some("/var/lib/portables"));
        // Fallback mode (mount = default subvol): nested paths extend the
        // root's live path the same way.
        let mut plan2 = keel_core::plan::Plan {
            items: vec![item(0, Some("")), item(1, Some("var/lib/portables"))],
            ..plan.clone()
        };
        apply_offline_manifest_identity(&mut plan2, &mp, Some("@"), false, None);
        assert_eq!(plan2.items[0].manifest_source.as_deref(), Some("/"));
        assert_eq!(plan2.items[0].manifest_subvol.as_deref(), Some("@"));
        assert_eq!(plan2.items[1].manifest_source.as_deref(), Some("/var/lib/portables"));
    }

    /// Field bug 2026-12-23 (the boot bug): the ESP source's manifest
    /// identity is the SOURCE system's live path (/boot, /boot/efi) — the
    /// restore side keys boot placement on `source:` under /boot, and a
    /// mount path (`/mnt/keel-offline-…-esp`) would place nowhere.
    #[test]
    fn offline_manifest_identity_stamps_the_esp_live_path() {
        let mp = PathBuf::from("/mnt/keel-offline-nvme0n1");
        let esp_mnt = PathBuf::from("/mnt/keel-offline-nvme0n1-esp");
        let esp = OfflineEsp {
            dev: PathBuf::from("/dev/nvme0n1p1"),
            mnt: esp_mnt.clone(),
            live: Some("/boot".into()),
        };
        let item = |idx: usize, tree_path: PathBuf| keel_core::plan::PlanItem {
            idx,
            name: format!("n{idx}"),
            source: tree_path.to_string_lossy().into_owned(),
            tree: Some(tree_path),
            excludes: Vec::new(),
            spec: tree("x"),
            category: "os".into(),
            methods: Vec::new(),
            manifest_source: None,
            manifest_subvol: None,
        };
        let mut plan = keel_core::plan::Plan {
            profile_path: PathBuf::from("/x"),
            profile_name: "t".into(),
            destination: "d".into(),
            day_dir: PathBuf::from("/y"),
            items: vec![item(0, mp.clone()), item(1, esp_mnt.clone())],
            skipped: Vec::new(),
        };
        apply_offline_manifest_identity(&mut plan, &mp, Some("@"), true, Some(&esp));
        assert_eq!(plan.items[0].manifest_source.as_deref(), Some("/"));
        assert_eq!(
            plan.items[1].manifest_source.as_deref(),
            Some("/boot"),
            "the ESP carries its LIVE path, not the mount"
        );
        // Unresolved live path → the item keeps NO stamp (the picker
        // warned; the mount path stays the identity, loudly).
        let esp_unresolved = OfflineEsp {
            live: None,
            ..esp.clone()
        };
        let mut plan2 = plan.clone();
        plan2.items[1].manifest_source = None;
        apply_offline_manifest_identity(&mut plan2, &mp, Some("@"), true, Some(&esp_unresolved));
        assert_eq!(plan2.items[1].manifest_source, None);
    }

    /// Kyo df2315e#B1 family: a saved ESP source remaps to the NEW disk's
    /// sibling ESP point (not the root mount, not a nested path).
    #[test]
    fn remap_tree_path_handles_the_esp_suffix() {
        let new_mnt = Path::new("/mnt/keel-offline-sda");
        assert_eq!(
            remap_tree_path(Path::new("/mnt/keel-offline-nvme0n1-esp"), new_mnt),
            PathBuf::from("/mnt/keel-offline-sda-esp")
        );
        // The plain old mount point still re-roots at the new mount.
        assert_eq!(
            remap_tree_path(Path::new("/mnt/keel-offline-nvme0n1"), new_mnt),
            PathBuf::from("/mnt/keel-offline-sda")
        );
        // In-disk paths still re-root under the new mount.
        assert_eq!(
            remap_tree_path(Path::new("/mnt/keel-offline-nvme0n1/@home"), new_mnt),
            PathBuf::from("/mnt/keel-offline-sda/@home")
        );
    }

    /// Kyo 2026-12-22 field round (the phantom-path bug): the offline
    /// re-seed must root the os source at `<mount>/<default subvol>` when
    /// the two-step mount verified the btrfs TOP LEVEL. With a real
    /// top-level view the subvol directory exists (created here) — the
    /// generated YAML must parse and its tree path must exist, or the plan
    /// build fails on a phantom path.
    #[test]
    fn offline_reseed_yaml_roots_at_subvol_dir() {
        let dir = std::env::temp_dir().join(format!("keel-reseed-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("@/etc")).unwrap();
        let seed = suggest::OfflineSeed {
            mount: dir.clone(),
            gpt_disk: "nvme0n1".into(),
            root_subvol: Some("@".into()),
            top_level: true,
            esp_mount: None,
            esp_live: None,
        };
        let s = suggest::generate_with(None, Some(&seed)).expect("seed");
        let p: profile::Profile = serde_yaml::from_str(&s.yaml).expect("parse");
        let tree = p
            .sources
            .iter()
            .find_map(|sp| match sp {
                SourceSpec::Tree { path, .. } => Some(path.clone()),
                _ => None,
            })
            .expect("a tree source");
        assert_eq!(tree, dir.join("@"), "the os source roots at <mount>/<subvol>");
        assert!(tree.exists(), "the subvol dir exists under a real top-level view");
        let _ = std::fs::remove_dir_all(&dir);
    }

}
