//! Bash helper snippets and tool lists the generated RESTORE.sh relies on.

/// Build the RESTORE.sh text for the day directory.
/// Bash helper (pushed verbatim into the generated script): receive a btrfs
/// stream into a top-level mount and "rename" the newly-created subvolume to
/// the captured name. btrfs-progs has NO `subvolume rename` subcommand — the
/// idiom is an instant CoW snapshot to the target name, then delete the
/// received copy (the snapshot keeps every extent via shared refs). The new
/// subvolume is identified by diffing `btrfs subvolume list` before/after, so
/// it is robust even when the top level already holds other subvolumes (e.g.
/// the OS root placed just before it).
pub(crate) const RECV_HELPER: &str = r#"
# receive a btrfs stream into a top-level mount, then place the new subvolume
# under its captured name (snapshot+delete — btrfs-progs cannot rename)
keel_recv_rename() {
    # $1=artifact  $2=top-level mountpoint  $3=target subvolume name
    local art="$1" topmnt="$2" target="$3" before after new
    before=$(btrfs subvolume list "$topmnt" 2>/dev/null | awk '{print $NF}' | sort)
    keel_pv "$art" | zstd -dc | btrfs receive "$topmnt"
    after=$(btrfs subvolume list "$topmnt" 2>/dev/null | awk '{print $NF}' | sort)
    new=$(comm -13 <(printf '%s\n' "$before") <(printf '%s\n' "$after") | awk -F/ 'NF==1' | head -n1)
    if [ -n "$new" ]; then
        # multi-level target names (mnt/data) need their parent to exist
        mkdir -p "$(dirname "$topmnt/$target")"
        btrfs subvolume snapshot "$topmnt/$new" "$topmnt/$target"
        # a leftover received copy is harmless; never abort the restore over it
        btrfs subvolume delete "$topmnt/$new" || echo "  WARN: received subvolume '$new' kept as leftover" >&2
        step "received $(basename "$art") -> subvolume '$target'"
    else
        echo "  WARN: could not identify the received subvolume for '$target'" >&2
    fi
}
"#;

/// Progress pipe for packaged (squashfs) restores, shared by every restore
/// shape — the generated RESTORE.sh and the native runners alike. The image
/// is mounted read-only via loop and rsynced into the destination; this
/// replaces unsquashfs everywhere (Kyo 2026-12-17): one copy engine, real
/// byte progress (`--info=progress2` + `--no-i-r` so the file list is
/// complete before the copy starts — the percentage stays monotonic — and
/// `--whole-file` because the source is a read-only mount and the local
/// delta algorithm has nothing to offer here), and no
/// unsquashfs quirks (the
/// `-no-xattrs` dance, exit-code games). squashfs carries no hardlinks and
/// no SELinux labels — tar stays the full-fidelity fallback.
pub(crate) const MOUNT_RSYNC_HELPER: &str = r#"
# restore a squashfs image by mounting it read-only and rsyncing it out
keel_sq_mount_rsync() {
    # $1=image  $2=destination dir  $3=optional -t mount-type
    local img="$1" dst="$2" mtype="${3:-squashfs}" mnt rc=0
    mnt=$(mktemp -d /mnt/keel-sq.XXXXXX) || return 1
    if ! mount -t "$mtype" -o ro,loop "$img" "$mnt"; then
        rmdir "$mnt" 2>/dev/null
        echo "  WARN: could not mount $img as $mtype — restoring it with unsquashfs instead" >&2
        command -v unsquashfs >/dev/null 2>&1 || { echo "  FATAL: no mount helper and no unsquashfs fallback" >&2; return 1; }
        unsquashfs -d "$dst" "$img" || rc=$?
        rmdir "$mnt" 2>/dev/null
        return $rc
    fi
    mkdir -p "$dst"
    # --no-i-r gathers the full file list BEFORE the first byte moves — that
    # can take a while on big trees, and silence there reads as a hang (Kyo
    # field report 2026-12-17). One line so the pause is explained.
    echo "  building restore index ($(du -sh "$mnt" 2>/dev/null | cut -f1) of image data) …"
    if rsync -aHAX --numeric-ids --no-i-r --whole-file --info=progress2 "$mnt/" "$dst/"; then
        rc=0
    else
        # xattr failure (e.g. a live env whose kernel has no SELinux LSM:
        # security.selinux → EOPNOTSUPP) must not abort the restore — the
        # first pass already copied the data, so the retry without -X is
        # quick and only drops the labels. SELinux correctness for the root
        # fs is covered by the /.autorelabel first-boot relabel the script
        # queues in post-provisioning.
        echo "  WARN: rsync failed — retrying WITHOUT extended attributes (filesystem may not support SELinux labels; first-boot relabel will fix the root)" >&2
        rsync -aHA --numeric-ids --no-i-r --whole-file --info=progress2 "$mnt/" "$dst/" || rc=$?
    fi
    umount "$mnt" || { echo "  WARN: umount $mnt failed" >&2; rc=1; }
    rmdir "$mnt" 2>/dev/null
    return $rc
}
"#;

