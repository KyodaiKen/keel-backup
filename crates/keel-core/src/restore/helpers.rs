//! Bash helper snippets and tool lists the generated RESTORE.sh relies on.

/// Build the RESTORE.sh text for the day directory.
/// twin: native/exec/runners/receive.rs `run_btrfs` — receive landing guard
/// per af28f23 (restore/TWIN.md, pair "d · btrfs receive").
///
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
        # A plain directory already at the target makes `btrfs subvolume
        # snapshot` silently NEST the snapshot inside it under the source's
        # basename (exit 0!) — the restore then "succeeds" with the data
        # hidden one level down. Clear an empty
        # plain dir first; refuse anything non-empty or itself a subvolume.
        if [ -e "$topmnt/$target" ]; then
            if btrfs subvolume show "$topmnt/$target" >/dev/null 2>&1; then
                echo "  FATAL: $topmnt/$target is already a subvolume — refusing to nest '$new' inside it" >&2
                return 1
            fi
            rmdir "$topmnt/$target" 2>/dev/null || {
                echo "  FATAL: $topmnt/$target exists and is not an empty directory — refusing to nest '$new' inside it" >&2
                return 1
            }
        fi
        btrfs subvolume snapshot "$topmnt/$new" "$topmnt/$target" || return 1
        # a leftover received copy is harmless; never abort the restore over it
        btrfs subvolume delete "$topmnt/$new" || echo "  WARN: received subvolume '$new' kept as leftover" >&2
        step "received $(basename "$art") -> subvolume '$target'"
    else
        echo "  WARN: could not identify the received subvolume for '$target'" >&2
    fi
}
"#;

/// twin: native/exec/runners/ `run_squashfs` + `run_rsync_into` — loop-mount
/// ro + rsync out, unsquashfs -no-xattrs fallback (restore/TWIN.md, pairs
/// "d · squashfs" / "d · rsync leg").
///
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

/// twin: native/exec/runners/borg.rs `run_borg` — env-only passphrase
/// posture; repo discovery differs (TWIN.md lag L3).
///
/// Borg helpers for borg-backed restores (OS + aux + boot content). Pushed
/// unconditionally next to PV_HELPER so `generate` stays a pure function of
/// the day. `keel_borg_find_repo` re-discovered its shape from the OS-only
/// inline version (dca19fa:1): the captured repo path is now a parameter,
/// because aux sources may live in a DIFFERENT repo than the OS capture —
/// each `keel_borg_place` call resolves its own.
pub(crate) const BORG_HELPER: &str = r#"
# find a usable location for a captured borg repo path.
# $1=captured repo path → prints the resolved repo dir, or fails.
# Auto-discovery (Kyo 2026-12-18): the captured path assumed the backup
# disk was mounted where the source system had it. On a live image it
# often is not — find the repo wherever the disk lives: first among the
# existing mounts, then by probing unmounted filesystems READ-ONLY (the
# backup disk is never modified; a found disk is mounted ro at
# /mnt/keel-borg so `borg extract` — a read operation — stays safe).
keel_borg_find_repo() {
    local cap="$1" base m d tmp
    base="${cap##*/}"
    # Defense in depth (Kyo 2026-12-18): a malformed captured repo path
    # (e.g. a bare trailing slash) yields an EMPTY basename, and the mount
    # scan would then match `[ -d "$m/" ]` on the FIRST mount (`/`) →
    # false-positive "//". Refuse instead of discovering garbage.
    if [ -z "$base" ]; then
        echo "  the captured repo path '$cap' has no usable directory name" >&2
        return 1
    fi
    # 1. the backup disk is already mounted somewhere
    while read -r m; do
        [ -n "$m" ] && [ -d "$m/$base" ] && { printf '%s\n' "$m/$base"; return 0; }
    done < <(findmnt -rn -o TARGET 2>/dev/null)
    # 2. not mounted: probe candidate filesystems read-only
    tmp=$(mktemp -d /mnt/keel-repo.XXXXXX 2>/dev/null) || return 1
    while read -r d; do
        mount -o ro "$d" "$tmp" 2>/dev/null || continue
        if [ -d "$tmp/$base" ]; then
            umount "$tmp" 2>/dev/null
            mkdir -p /mnt/keel-borg 2>/dev/null
            if mount -o ro "$d" /mnt/keel-borg 2>/dev/null; then
                printf '%s\n' "/mnt/keel-borg/$base"; return 0
            fi
            if mount -o ro "$d" "$tmp" 2>/dev/null; then
                printf '%s\n' "$tmp/$base"; return 0
            fi
        fi
        umount "$tmp" 2>/dev/null
    done < <(lsblk -rno NAME,FSTYPE,MOUNTPOINT 2>/dev/null | awk '$3 == "" && $2 ~ /^(ext2|ext3|ext4|xfs|btrfs|vfat)$/ { print "/dev/" $1 }')
    rmdir "$tmp" 2>/dev/null
    return 1
}

# extract one borg tree archive into a destination directory.
# $1=captured repo  $2=archive  $3=strip (numeric N; 0 = extract as-is)
# $4=destination dir
# borg stores keel/3 tree captures with the FULL capture path as leading
# components (the snapshot path, leading slash stripped — verified borg
# 1.4.5), so strip = the component count (`/.keel-rootfs` → 1,
# `/mnt/.keel-x` → 2, `/boot/efi` → 2) unpacks the tree's CONTENTS into
# $dst. The repo is resolved per call: the captured path when mounted, else
# re-discovered (the confirm section's discovery may have left the disk
# mounted ro at /mnt/keel-borg, which the mount scan finds immediately).
keel_borg_place() {
    local cap="$1" archive="$2" strip="$3" dst="$4" repo byp=""
    if [ -d "$cap" ]; then
        repo="$cap"
    else
        repo="$(keel_borg_find_repo "$cap")" || {
            echo "  FATAL: borg repo '$cap' not found — cannot extract $archive" >&2
            return 1
        }
    fi
    # --bypass-lock only when the repo sits on the read-only discovery mount:
    # borg's lock check fails on a write-protected repo dir even for reads
    # (verified borg 1.4.5). A rw-mounted repo keeps normal lock semantics.
    case "$repo" in /mnt/keel-borg/*) byp="--bypass-lock";; esac
    mkdir -p "$dst"
    local strip_args=""
    [ "$strip" = "0" ] || strip_args="--strip-components $strip"
    # borg exit 1 = EXIT_WARNING: the archive was extracted, but some
    # attributes the target filesystem cannot hold were skipped (field bug
    # 2026-12-18: the /boot archive carries the boot/efi mountpoint's
    # SELinux xattr; setting it on vfat fails ENOTSUP → borg exit 1 →
    # `set -e` killed the script). Data is on disk — warn loudly, keep
    # going. Anything >= 2 is a real error and stays fatal.
    (cd "$dst" && borg extract $byp --progress $strip_args "$repo::$archive") || {
        rc=$?
        [ "$rc" = 1 ] || return "$rc"
        echo "  ⚠ borg finished '$archive' with warnings (exit 1) — data extracted; some attributes the target filesystem cannot hold were skipped" >&2
    }
}
"#;

/// related (not a strict twin): native/exec/runners/progress.rs — native
/// parses the engines' own progress instead of piping pv (TWIN.md, pair
/// "d · progress").
///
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
