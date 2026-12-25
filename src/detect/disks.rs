//! Disk and partition naming + block-device enumeration — the material
//! for the TUI destination picker (all root-free: sysfs + udev symlinks).

use std::path::Path;

// Destination-picker helpers (below) are TUI-only; their imports exist
// solely for them.
#[cfg(feature = "tui")]
use super::fs::strip_subvol;
#[cfg(feature = "tui")]
use super::uuids::{by_label_map, by_uuid_map};

/// Strip a partition suffix from a block device name: `sda3` → `sda`,
/// `nvme0n1p2` → `nvme0n1`, `dm-0` → `dm-0` (no suffix), `loop1` → `loop`.
/// Whole-disk names that merely *end* in a digit (`nvme0n1`) are only
/// stripped when the result is a real disk in /sys/block — callers that
/// need the check should use `disk_for_mountpoint`/`disk_of` instead.
pub fn strip_partition_suffix(name: &str) -> String {
    // Device-mapper (`dm-0`) and loop (`loop1`) style names: the whole name is
    // the device; dm- has no partition suffixes at all.
    if name.starts_with("dm-") {
        return name.to_string();
    }
    if !name.chars().any(|c| c.is_ascii_digit()) {
        return name.to_string();
    }
    // nvme style: partition number follows the last 'p', and the prefix must
    // end in a digit (nvme0n1p2). Prevents eating `loop1` → `loo`.
    if let Some(idx) = name.rfind('p') {
        let tail = &name[idx + 1..];
        let prefix_ends_in_digit = name.as_bytes().get(idx - 1).is_some_and(|b| b.is_ascii_digit());
        if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) && prefix_ends_in_digit {
            return name[..idx].to_string();
        }
    }
    // scsi style: trailing digit run.
    let mut end = name.len();
    while end > 0 && name.as_bytes().get(end - 1).map_or(false, |b| b.is_ascii_digit()) {
        end -= 1;
    }
    if end == 0 || end == name.len() {
        return name.to_string();
    }
    name[..end].to_string()
}

/// The whole disk containing the given block device name (identity when the
/// name is already a disk). Pure /sys check, safe for any name.
pub fn disk_of(name: &str) -> String {
    let disk = strip_partition_suffix(name);
    if disk != name && Path::new(&format!("/sys/block/{disk}/{name}")).exists() {
        return disk;
    }
    name.to_string()
}

/// Resolve the whole disk that holds a mountpoint (e.g. "/").
///
/// Two paths, in order:
///   1. major:minor → /sys/dev/block canonicalize — regular block mounts;
///   2. the mountinfo *source* field (after " - <fstype> <source> …") —
///      btrfs reports `0:NN` in field 3 (its internal dev id), so the /sys
///      link does not exist; the real device is the source (`/dev/nvme0n1p3`).
pub fn disk_for_mountpoint(mp: &str) -> Option<String> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    for line in text.lines() {
        if let Some(d) = disk_from_mountinfo(line, mp) {
            return Some(d);
        }
    }
    None
}

/// Pure: extract the whole-disk name from one mountinfo line for `mp`.
fn disk_from_mountinfo(line: &str, mp: &str) -> Option<String> {
    // fields (1-based): 3=major:minor, 5=mountpoint; optional tags follow ' - '.
    let (head, tail) = line.split_once(" - ").unwrap_or((line, ""));
    let fields: Vec<&str> = head.split_whitespace().collect();
    if fields.len() < 5 || fields[4] != mp {
        return None;
    }
    // 1) block-device path via /sys/dev/block
    if let Ok(target) = std::fs::canonicalize(Path::new("/sys/dev/block").join(fields[2])) {
        if let Some(devname) = target.file_name().and_then(|f| f.to_str()) {
            return Some(disk_of(devname));
        }
    }
    // 2) btrfs (and other 0:NN reporters): use the source field
    let src = tail.split_whitespace().nth(1)?;
    std::path::Path::new(src)
        .file_name()
        .and_then(|f| f.to_str())
        .map(|devname| disk_of(devname))
}