/// Progress pipe for stream restores, in the exact pv format the old backup
/// restore scripts used. `-f` matters: pv ≥1.12 prints NOTHING when stderr is
/// not a tty — and RESTORE.sh output is routinely piped/tee'd into a log.
/// Falls back to a plain cat when pv is unavailable (pv is in BASE_TOOLS, so
/// the dependency bootstrap installs it before the first destructive step).
pub(crate) const PV_HELPER: &str = r#"
# stream an artifact through pv with the old backup scripts' progress format
keel_pv() {
    if command -v pv >/dev/null 2>&1; then
        pv -f -u shaded "$1" -F "%b %r %a %{bar-shaded} %{progress-amount-only} %e %I"
    else
        cat -- "$1"
    fi
}
"#;

/// Tools the generated RESTORE.sh always needs (safety checks, wipe, layout,
/// finish). The script's dependency bootstrap `command -v`-checks these and
/// installs what's missing BEFORE the first destructive step (#16).
pub(crate) const BASE_TOOLS: &[&str] = &[
    "findmnt", "lsblk", "blockdev", "wipefs", "sfdisk", "partprobe",
    "mount", "umount", "mountpoint", "sync", "mktemp", "pv", "du",
];

/// Extra tools a captured filesystem type needs (mkfs + uuid tuning).
pub(crate) fn tools_for_fstype(fs: &str) -> &'static [&'static str] {
    match fs {
        "btrfs" => &["btrfs", "mkfs.btrfs", "btrfstune"],
        "ext4" => &["mkfs.ext4", "tune2fs"],
        "xfs" => &["mkfs.xfs", "xfs_admin"],
        "vfat" => &["mkfs.vfat"],
        "swap" => &["mkswap"],
        _ => &[],
    }
}

/// Tools a successful stream's engine needs at restore time.
pub(crate) fn engine_tools(engine: &str) -> &'static [&'static str] {
    match engine {
        "btrfs-send" => &["btrfs", "zstd"],
        "tar" => &["tar", "zstd"],
        // squashfs restores mount the image (ro, loop) + rsync it out —
        // unsquashfs is only the fallback inside keel_sq_mount_rsync.
        "squashfs" => &["rsync"],
        "borg" => &["borg"],
        _ => &[],
    }
}

/// Partition number from a member device path (`/dev/nvme0n1p3` → 3,
/// `/dev/sda3` → 3). Whole-disk paths (`/dev/sda`, `/dev/nvme0n1`) yield
/// None — their trailing digits are the disk instance, not a partition.
pub(crate) fn part_num_from_device(dev: &str) -> Option<u32> {
    let base = dev.rsplit('/').next().unwrap_or(dev);
    let digits_start = base.rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
    if digits_start >= base.len() {
        return None;
    }
    let num: u32 = base[digits_start..].parse().ok()?;
    let prefix = &base[..digits_start];
    // "<disk>p<N>" (nvme0n1p3, mmcblk0p2, loop0p1) or "<disk><N>"
    // (sda3, vdb2, hda1, xvda1).
    if prefix.ends_with('p')
        || prefix.starts_with("sd")
        || prefix.starts_with("vd")
        || prefix.starts_with("hd")
        || prefix.starts_with("xvd")
    {
        Some(num)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_lists_per_fstype_and_engine() {
        assert_eq!(tools_for_fstype("btrfs"), ["btrfs", "mkfs.btrfs", "btrfstune"]);
        assert_eq!(tools_for_fstype("swap"), ["mkswap"]);
        assert!(tools_for_fstype("f2fs").is_empty());
        assert_eq!(engine_tools("btrfs-send"), ["btrfs", "zstd"]);
        assert_eq!(engine_tools("squashfs"), ["rsync"]);
        assert!(engine_tools("plain").is_empty());
        assert!(BASE_TOOLS.contains(&"findmnt"));
        assert!(BASE_TOOLS.contains(&"partprobe"));
    }

    #[test]
    fn part_num_from_device_parses_partition_suffixes() {
        assert_eq!(part_num_from_device("/dev/nvme0n1p3"), Some(3));
        assert_eq!(part_num_from_device("/dev/nvme0n1p10"), Some(10));
        assert_eq!(part_num_from_device("/dev/mmcblk0p2"), Some(2));
        assert_eq!(part_num_from_device("/dev/sda3"), Some(3));
        assert_eq!(part_num_from_device("/dev/vdb2"), Some(2));
        assert_eq!(part_num_from_device("/dev/xvda1"), Some(1));
        // whole disks: the trailing digits are the instance, not a partition
        assert_eq!(part_num_from_device("/dev/sda"), None);
        assert_eq!(part_num_from_device("/dev/nvme0n1"), None);
        assert_eq!(part_num_from_device("/dev/disk/by-partuuid/deadc0de1234"), None);
    }
}
