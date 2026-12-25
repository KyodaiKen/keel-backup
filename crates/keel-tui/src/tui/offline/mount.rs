//! Offline source MOUNTING + the ESP flow: the ro two-step btrfs mount,
//! the verified subvolid=5 switch, the ESP ro-mount, the mount-path and
//! active-mount helpers, and the pick orchestrator [`mount_and_remap`]
//! (which bridges mounting, remapping and the plan rebuild). Split out of
//! the monolithic offline.rs (refactor phase 1, 2026-12-25).


use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};

use keel_core::profile;
use keel_core::restore::discover;
use keel_core::suggest;
use crate::tui::state::State;

use super::disks::OfflineSource;
use super::remap::{apply_offline_manifest_identity, remap_profile_paths};

/// A mounted + remapped offline source (set after a successful pick;
/// the mount guard lives in the discovery held-guards registry — the
/// `/mnt/keel-*` sweep catches uncatchable leaks at the next restore).
#[derive(Debug, Clone)]
pub(crate) struct OfflineMount {
    pub(crate) dev: PathBuf,
    pub(crate) mnt: PathBuf,
    /// The disk's EFI system partition, ro-mounted alongside the root
    /// (field bug 2026-12-23: the old flow never captured the ESP, so the
    /// restored disk carried an empty ESP and would not boot). `None` =
    /// the disk has no ESP or the mount failed (warned, never fatal).
    pub(crate) esp: Option<OfflineEsp>,
}

/// The ro-mounted ESP of an offline source (see [`OfflineMount::esp`]).
#[derive(Debug, Clone)]
pub(crate) struct OfflineEsp {
    /// The ESP partition device (e.g. `/dev/nvme0n1p1`).
    pub(crate) dev: PathBuf,
    /// Its ro mount point: `/mnt/keel-offline-<disk>-esp`.
    pub(crate) mnt: PathBuf,
    /// The ESP's mount point on the SOURCE system (`/boot`, `/boot/efi`
    /// — resolved from that system's fstab): the manifest identity the
    /// restore side keys boot placement on. `None` = unresolved.
    pub(crate) live: Option<String>,
}

/// Pure: the ESP partition name from `lsblk -rn -o NAME,PARTTYPE /dev/<disk>`
/// output — the partition whose GPT type is C12A7328-F81F-11D2-BA4B-
/// 00A0C93EC93B (case-insensitive; lsblk prints it lowercase). The first
/// match wins (a GPT disk carries exactly one ESP). `None` = no ESP on
/// this disk — NOT an error: plenty of machines boot legacy/BIOS.
fn parse_esp_partition(lsblk_out: &str) -> Option<String> {
    const ESP_TYPE: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
    for line in lsblk_out.lines() {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(parttype)) = (fields.next(), fields.next()) else {
            continue;
        };
        if parttype.eq_ignore_ascii_case(ESP_TYPE) {
            return Some(name.to_string());
        }
    }
    None
}

/// Pure: the ESP's live mount point on the SOURCE system, from that
/// system's `/etc/fstab` — match the first entry whose device spec is
/// `UUID=<uuid>` (case-insensitive; vfat volume IDs), `LABEL=<label>`, or
/// the bare `/dev/<part>` path (basename match — fstab may name the same
/// partition directly). Swap-style mount points and comments are skipped.
/// `None` = the fstab does not name the ESP — the manifest identity stays
/// the mount path (the caller warns loudly).
fn esp_live_path_from_fstab(
    fstab: &str,
    uuid: Option<&str>,
    label: Option<&str>,
    part: &str,
) -> Option<String> {
    for line in fstab.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 2 {
            continue;
        }
        let (spec, mnt) = (fields[0], fields[1]);
        if mnt.starts_with('[') || mnt == "swap" || mnt == "none" {
            continue; // swap-style entries carry no real mount point
        }
        let matched = match spec.strip_prefix("UUID=") {
            Some(u) => uuid.map(|want| u.eq_ignore_ascii_case(want)).unwrap_or(false),
            None => match spec.strip_prefix("LABEL=") {
                Some(l) => label.map(|want| l == want).unwrap_or(false),
                None => {
                    // Bare /dev/ spec — match the partition by basename.
                    let base = spec.rsplit('/').next().unwrap_or("");
                    base == part
                }
            },
        };
        if matched {
            return Some(mnt.to_string());
        }
    }
    None
}