/// One block device as the destination picker sees it: a whole disk or a
/// partition, with everything needed to choose a backup target — all
/// root-free (sysfs + udev symlinks + mountinfo).
#[derive(Debug, Clone, PartialEq)]
#[cfg(feature = "tui")]
pub struct BlockDev {
    /// Kernel name: `sda`, `nvme0n1`, `sda1`, …
    pub name: String,
    /// Whole-disk name this belongs to (`sda1` → `sda`; a disk is its own).
    pub disk: String,
    /// Size in bytes (sysfs `size` × 512).
    pub size: u64,
    /// Disk model (sysfs `device/model`), disks only.
    pub model: Option<String>,
    /// sysfs `removable` == 1.
    pub removable: bool,
    /// True for whole disks (top-level /sys/block), false for partitions.
    pub is_disk: bool,
    /// Filesystem UUID via /dev/disk/by-uuid, when the device carries a fs.
    pub fs_uuid: Option<String>,
    /// Filesystem label via /dev/disk/by-label, when one exists.
    pub fs_label: Option<String>,
    /// Mount point when the device is currently mounted (mountinfo).
    pub mounted_at: Option<String>,
    /// True when the device is held by device-mapper (LVM/crypt) — offered
    /// but flagged, never auto-picked.
    pub dm_holder: bool,
}

/// Device-name prefixes that are virtual, never physical backup targets:
/// loop devices, RAM disks, compressed zram, device-mapper mappings.
#[cfg(feature = "tui")]
pub fn is_virtual_block_name(name: &str) -> bool {
    name.starts_with("loop")
        || name.starts_with("zram")
        || name.starts_with("ram")
        || name.starts_with("dm-")
}

/// Parse one /proc/self/mountinfo line into (device path, mount point).
///
/// Device resolution mirrors [`disk_from_mountinfo`]'s two paths, but keeps
/// the exact device (not the whole disk): first the major:minor →
/// `sys_dev_block` link, else the post-`-` source field (btrfs reports
/// `0:NN` there, so the source is the real `/dev/…`).
#[cfg(feature = "tui")]
pub fn mountinfo_device(line: &str, sys_dev_block: &Path) -> Option<(String, String)> {
    let (head, tail) = line.split_once(" - ").unwrap_or((line, ""));
    let fields: Vec<&str> = head.split_whitespace().collect();
    if fields.len() < 5 {
        return None;
    }
    let mp = fields[4].to_string();
    if let Ok(target) = std::fs::canonicalize(sys_dev_block.join(fields[2])) {
        if let Some(devname) = target.file_name().and_then(|f| f.to_str()) {
            return Some((format!("/dev/{devname}"), mp));
        }
    }
    let src = tail.split_whitespace().nth(1)?;
    if src.starts_with("/dev/") {
        Some((strip_subvol(src).to_string(), mp))
    } else {
        None
    }
}

/// Pure: device path → mount point map from mountinfo lines (first mount
/// wins per device). `sys_dev_block` is injectable for tests.
#[cfg(feature = "tui")]
pub fn mounts_from_mountinfo(
    lines: &[String],
    sys_dev_block: &Path,
) -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    for l in lines {
        if let Some((dev, mp)) = mountinfo_device(l, sys_dev_block) {
            m.entry(dev).or_insert(mp);
        }
    }
    m
}

/// Enumerate block-device candidates for the destination picker (#5b).
///
/// Root-free: `/sys/block` (disks + partition dirs), `/dev/disk/by-uuid`
/// and `by-label` (fs identities), `/proc/self/mountinfo` (what is where).
/// Virtual devices (loop/zram/ram/dm-) are excluded; device-mapper *holders*
/// of real disks flag the disk but do not hide it.
///
/// Ordering: each disk immediately followed by its partitions — the picker
/// renders them indented under the disk.
#[cfg(feature = "tui")]
pub fn block_devices() -> Vec<BlockDev> {
    let mounts: Vec<String> = std::fs::read_to_string("/proc/self/mountinfo")
        .map(|t| t.lines().map(|l| l.to_string()).collect())
        .unwrap_or_default();
    block_devices_from(
        Path::new("/sys/block"),
        &by_uuid_map(),
        &by_label_map(),
        &mounts_from_mountinfo(&mounts, Path::new("/sys/dev/block")),
    )
}

