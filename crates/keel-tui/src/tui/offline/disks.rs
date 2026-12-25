//! Offline source DISCOVERY: the `OfflineSource` row (a whole disk +
//! its largest unmounted fs partition), the lsblk scan/parse, and the
//! already-mounted filter. Pure detection — no mounting happens here.
//! Split out of the monolithic offline.rs (refactor phase 1, 2026-12-25).


use anyhow::{bail, Context, Result};

use keel_core::restore::discover::MountCandidate;

use super::mount::{offline_mount_active, offline_mountpoint};

/// One offline SOURCE (Kyo 1aaca6d#B2): a whole disk + the filesystem
/// partition that carries it. The picker lists DISKS because the plan's
/// GPT source needs the whole disk name — a partition (`nvme0n1p2`)
/// fails the /sys/block check ("wrong device name?"). The disk's LARGEST
/// unmounted fs partition is the ro-mount target (the root fs dwarfs the
/// EFI/boot partitions).
#[derive(Debug, Clone)]
pub(crate) struct OfflineSource {
    /// Whole-disk kernel name (`nvme0n1`).
    pub(crate) disk: String,
    /// lsblk MODEL of the disk — display only.
    pub(crate) model: String,
    /// The mount target: the disk's largest unmounted fs partition.
    pub(crate) part: MountCandidate,
}

/// B1: split the scanned disks into pickable + already-mounted (kept in
/// scan order; the skipped ones are named by disk for the status line).
pub(crate) fn filter_mounted_disks(disks: Vec<OfflineSource>) -> (Vec<OfflineSource>, Vec<String>) {
    let (kept, skipped): (Vec<_>, Vec<_>) = disks
        .into_iter()
        .partition(|d| !offline_mount_active(&offline_mountpoint(&d.disk)));
    (kept, skipped.into_iter().map(|d| d.disk).collect())
}