/// B1 (Kyo 2026-12-23): the disk's offline mount point is an ACTIVE
/// mount (this session's earlier pick, or a manual mount) — re-picking
/// that disk failed with the leftover-mount-point error, so the picker
/// must not offer it at all. Cancel remains the way to stay on the
/// current source.
pub(crate) fn offline_mount_active(mp: &Path) -> bool {
    mp.exists()
        && std::process::Command::new("mountpoint")
            .arg("-q")
            .arg(mp)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
}

/// The mount point for an offline source: `/mnt/keel-offline-<name>` —
/// inside the sweep's `/mnt/keel-*` territory (uncatchable leaks get
/// swept at the next restore run, same posture as the discovery
/// auto-mounts).
pub(crate) fn offline_mountpoint(name: &str) -> PathBuf {
    Path::new("/mnt").join(format!("keel-offline-{name}"))
}

pub(crate) fn mount_and_remap(st: &mut State, c: &OfflineSource) -> Result<Option<String>> {
    let mp = offline_mountpoint(&c.disk);
    if mp.exists() {
        bail!(
            "{} already exists (leftover mount point?) — clear it or pick another disk",
            mp.display()
        );
    }
    std::fs::create_dir(&mp).with_context(|| format!("creating {}", mp.display()))?;
    let (root_subvol, top_level, warn) = match mount_offline_source(&c.part.dev, &mp) {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_dir(&mp);
            return Err(e);
        }
    };
    let guard = keel_core::mounts::MountGuard::new(mp.clone(), true);
    // Field bug 2026-12-23 (the boot bug): ro-mount the disk's ESP
    // alongside the root — never fatal, every failure warns and the seed
    // falls back to the "not covered" NOTE.
    let (esp, esp_warn) = mount_offline_esp(&c.disk, &mp, root_subvol.as_deref());
    let warn = match (warn, esp_warn) {
        (Some(a), Some(b)) => Some(format!("{a} · {b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    // Re-pick (eb158ad#B3): release the previously held offline guards
    // FIRST — the old source's mounts must go before new ones are held
    // (and before the session's teardown pass sees both).
    if let Some(old) = st.offline_mount.as_ref() {
        let old_mnt = old.mnt.clone();
        discover::release_held(&old_mnt);
        if let Some(old_esp) = old.esp.as_ref() {
            let old_esp_mnt = old_esp.mnt.clone();
            discover::release_held(&old_esp_mnt);
        }
    }
    // Remap + rebuild BEFORE holding the guard: a failed build must not
    // leave the mount held (dropping the guard tears it down).
    let Some((pp, prof)) = st.profile.as_ref().cloned() else {
        drop(guard);
        bail!("no profile loaded — the plan tab should have one");
    };
    // Re-seed vs remap (eb158ad#B3): a PRISTINE live-host seed (never
    // edited) describes the LIVE root — its GPT source auto-resolves to
    // "/" (the overlay root on a live USB: the build fails outright, which
    // is exactly why `b` did nothing). Re-generate the seed against the
    // offline mount instead: detection roots at the mount, the GPT names
    // the source disk, methods are tar/squashfs (the ro mount forbids
    // btrfs snapshots). A user-edited profile keeps the remap path — its
    // explicit choices must survive.
    let (reseeded_yaml, remapped) = if st.seeded.is_some() && !st.profile_edited {
        // Kyo 1aaca6d#B2: the row IS the disk now — no disk_of() derivation
        // (it took a bare kernel name; the full /dev/ path fell through to
        // the partition name, which is what failed the /sys/block check).
        let seed = suggest::OfflineSeed {
            mount: mp.clone(),
            gpt_disk: c.disk.clone(),
            root_subvol: root_subvol.clone(),
            top_level,
            esp_mount: esp.as_ref().map(|e| e.mnt.clone()),
            esp_live: esp.as_ref().and_then(|e| e.live.clone()),
        };
        let sug = suggest::generate_with(None, Some(&seed))
            .map_err(|e| anyhow!("offline re-seed failed: {e:#}"))?;
        let p: profile::Profile = serde_yaml::from_str(&sug.yaml)
            .context("offline re-seed failed to parse")?;
        (Some(sug.yaml), p)
    } else {
        (
            None,
            remap_profile_paths(
                &prof,
                &mp,
                &c.disk,
                keel_core::detect::which("mksquashfs").is_some(),
            ),
        )
    };
    let mut plan = keel_core::plan::build_plan(&pp, &remapped)
        .context("plan rebuild against the mounted source failed")?;
    // B1 manifest identity: the manifest's `source:` must be the LIVE path
    // (RESTORE.sh keys on "/" for the OS; the restore side places by path)
    // while the capture reads `tree` — the offline mount. Without this the
    // offline manifest said `/mnt/keel-offline-nvme0n1` and RESTORE.sh
    // failed with "no restorable OS capture" (Kyo 2026-12-22).
    apply_offline_manifest_identity(&mut plan, &mp, root_subvol.as_deref(), top_level, esp.as_ref());
    st.plan = Some(plan);
    st.plan_err = None; // the rebuilt plan is good — no stale banner
    // The in-memory profile follows the plan — every edit path rebuilds
    // the plan from `st.profile`, so a stale (live-root) profile here
    // would silently undo the remap on the next edit.
    st.profile = Some((pp.clone(), remapped));
    if let Some(y) = reseeded_yaml {
        st.seeded = Some(y);
        st.profile_dirty = true; // re-seeded — not on disk until saved
        st.profile_edited = false;
        st.needs_name = true; // `s` asks for a name under profiles/
        st.name_set_in_editor = false;
        st.touched.insert("destination");
    } else {
        // Remapped user profile: the sources node now differs from the
        // file — mark it so a targeted save rewrites it consistently.
        st.touched.insert("sources");
    }
    st.offline_mount = Some(OfflineMount {
        dev: c.part.dev.clone(),
        mnt: mp.clone(),
        esp,
    });
    // The guards move into the held registry — they live for the session
    // (root first, then the ESP: teardown is innermost-first, and the two
    // are siblings, so the order between them does not matter).
    let mut guards = vec![guard];
    if let Some(e) = st.offline_mount.as_ref().and_then(|m| m.esp.clone()) {
        guards.push(keel_core::mounts::MountGuard::new(e.mnt.clone(), true));
    }
    discover::hold_guards(guards);
    Ok(warn)
}

/// Mount the offline source read-only (B1, Kyo 2026-12-22): btrfs gets a
/// TWO-STEP mount — first plain (the kernel mounts the DEFAULT subvolume),
/// then its identity is read from findmnt (`subvolid=N`, `subvol=/PATH`);
/// when that is not the top level, the mount is switched to `subvolid=5`
/// so EVERY sibling subvolume becomes visible. A plain mount hides @home
/// & friends: they are siblings of @ in the top-level tree, invisible
/// from inside @. If the top-level switch fails, the plain mount is
/// restored and detection degrades to the pre-B1 nested-subvolume view
/// (a warning says so). Non-btrfs: one plain mount.
///
/// Returns (default subvolume's in-fs path, top-level mounted, degrade
/// warning).
fn mount_offline_source(dev: &Path, mp: &Path) -> Result<(Option<String>, bool, Option<String>)> {
    let mount_cmd = |extra: &str| {
        let opts = if extra.is_empty() {
            "ro".to_string()
        } else {
            format!("ro,{extra}")
        };
        let mut cmd = std::process::Command::new("mount");
        cmd.arg("-o").arg(opts).arg(dev).arg(mp);
        cmd
    };
    let ok = |o: &std::io::Result<std::process::Output>| o.as_ref().map(|x| x.status.success()).unwrap_or(false);
    let out = mount_cmd("").output().context("spawning mount")?;
    if !out.status.success() {
        bail!(
            "mounting {} ro: {}",
            dev.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    // What did the kernel actually mount? findmnt reports the subvolume
    // identity in its OPTIONS field (verified: `subvolid=257,subvol=/root`).
    let line = match std::process::Command::new("findmnt")
        .args(["-n", "-o", "FSTYPE,OPTIONS"])
        .arg(mp)
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => String::new(),
    };
    let mut it = line.split_whitespace();
    let fstype = it.next().unwrap_or("");
    let opts = it.collect::<Vec<_>>().join(" ");
    if fstype != "btrfs" {
        return Ok((None, false, None));
    }
    let subvolid = keel_core::detect::findmnt_opt(&opts, "subvolid");
    // `subvol=/` (top-level mount) trims to empty → None (no subvol name).
    let subvol = keel_core::detect::findmnt_opt(&opts, "subvol")
        .map(|v| v.trim_start_matches('/').to_string())
        .filter(|v| !v.is_empty());
    if subvolid.as_deref() == Some("5") {
        // The top level itself is the default subvolume.
        return Ok((None, true, None));
    }
    // Default subvolume != top level → switch to `subvolid=5`. In-place
    // remount first (no unmount window), then umount+mount. EVERY success
    // is VERIFIED with a fresh findmnt (Kyo 2026-12-22 field report: a
    // switch that exited 0 but left the plain view behind made the re-seed
    // claim a top-level mount whose `@` directory did not exist — the plan
    // build then failed on the phantom `<mount>/@` path). Only a verified
    // subvolid=5 counts as top level; anything else falls through to the
    // next attempt, and the final plain restore degrades honestly (the
    // warning names what the mount actually shows).
    if mount_switch_verified(&mount_cmd("remount,subvolid=5").output(), mp) {
        return Ok((subvol, true, None));
    }
    let _ = std::process::Command::new("umount").arg(mp).output();
    if mount_switch_verified(&mount_cmd("subvolid=5").output(), mp) {
        return Ok((subvol, true, None));
    }
    if !ok(&mount_cmd("").output()) {
        bail!(
            "mounting {} ro (and restoring the plain mount after the subvolid=5 attempt failed)",
            dev.display()
        );
    }
    let seen = keel_core::detect::mounted_subvolid(mp).unwrap_or_else(|| "?".to_string());
    Ok((
        subvol,
        false,
        Some(format!(
            "could not mount the btrfs top level (subvolid=5) — the mount still shows subvolid={seen}; only the default subvolume is visible; sibling subvolumes may be missing from the plan"
        )),
    ))
}

/// A mount command succeeded AND the mount now really shows subvolid=5
/// (verify-don't-trust — see the switch comment above).
fn mount_switch_verified(out: &std::io::Result<std::process::Output>, mp: &Path) -> bool {
    out.as_ref().map(|x| x.status.success()).unwrap_or(false)
        && keel_core::detect::mounted_subvolid(mp).as_deref() == Some("5")
}

/// Field bug 2026-12-23 (the boot bug): ro-mount the source disk's EFI
/// system partition (GPT type C12A7328) at `/mnt/keel-offline-<disk>-esp`
/// alongside the root, so the seed can capture the bootloader files. NEVER
/// fatal — every failure path returns a loud WARN and `None` (the root
/// backup proceeds; the seed carries the "not covered" NOTE instead).
///
/// `root_mp` is the root mount whose `/etc/fstab` resolves the ESP's LIVE
/// mount point (the manifest identity the restore side keys on).
fn mount_offline_esp(
    disk: &str,
    root_mp: &Path,
    root_subvol: Option<&str>,
) -> (Option<OfflineEsp>, Option<String>) {
    let out = std::process::Command::new("lsblk")
        .args(["-rn", "-o", "NAME,PARTTYPE"])
        .arg(format!("/dev/{disk}"))
        .output();
    let lsblk = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(o) => {
            return (
                None,
                Some(format!(
                    "lsblk could not read the partition types of /dev/{disk} ({}) — the ESP was not captured",
                    String::from_utf8_lossy(&o.stderr).trim()
                )),
            )
        }
        Err(e) => return (None, Some(format!("lsblk failed ({e}) — the ESP was not captured"))),
    };
    let Some(part) = parse_esp_partition(&lsblk) else {
        return (None, None); // no ESP on this disk — normal (legacy/BIOS machines)
    };
    let dev = PathBuf::from(format!("/dev/{part}"));
    let mp = offline_mountpoint(&format!("{disk}-esp"));
    if mp.exists() {
        if offline_mount_active(&mp) {
            // An active mount of THIS disk's ESP (manual mount, or a
            // previous session's leftover) — reuse it; no guard is held
            // over a mount we did not create (the /mnt/keel-* sweep is
            // the safety net, same posture as the root mount's B1 skip).
            let warn = format!("the ESP was already mounted at {} — reusing it", mp.display());
            return (
                Some(OfflineEsp {
                    dev,
                    mnt: mp,
                    live: esp_live_identity(&part, root_mp, root_subvol),
                }),
                Some(warn),
            );
        }
        return (
            None,
            Some(format!(
                "{} exists but is not a mount (leftover?) — the ESP was not captured; clear it and re-pick",
                mp.display()
            )),
        );
    }
    if let Err(e) = std::fs::create_dir(&mp) {
        return (
            None,
            Some(format!("creating {} failed ({e}) — the ESP was not captured", mp.display())),
        );
    }
    let mount = std::process::Command::new("mount")
        .arg("-o")
        .arg("ro")
        .arg(&dev)
        .arg(&mp)
        .output();
    let bad = match mount {
        Ok(o) if o.status.success() => None,
        Ok(o) => Some(format!(
            "mounting {} ro failed: {} — the ESP was not captured",
            dev.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        )),
        Err(e) => Some(format!("mounting {} failed ({e}) — the ESP was not captured", dev.display())),
    };
    if let Some(w) = bad {
        let _ = std::fs::remove_dir(&mp);
        return (None, Some(w));
    }
    keel_core::runlog::cmd(&[
        "mount",
        "-o",
        "ro",
        &dev.display().to_string(),
        &mp.display().to_string(),
    ]);
    let live = esp_live_identity(&part, root_mp, root_subvol);
    (
        Some(OfflineEsp { dev, mnt: mp, live: live.clone() }),
        live.map(|_| None).unwrap_or_else(|| {
            Some(format!(
                "the ESP's fstab entry was not found on the source system — its manifest identity stays the mount path (boot placement on the restore side may need a hand)"
            ))
        }),
    )
}

/// Pure: candidate paths for the SOURCE system's fstab under an offline
/// root mount. In the top-level (subvolid=5) view the mount root holds the
/// subvolume DIRECTORIES — the fstab sits under the default subvolume
/// (`@/etc/fstab`), not directly at the mount (field 2026-12-23: the naive
/// single-path read missed it, the ESP identity never got stamped, and the
/// manifest said `source: /`). Plain view: the mount IS the default
/// subvolume — fstab directly under it.
fn fstab_candidate_paths(root_mp: &Path, root_subvol: Option<&str>) -> Vec<std::path::PathBuf> {
    let mut candidates = vec![root_mp.join("etc").join("fstab")];
    if let Some(r) = root_subvol.filter(|r| !r.is_empty() && *r != "/") {
        candidates.push(root_mp.join(r).join("etc").join("fstab"));
    }
    candidates
}

/// The ESP's live mount point from the SOURCE system's fstab (UUID/LABEL/
/// device match against blkid). Best effort: an unreadable fstab, a
/// missing blkid, or no matching entry → `None` (the caller warns).
fn esp_live_identity(part: &str, root_mp: &Path, root_subvol: Option<&str>) -> Option<String> {
    let fstab = fstab_candidate_paths(root_mp, root_subvol)
        .iter()
        .find_map(|p| std::fs::read_to_string(p).ok())?;
    let export = std::process::Command::new("blkid")
        .args(["-o", "export"])
        .arg(format!("/dev/{part}"))
        .output()
        .ok()?;
    if !export.status.success() {
        return None;
    }
    let mut uuid = None;
    let mut label = None;
    for line in String::from_utf8_lossy(&export.stdout).lines() {
        if let Some(v) = line.strip_prefix("UUID=") {
            uuid = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("LABEL=") {
            label = Some(v.to_string());
        }
    }
    esp_live_path_from_fstab(&fstab, uuid.as_deref(), label.as_deref(), part)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ESP partition from lsblk PARTTYPE output (case-insensitive;
    /// the first C12A7328 match wins; other partitions never match).
    #[test]
    fn parse_esp_partition_finds_the_gpt_esp() {
        let out = "nvme0n1p1 c12a7328-f81f-11d2-ba4b-00a0c93ec93b\n\
                   nvme0n1p2 0fc63daf-8483-4772-8e79-3d5d6e8477de\n";
        assert_eq!(parse_esp_partition(out).as_deref(), Some("nvme0n1p1"));
        // Uppercase GUIDs (sfdisk-style output) match too.
        let upper = "sda1 C12A7328-F81F-11D2-BA4B-00A0C93EC93B\nsda2 0FC63DAF-8483-4772-8E79-3D5D6E8477DE";
        assert_eq!(parse_esp_partition(upper).as_deref(), Some("sda1"));
        // No ESP → None (legacy/BIOS disks are normal).
        assert_eq!(parse_esp_partition("sda1 0fc63daf-8483-4772-8e79-3d5d6e8477de\n"), None);
        assert_eq!(parse_esp_partition(""), None);
        // Garbage lines never panic.
        assert_eq!(parse_esp_partition("weird line\n\n   "), None);
    }

    /// The ESP live path from the source system's fstab: UUID= (the vfat
    /// volume ID, case-insensitive), LABEL=, or the bare /dev/ partition —
    /// comments and swap-style entries skipped; the FIRST match wins.
    #[test]
    fn esp_live_path_matches_uuid_label_and_dev() {
        let fstab = "# comment\n\
                     UUID=deadbeef-0000-0000-0000-000000000000 / ext4 0 0\n\
                     swap / swap swap - - -\n\
                     UUID=710D-7353 /boot vfat defaults 0 2\n\
                     LABEL=ESP2 /boot/efi vfat defaults 0 2";
        assert_eq!(
            esp_live_path_from_fstab(fstab, Some("710d-7353"), None, "nvme0n1p1").as_deref(),
            Some("/boot"),
            "UUID match is case-insensitive (vfat volume IDs)"
        );
        assert_eq!(
            esp_live_path_from_fstab(fstab, None, Some("ESP2"), "sda1").as_deref(),
            Some("/boot/efi")
        );
        assert_eq!(
            esp_live_path_from_fstab("/dev/nvme0n1p1 /boot vfat 0 2\n", None, None, "nvme0n1p1")
                .as_deref(),
            Some("/boot")
        );
        assert_eq!(esp_live_path_from_fstab(fstab, Some("nope"), None, "x"), None);
        // A swap entry never counts as a live path.
        assert_eq!(
            esp_live_path_from_fstab("UUID=aaa [swap] swap - - -\n", Some("aaa"), None, "sda3"),
            None
        );
    }

    /// Field 2026-12-23: the ESP identity read `root_mp/etc/fstab` naively —
    /// in the top-level (subvolid=5) view the fstab lives under the default
    /// subvolume (`@/etc/fstab`), so the resolution always missed and the
    /// manifest carried `source: /` for the ESP. Both views must be covered.
    #[test]
    fn fstab_candidates_cover_top_level_and_plain_views() {
        let mp = std::path::Path::new("/mnt/keel-offline-nvme0n1");
        // Top-level view: mount root + default subvolume.
        let c = fstab_candidate_paths(mp, Some("@"));
        assert_eq!(c[0], mp.join("etc/fstab"));
        assert_eq!(c[1], mp.join("@").join("etc/fstab"));
        // Plain view / non-btrfs: the mount IS the root.
        let c = fstab_candidate_paths(mp, None);
        assert_eq!(c, vec![mp.join("etc/fstab")]);
        // Degenerate subvol names never produce a doubled path.
        assert_eq!(fstab_candidate_paths(mp, Some("")), vec![mp.join("etc/fstab")]);
        assert_eq!(fstab_candidate_paths(mp, Some("/")), vec![mp.join("etc/fstab")]);
    }

}