/// Pure-ish core of [`block_devices`], with the sysfs root injectable for
/// tests (same pattern as [`crate::swap`]).
///
/// Output order: each disk immediately followed by its partitions (the
/// picker renders them indented under the disk).
#[cfg(feature = "tui")]
pub fn block_devices_from(
    sys_block: &Path,
    uuids: &std::collections::BTreeMap<String, String>,
    labels: &std::collections::BTreeMap<String, String>,
    mounts: &std::collections::BTreeMap<String, String>,
) -> Vec<BlockDev> {
    let read = |p: std::path::PathBuf| -> Option<u64> {
        std::fs::read_to_string(&p)
            .ok()?
            .trim()
            .parse()
            .ok()
    };
    let mut out: Vec<BlockDev> = Vec::new();
    let Ok(rd) = std::fs::read_dir(sys_block) else {
        return out;
    };
    let mut disk_names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !is_virtual_block_name(n))
        .collect();
    disk_names.sort();
    for name in &disk_names {
        let dev_path = format!("/dev/{name}");
        let size = read(sys_block.join(name).join("size")).map(|s| s * 512).unwrap_or(0);
        let model = std::fs::read_to_string(sys_block.join(name).join("device").join("model"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let removable = read(sys_block.join(name).join("removable")).is_some_and(|v| v == 1);
        // dm holders (LVM/crypt on top of this disk) — flag, never hide.
        let dm_holder = std::fs::read_dir(sys_block.join(name).join("holders"))
            .map(|h| h.flatten().any(|e| e.file_name().to_string_lossy().starts_with("dm-")))
            .unwrap_or(false);
        out.push(BlockDev {
            name: name.clone(),
            disk: name.clone(),
            size,
            model,
            removable,
            is_disk: true,
            fs_uuid: uuids.get(&dev_path).cloned(),
            fs_label: labels.get(&dev_path).cloned(),
            mounted_at: mounts.get(&dev_path).cloned(),
            dm_holder,
        });
        // Partitions live as subdirectories of the disk's sysfs dir; a
        // partition dir carries a `dev` file (major:minor), and its name is
        // <disk><digits> or <disk>p<digits> — the suffix check excludes
        // holders/, mq/ and boot partitions (mmcblk0boot0, …rpmb).
        let Ok(prd) = std::fs::read_dir(sys_block.join(name)) else {
            continue;
        };
        let mut part_names: Vec<String> = prd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| {
                n.starts_with(name.as_str())
                    && n.len() > name.len()
                    && is_partition_suffix(&n[name.len()..])
                    && sys_block.join(name).join(n).join("dev").exists()
            })
            .collect();
        part_names.sort_by_key(|n| part_suffix_num(n, name));
        for pn in part_names {
            let dev_path = format!("/dev/{pn}");
            let size = read(sys_block.join(name).join(&pn).join("size"))
                .map(|s| s * 512)
                .unwrap_or(0);
            out.push(BlockDev {
                name: pn,
                disk: name.clone(),
                size,
                model: None,
                removable: false,
                is_disk: false,
                fs_uuid: uuids.get(&dev_path).cloned(),
                fs_label: labels.get(&dev_path).cloned(),
                mounted_at: mounts.get(&dev_path).cloned(),
                dm_holder: false,
            });
        }
    }
    out
}

/// True for real partition-name suffixes: `<digits>` (sda1) or `p<digits>`
/// (nvme0n1p1). Excludes `boot0`, `rpmb`, and the non-partition sysfs
/// subdirectories (holders, mq, …).
#[cfg(feature = "tui")]
fn is_partition_suffix(suffix: &str) -> bool {
    if suffix.is_empty() {
        return false;
    }
    if suffix.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    suffix.starts_with('p')
        && suffix.len() > 1
        && suffix[1..].chars().all(|c| c.is_ascii_digit())
}

/// Partition number encoded in the name suffix after `disk`
/// (`sda12` → 12, `nvme0n1p3` → 3) — for stable partition ordering.
#[cfg(feature = "tui")]
fn part_suffix_num(name: &str, disk: &str) -> u64 {
    let suffix = &name[disk.len()..];
    let digits = suffix.strip_prefix('p').unwrap_or(suffix);
    digits.parse().unwrap_or(0)
}