/// lsblk → one row per disk that carries an unmounted real-filesystem
/// partition (Kyo 1aaca6d#B2: DISKS, not partitions — see OfflineSource).
pub(crate) fn fetch_source_disks() -> Result<Vec<OfflineSource>> {
    let out = std::process::Command::new("lsblk")
        .args(["-b", "-P", "-o", "NAME,PATH,FSTYPE,LABEL,SIZE,MOUNTPOINT,TYPE,MODEL"])
        .output()
        .context("running lsblk")?;
    if !out.status.success() {
        bail!(
            "lsblk failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_offline_sources(&String::from_utf8_lossy(&out.stdout)))
}

/// Pure: lsblk -P output → the offline source rows (disks + their best
/// partition). A disk qualifies when at least one of its partitions
/// carries a real, unmounted filesystem (crypto/LVM/swap/mounted/loop
/// stay out — the same SKIP_FSTYPES the discovery parser uses). Child
/// matching: the partition name continues the disk name and the rest
/// starts with a digit or `p` (sda → sda1, nvme0n1 → nvme0n1p2; sdaa1 is
/// NOT sda's child). The LARGEST qualifying partition is the mount
/// target — the root fs dwarfs the EFI/boot partitions.
pub(crate) fn parse_offline_sources(out: &str) -> Vec<OfflineSource> {
    use keel_core::restore::discover::{parse_pairs, SKIP_FSTYPES};
    struct Row {
        name: String,
        path: String,
        fstype: String,
        label: String,
        size: u64,
        mount: String,
        dtype: String,
        model: String,
    }
    let rows: Vec<Row> = out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let pairs = parse_pairs(line);
            let get = |k: &str| {
                pairs
                    .iter()
                    .find(|(kk, _)| kk == k)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            };
            Row {
                name: get("NAME"),
                path: get("PATH"),
                fstype: get("FSTYPE"),
                label: get("LABEL"),
                size: get("SIZE").parse().unwrap_or(0),
                mount: get("MOUNTPOINT"),
                dtype: get("TYPE"),
                model: get("MODEL"),
            }
        })
        .collect();
    let mut v: Vec<OfflineSource> = Vec::new();
    for r in &rows {
        if r.dtype != "disk" || r.name.is_empty() {
            continue;
        }
        let best = rows
            .iter()
            .filter(|c| {
                c.dtype == "part"
                    && c.name.strip_prefix(r.name.as_str()).is_some()
                    && c.name[r.name.len()..]
                        .starts_with(|ch: char| ch.is_ascii_digit() || ch == 'p')
                    && !SKIP_FSTYPES.contains(&c.fstype.as_str())
                    && c.mount.is_empty()
                    && !c.path.is_empty()
            })
            .max_by_key(|c| c.size);
        if let Some(p) = best {
            v.push(OfflineSource {
                disk: r.name.clone(),
                model: r.model.clone(),
                part: MountCandidate {
                    dev: std::path::PathBuf::from(&p.path),
                    name: p.name.clone(),
                    fstype: p.fstype.clone(),
                    label: p.label.clone(),
                    size_bytes: p.size,
                },
            });
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kyo 1aaca6d#B2 fixture: lsblk -P rows covering the edge cases —
    /// a disk with EFI+root partitions (the LARGEST wins), a crypto-only
    /// disk (no row), an nvme disk with one mounted partition (skipped)
    /// and one unmounted (the target), plus loop/zram noise.
    const FIXTURE: &str = concat!(
        "NAME=\"sda\" PATH=\"/dev/sda\" FSTYPE=\"\" LABEL=\"\" SIZE=\"960197124096\" MOUNTPOINT=\"\" TYPE=\"disk\" MODEL=\"Samsung SSD 970 EVO Plus\"\n",
        "NAME=\"sda1\" PATH=\"/dev/sda1\" FSTYPE=\"vfat\" LABEL=\"EFI\" SIZE=\"536870912\" MOUNTPOINT=\"\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"sda2\" PATH=\"/dev/sda2\" FSTYPE=\"ext4\" LABEL=\"root\" SIZE=\"955000000000\" MOUNTPOINT=\"\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"sdb\" PATH=\"/dev/sdb\" FSTYPE=\"\" LABEL=\"\" SIZE=\"500107862016\" MOUNTPOINT=\"\" TYPE=\"disk\" MODEL=\"Kingston SUV500\"\n",
        "NAME=\"sdb1\" PATH=\"/dev/sdb1\" FSTYPE=\"crypto_LUKS\" LABEL=\"\" SIZE=\"500107862016\" MOUNTPOINT=\"\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"nvme0n1\" PATH=\"/dev/nvme0n1\" FSTYPE=\"\" LABEL=\"\" SIZE=\"1000204886016\" MOUNTPOINT=\"\" TYPE=\"disk\" MODEL=\"WD Blue\"\n",
        "NAME=\"nvme0n1p1\" PATH=\"/dev/nvme0n1p1\" FSTYPE=\"vfat\" LABEL=\"\" SIZE=\"1073741824\" MOUNTPOINT=\"/boot\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"nvme0n1p2\" PATH=\"/dev/nvme0n1p2\" FSTYPE=\"btrfs\" LABEL=\"fedora\" SIZE=\"999000000000\" MOUNTPOINT=\"\" TYPE=\"part\" MODEL=\"\"\n",
        "NAME=\"loop0\" PATH=\"/dev/loop0\" FSTYPE=\"squashfs\" LABEL=\"\" SIZE=\"1073741824\" MOUNTPOINT=\"/snap/x\" TYPE=\"loop\" MODEL=\"\"\n",
        "NAME=\"zram0\" PATH=\"/dev/zram0\" FSTYPE=\"swap\" LABEL=\"\" SIZE=\"8589934592\" MOUNTPOINT=\"\" TYPE=\"disk\" MODEL=\"\"\n",
    );

    #[test]
    fn parse_offline_sources_lists_disks_not_partitions() {
        let v = parse_offline_sources(FIXTURE);
        assert_eq!(v.len(), 2, "sda + nvme0n1 qualify; sdb (crypto-only) and zram0 (no fs part) do not");
        assert_eq!(v[0].disk, "sda");
        assert_eq!(v[0].model, "Samsung SSD 970 EVO Plus");
        assert_eq!(v[0].part.name, "sda2", "the LARGEST fs partition wins (root over EFI)");
        assert_eq!(v[0].part.fstype, "ext4");
        assert_eq!(v[1].disk, "nvme0n1");
        assert_eq!(v[1].part.name, "nvme0n1p2", "the mounted /boot partition is skipped");
        assert_eq!(v[1].part.fstype, "btrfs");
    }

    #[test]
    fn parse_offline_sources_empty_input() {
        assert!(parse_offline_sources("").is_empty());
    }

}