/// The destination candidate a picker selection should stamp (#5b):
///
/// - partition carrying a fs UUID → `kind: uuid` (the stable reference);
/// - whole disk with its own fs UUID (partitionless backup drive) →
///   `kind: uuid` on the disk;
/// - whole disk → first partition WITH a UUID (same rule as [`fs_uuid_for`]);
/// - whole disk without partitions and without a UUID → `kind: device`
///   (direct mount — the documented whole-disk backup-drive shape);
/// - partitioned disk whose partitions carry no fs UUID, or a partition
///   itself without one → `None` (nothing stable to stamp; the picker
///   explains and keeps the list open).
#[cfg(feature = "tui")]
pub fn candidate_for(dev: &BlockDev, all: &[BlockDev]) -> Option<crate::profile::DestinationCandidate> {
    use crate::profile::DestinationCandidate as C;
    if !dev.is_disk {
        return dev.fs_uuid.clone().map(|u| C::Uuid { uuid: u });
    }
    if let Some(u) = dev.fs_uuid.clone() {
        // Partitionless whole-disk filesystem.
        return Some(C::Uuid { uuid: u });
    }
    let parts: Vec<&BlockDev> = all.iter().filter(|p| !p.is_disk && p.disk == dev.name).collect();
    if let Some(u) = parts.iter().filter_map(|p| p.fs_uuid.clone()).next() {
        return Some(C::Uuid { uuid: u });
    }
    if parts.is_empty() {
        return Some(C::Device { device: format!("/dev/{}", dev.name).into() });
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_from_mountinfo_btrfs_uses_source_field() {
        // btrfs reports 0:NN in field 3 — /sys/dev/block/0:NN does not exist,
        // so the device must come from the source field after ' - '.
        let line = "46 1 0:38 /root / rw,relatime shared:1 - btrfs /dev/nvme0n1p3 rw,seclabel,ssd";
        let got = disk_from_mountinfo(line, "/").expect("btrfs line must yield a disk");
        assert!(got.starts_with("nvme0n1"), "got {got}");
    }

    #[test]
    fn disk_from_mountinfo_mountpoint_mismatch_is_none() {
        let line = "46 1 0:38 /root / rw,relatime shared:1 - btrfs /dev/nvme0n1p3 rw";
        assert_eq!(disk_from_mountinfo(line, "/home"), None);
    }

    #[test]
    fn strip_partition_suffix_cases() {
        assert_eq!(strip_partition_suffix("sda3"), "sda");
        assert_eq!(strip_partition_suffix("sda"), "sda");
        assert_eq!(strip_partition_suffix("nvme0n1p2"), "nvme0n1");
        assert_eq!(strip_partition_suffix("nvme10n1p10"), "nvme10n1");
        assert_eq!(strip_partition_suffix("mmcblk0p1"), "mmcblk0");
        assert_eq!(strip_partition_suffix("dm-0"), "dm-0");
        assert_eq!(strip_partition_suffix("loop1"), "loop");
    }

    /// Build a synthetic /sys/block tree: each (disk, [(part, size_sectors)])
    /// becomes a disk dir with `size`, optional `device/model`, `removable`,
    /// and partition subdirs each carrying a `dev` marker file. Also drops a
    /// non-partition `queue/` dir and a `holders/` dir on the first disk.
    /// `tag` keeps concurrent tests from sharing one directory.
    #[cfg(feature = "tui")]
    fn synth_sysblock(tag: &str, layout: &[(&str, &[( &str, u64)])]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("keel-sysblock-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for (i, (disk, parts)) in layout.iter().enumerate() {
            let d = root.join(disk);
            std::fs::create_dir_all(d.join("device")).unwrap();
            std::fs::create_dir_all(d.join("holders")).unwrap();
            std::fs::create_dir_all(d.join("queue")).unwrap(); // not a partition
            std::fs::write(d.join("size"), "2000").unwrap(); // sectors
            std::fs::write(d.join("device").join("model"), format!("Disk{i}")).unwrap();
            std::fs::write(d.join("removable"), if i == 1 { "1" } else { "0" }).unwrap();
            for (part, sectors) in parts.iter() {
                let p = d.join(part);
                std::fs::create_dir_all(&p).unwrap();
                std::fs::write(p.join("dev"), "").unwrap(); // presence = partition
                std::fs::write(p.join("size"), sectors.to_string()).unwrap();
            }
        }
        root
    }

    #[test]
    #[cfg(feature = "tui")]
    fn block_devices_from_enumerates_disks_and_partitions() {
        let root = synth_sysblock("enum", &[
            ("sda", &[("sda1", 100), ("sda2", 200)]),
            ("nvme0n1", &[("nvme0n1p1", 50)]),
        ]);
        let uuids: std::collections::BTreeMap<String, String> =
            [("/dev/sda1".to_string(), "aaaa-1111".to_string())].into();
        let labels: std::collections::BTreeMap<String, String> =
            [("/dev/sda2".to_string(), "DATA".to_string())].into();
        let mounts: std::collections::BTreeMap<String, String> =
            [("/dev/sda1".to_string(), "/".to_string())].into();

        let devs = block_devices_from(&root, &uuids, &labels, &mounts);
        // Disks sort lexicographically (nvme0n1 < sda), each disk immediately
        // followed by its partitions; `queue`/`holders` are not partitions.
        let names: Vec<&str> = devs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["nvme0n1", "nvme0n1p1", "sda", "sda1", "sda2"]);

        let sda = &devs[2];
        assert!(sda.is_disk);
        assert_eq!(sda.size, 2000 * 512);
        assert_eq!(sda.model.as_deref(), Some("Disk0"));
        assert!(!sda.removable);
        assert_eq!(sda.disk, "sda");
        let sda1 = &devs[3];
        assert!(!sda1.is_disk);
        assert_eq!(sda1.disk, "sda");
        assert_eq!(sda1.fs_uuid.as_deref(), Some("aaaa-1111"));
        assert_eq!(sda1.mounted_at.as_deref(), Some("/"));
        assert_eq!(sda1.size, 100 * 512);
        let sda2 = &devs[4];
        assert_eq!(sda2.fs_label.as_deref(), Some("DATA"));
        assert_eq!(sda2.fs_uuid, None);
        let nvme = &devs[0];
        assert!(nvme.removable, "second disk flagged removable");
        assert_eq!(devs[1].name, "nvme0n1p1");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    #[cfg(feature = "tui")]
    fn block_devices_from_skips_virtual_and_non_partition_dirs() {
        let root = synth_sysblock("virtual", &[("loop0", &[]), ("dm-0", &[]), ("zram0", &[])]);
        // Add a real disk whose only child is a boot partition (mmcblk style)
        // and a partitionless disk.
        let sdb = root.join("sdb");
        std::fs::create_dir_all(sdb.join("sdb1")).unwrap();
        std::fs::write(sdb.join("sdb1").join("dev"), "").unwrap();
        std::fs::write(sdb.join("size"), "10").unwrap();
        std::fs::create_dir_all(sdb.join("sdbboot0")).unwrap();
        std::fs::write(sdb.join("sdbboot0").join("dev"), "").unwrap();

        let devs = block_devices_from(&root, &Default::default(), &Default::default(), &Default::default());
        let names: Vec<&str> = devs.iter().map(|d| d.name.as_str()).collect();
        assert!(!names.contains(&"loop0"), "loop excluded");
        assert!(!names.contains(&"dm-0"), "dm excluded");
        assert!(!names.contains(&"zram0"), "zram excluded");
        assert!(names.contains(&"sdb"));
        assert!(names.contains(&"sdb1"));
        assert!(!names.contains(&"sdbboot0"), "boot partition excluded (not <disk><digits>)");
        // no queue/holders leakage
        assert!(!names.contains(&"queue") && !names.contains(&"holders"));

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    #[cfg(feature = "tui")]
    fn block_devices_from_partitions_ordered_numerically() {
        // sda10 must sort after sda2 (numeric, not lexicographic).
        let root = synth_sysblock("order", &[("sda", &[("sda10", 1), ("sda2", 1), ("sda1", 1)])]);
        let devs = block_devices_from(&root, &Default::default(), &Default::default(), &Default::default());
        let parts: Vec<&str> = devs.iter().filter(|d| !d.is_disk).map(|d| d.name.as_str()).collect();
        assert_eq!(parts, vec!["sda1", "sda2", "sda10"]);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    #[cfg(feature = "tui")]
    fn mountinfo_device_source_field_and_mismatch() {
        // btrfs reports 0:NN in field 3 (no /sys/dev/block link) → source field.
        let line = "46 1 0:38 /root / rw,relatime shared:1 - btrfs /dev/nvme0n1p3 rw";
        let (dev, mp) = mountinfo_device(line, Path::new("/nonexistent-sysdev")).unwrap();
        assert_eq!(dev, "/dev/nvme0n1p3");
        assert_eq!(mp, "/");
        // A non-/dev source (e.g. tmpfs 'none' or overlay) → None.
        let none = "20 1 259:0 / / rw - overlay overlay rw";
        // overlay source 'overlay' is not /dev → None
        assert!(mountinfo_device(none, Path::new("/nonexistent-sysdev")).is_none());
    }

    #[test]
    #[cfg(feature = "tui")]
    fn mounts_from_mountinfo_first_mount_wins() {
        let tmp = std::env::temp_dir().join(format!("keel-mounts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("real")).unwrap();
        std::fs::create_dir_all(tmp.join("sysdev")).unwrap();
        // sysdev/8:1 → real/sda1 so canonicalize().file_name() == "sda1"
        std::os::unix::fs::symlink(tmp.join("real").join("sda1"), tmp.join("sysdev").join("8:1")).unwrap();
        std::os::unix::fs::symlink(tmp.join("real").join("sda1"), tmp.join("real").join("sda1")).unwrap();

        let lines = vec![
            format!("21 1 8:1 / /data rw - ext4 /dev/sda1 rw"),
            format!("22 2 8:1 / /dup rw - ext4 /dev/sda1 rw"),
        ];
        let m = mounts_from_mountinfo(&lines, &tmp.join("sysdev"));
        assert_eq!(m.get("/dev/sda1").map(|s| s.as_str()), Some("/data"), "first mount wins");
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    #[cfg(feature = "tui")]
    fn candidate_for_covers_every_shape() {
        let mk = |name: &str, disk: &str, is_disk: bool, uuid: Option<&str>| BlockDev {
            name: name.into(),
            disk: disk.into(),
            size: 0,
            model: None,
            removable: false,
            is_disk,
            fs_uuid: uuid.map(|u| u.to_string()),
            fs_label: None,
            mounted_at: None,
            dm_holder: false,
        };
        // Partition with a UUID → kind: uuid.
        let all = vec![mk("sdb1", "sdb", false, Some("bbbb-2222"))];
        assert_eq!(
            candidate_for(&all[0], &all),
            Some(crate::profile::DestinationCandidate::Uuid { uuid: "bbbb-2222".into() })
        );
        // Partition without a UUID → None.
        let all = vec![mk("sdb1", "sdb", false, None)];
        assert_eq!(candidate_for(&all[0], &all), None);
        // Partitionless disk with its own fs UUID → kind: uuid on the disk.
        let all = vec![mk("sdc", "sdc", true, Some("cccc-3333"))];
        assert_eq!(
            candidate_for(&all[0], &all),
            Some(crate::profile::DestinationCandidate::Uuid { uuid: "cccc-3333".into() })
        );
        // Disk with partitions, first partitioned one carries the UUID.
        let all = vec![
            mk("sdd", "sdd", true, None),
            mk("sdd1", "sdd", false, None),
            mk("sdd2", "sdd", false, Some("dddd-4444")),
        ];
        assert_eq!(
            candidate_for(&all[0], &all),
            Some(crate::profile::DestinationCandidate::Uuid { uuid: "dddd-4444".into() })
        );
        // Disk with partitions but NONE carrying a UUID → None.
        let all = vec![
            mk("sde", "sde", true, None),
            mk("sde1", "sde", false, None),
        ];
        assert_eq!(candidate_for(&all[0], &all), None);
        // Partitionless disk, no UUID → kind: device (whole-disk mount).
        let all = vec![mk("sdf", "sdf", true, None)];
        assert_eq!(
            candidate_for(&all[0], &all),
            Some(crate::profile::DestinationCandidate::Device { device: "/dev/sdf".into() })
        );
        // A partitionless disk with no UUID anywhere → kind: device (whole disk).
        let all = vec![
            mk("sda", "sda", true, None),
            mk("sda1", "sda", false, Some("aaaa-1111")),
            mk("sdb", "sdb", true, None),
        ];
        assert_eq!(
            candidate_for(&all[2], &all),
            Some(crate::profile::DestinationCandidate::Device { device: "/dev/sdb".into() }),
            "sdb is partitionless → whole-disk device candidate"
        );
    }

    #[test]
    #[cfg(feature = "tui")]
    fn virtual_and_partition_suffix_helpers() {
        assert!(is_virtual_block_name("loop0") && is_virtual_block_name("zram1") && is_virtual_block_name("dm-2") && is_virtual_block_name("ram3"));
        assert!(!is_virtual_block_name("sda") && !is_virtual_block_name("nvme0n1") && !is_virtual_block_name("mmcblk0"));
        assert!(is_partition_suffix("1") && is_partition_suffix("12") && is_partition_suffix("p1") && is_partition_suffix("p10"));
        assert!(!is_partition_suffix("boot0") && !is_partition_suffix("rpmb") && !is_partition_suffix("") && !is_partition_suffix("p"));
        assert_eq!(part_suffix_num("sda12", "sda"), 12);
        assert_eq!(part_suffix_num("nvme0n1p3", "nvme0n1"), 3);
        assert_eq!(part_suffix_num("mmcblk0p10", "mmcblk0"), 10);
    }
}
