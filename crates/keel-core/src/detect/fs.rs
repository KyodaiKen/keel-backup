//! Filesystem identity: findmnt/mountinfo parsing, subvolume detection,
//! device-of-path resolution. Portable across Linux/BSD filesystems.

use std::path::Path;

use anyhow::{Context, Result};

use super::btrfs::{btrfs_label_from_show, btrfs_members_from_show, btrfs_raid_from_df, member_serial, stdout_of};
use super::uuids::label_from_options;

/// Btrfs subvolumes under `roots` discovered by inode (stable across
/// btrfs-progs versions, unlike parsing `btrfs subvolume list`).
pub fn find_nested_subvolumes(roots: &[&str]) -> Vec<String> {
    let mut out = std::process::Command::new("find");
    let mut args: Vec<String> = Vec::new();
    for r in roots {
        args.push(r.to_string());
    }
    args.extend(["-xdev", "-mindepth", "1", "-type", "d", "-inum", "256"].iter().map(|s| s.to_string()));
    out.args(&args);
    let Ok(o) = out.output() else {
        return Vec::new();
    };
    // NOTE: find exits non-zero on unreadable subdirs (normal, e.g. as non-root);
    // stdout still contains the found subvolumes, so we ignore the status.
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .filter(|l| {
            let name = l.rsplit('/').next().unwrap_or(l);
            !name.starts_with(".keel-") && !name.starts_with(".btrbk-") && !name.contains("backup_snapshot")
        })
        .collect()
}

/// Is `path` a btrfs subvolume ROOT? Subvolume roots carry inode 256 on
/// btrfs (the same trick [`find_nested_subvolumes`] uses). Plain directories
/// inside a subvolume are NOT roots and cannot be snapshotted — capture
/// distinguishes the two: a snapshot failure on a real subvolume is a hard
/// error (refuse to degrade to the live tree), a non-root directory simply
/// has no snapshot to take.
pub(crate) fn is_btrfs_subvolume_root(path: &Path) -> bool {
    if super::sys::fs_type(path).as_deref() != Some("btrfs") {
        return false;
    }
    std::fs::metadata(path)
        .map(|m| {
            use std::os::unix::fs::MetadataExt;
            m.ino() == 256
        })
        .unwrap_or(false)
}

/// Resolve the stable, filesystem-agnostic identity of the filesystem holding
/// `path` (or the mount containing it).
///
/// Root-free: `findmnt` (source/fstype/uuid), `btrfs filesystem show`/`df`
/// (via the mountpoint) for btrfs member + RAID topology, and sysfs for member
/// serials. `findmnt` reports essentially every Linux/BSD filesystem, so this
/// is portable across ext4, xfs, btrfs, f2fs, zfs, ufs, …
pub(crate) fn fs_identity(path: &Path) -> Result<crate::manifest::FsIdentity> {
    use crate::manifest::{FsIdentity, FsMember};

    // 1) findmnt: SOURCE FSTYPE UUID OPTIONS. `--target` (NOT the
    // positional form): it resolves the mount CONTAINING `path`, walking
    // up — the positional form only matches EXACT mount targets, so every
    // path that is not itself a mount point resolved to nothing. That lost
    // the fs identity of nested subvolume paths that are not separately
    // mounted (lab-pc field report 2026-12-19: /var/lib/portables,
    // /var/lib/machines, /.snapshots landed in the manifest with `fs: None`
    // → restore could not place them → MANUAL skip). Verified on the host:
    // `findmnt --target /mnt/data/GIT` → the containing btrfs mount, while
    // the positional form exits 1.
    let out = std::process::Command::new("findmnt")
        .args(["-n", "-o", "SOURCE,FSTYPE,UUID,OPTIONS", "--target"])
        .arg(path)
        .output()
        .context("spawning findmnt")?;
    if !out.status.success() {
        anyhow::bail!(
            "findmnt failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (source, fstype, uuid, options) = parse_findmnt(&line)
        .with_context(|| format!("unparseable findmnt output for {path:?}: {line:?}"))?;
    let device = strip_subvol(&source);
    let mut label = label_from_options(&options);

    // Non-btrfs: single device, no array topology.
    if fstype != "btrfs" {
        return Ok(FsIdentity {
            fstype,
            uuid,
            label,
            members: vec![FsMember { device: device.clone(), serial: member_serial(&device) }],
            data_raid: None,
            meta_raid: None,
        });
    }

    // btrfs: enumerate members + RAID topology + (possibly) the label.
    let p = path.to_string_lossy().to_string();
    let show = stdout_of("btrfs", &["filesystem", "show", &p]);
    let df = stdout_of("btrfs", &["filesystem", "df", &p]);
    let mut members = btrfs_members_from_show(&show);
    if members.is_empty() {
        members.push(device.clone());
    }
    let (data_raid, meta_raid) = btrfs_raid_from_df(&df);
    label = label.or_else(|| btrfs_label_from_show(&show).filter(|s| !s.is_empty()));
    let members = members
        .into_iter()
        .map(|d| FsMember { device: d.clone(), serial: member_serial(&d) })
        .collect();
    Ok(FsIdentity { fstype, uuid, label, members, data_raid, meta_raid })
}

/// Parse one `findmnt -n -o SOURCE,FSTYPE,UUID,OPTIONS` line.
fn parse_findmnt(line: &str) -> Option<(String, String, String, String)> {
    let mut it = line.split_whitespace();
    let source = it.next()?.to_string();
    let fstype = it.next()?.to_string();
    let uuid = it.next()?.to_string();
    let options = it.collect::<Vec<_>>().join(" ");
    Some((source, fstype, uuid, options))
}

/// Strip a btrfs subvolume suffix: `/dev/nvme1n1p3[/root]` → `/dev/nvme1n1p3`.
pub(crate) fn strip_subvol(source: &str) -> String {
    source.split('[').next().unwrap_or(source).to_string()
}

/// The subvolume `path` lives in, relative to the filesystem top
/// (`root`, `home`, `var/lib/machines`, …). `None` = top-level, non-btrfs,
/// or unresolvable. Root-free: parses `findmnt`'s OPTIONS `subvol=` field.
///
/// Restore tooling needs this: a received btrfs stream lands as a subvolume
/// under the snapshot's name, and renaming it to the captured name is what
/// makes fstab's `subvol=` entries (and therefore the first boot) work.
pub(crate) fn subvol_of(path: &Path) -> Option<String> {
    let out = std::process::Command::new("findmnt")
        .args(["-n", "-o", "OPTIONS"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_subvol_option(&String::from_utf8_lossy(&out.stdout))
}

/// Pure: extract the `subvol=` value from a findmnt OPTIONS field.
/// `subvol=/` (top-level) and absent → `None`; `/root` → `Some("root")`.
/// The OPTIONS column is comma-separated (findmnt joins options with commas).
fn parse_subvol_option(options: &str) -> Option<String> {
    // Split on newlines too: raw `findmnt` stdout carries a trailing '\n',
    // and long OPTIONS lists wrap across lines.
    for tok in options.split([',', ' ', '\n']) {
        if let Some(v) = tok.strip_prefix("subvol=") {
            let v = v.trim_start_matches('/');
            if v.is_empty() {
                return None; // top-level subvolume
            }
            return Some(v.to_string());
        }
    }
    None
}

/// The filesystem-TOP-relative path of an UNMOUNTED btrfs subvolume root —
/// the case [`subvol_of`] cannot resolve.
///
/// `subvol_of` parses findmnt's `subvol=` option, which only exists for
/// MOUNTED subvolumes. A nested subvolume that is not separately mounted
/// (lab-pc field report 2026-12-19: `/var/lib/portables`,
/// `/var/lib/machines`, `/.snapshots` — real subvolume roots, but no mount
/// point of their own) carries no `subvol=` → the manifest lost the name →
/// restore could not rename the received stream (WARN "place it manually",
/// the subvol stranded under its `.keel-*` captured name).
///
/// Root-free: a subvolume root carries inode 256 (the
/// [`is_btrfs_subvolume_root`] check — the same trick
/// [`find_nested_subvolumes`] uses, no root needed), and the filesystem-top
/// path is computed from the CONTAINING mount (`findmnt --target`):
/// `<containing subvol>/<path relative to the mount>`. Returns `None` when
/// `path` is not a subvolume root, is not on btrfs, or IS itself a mount
/// point (then `subvol_of` owns it).
pub fn subvol_path_from_top(path: &Path) -> Option<String> {
    if !is_btrfs_subvolume_root(path) {
        return None;
    }
    let out = std::process::Command::new("findmnt")
        .args(["-n", "-o", "TARGET,OPTIONS", "--target"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout);
    subvol_path_from_mount(path, line.trim())
}

/// Pure core of [`subvol_path_from_top`]: `path` + one
/// `findmnt -n -o TARGET,OPTIONS --target` line → the filesystem-top
/// relative subvol path. Split out so the join logic is unit-testable
/// without a live btrfs. Returns `None` when `path` is not under the
/// reported mount or IS the mount point (a mounted subvol — `subvol_of`
/// owns that case).
pub(crate) fn subvol_path_from_mount(path: &Path, findmnt_line: &str) -> Option<String> {
    let mut it = findmnt_line.split_whitespace();
    let mount = it.next()?;
    let opts = it.collect::<Vec<_>>().join(" ");
    // The containing mount's subvolume ("" = top-level / subvolid=5 mount).
    let sub = parse_subvol_option(&opts).unwrap_or_default();
    // The source path relative to the containing mount.
    let rel = path.strip_prefix(mount).ok()?;
    let rel = rel.to_string_lossy().trim_start_matches('/').to_string();
    if rel.is_empty() {
        // `path` IS the mount point — a mounted subvol; `subvol_of` owns it.
        return None;
    }
    Some(if sub.is_empty() { rel } else { format!("{sub}/{rel}") })
}

/// Resolve the block device backing the filesystem that contains `path`
/// (e.g. `/dev/nvme0n1p3`), stripping any btrfs subvolume suffix.
///
/// Used to tell nested subvolumes on the SAME filesystem apart from separate
/// disks/filesystems that `find -xdev` happens to stat (btrfs gives each
/// subvolume a distinct st_dev, so st_dev comparison is unreliable here).
/// Root-free: `findmnt` works unprivileged. Returns `None` when the path
/// can't be resolved.
/// Pure: extract one option's value from a findmnt OPTIONS field
/// (comma/space/newline separated — the same tokenising
/// `parse_subvol_option` uses). `findmnt_opt(opts, "subvolid")`
/// on `rw,subvolid=257,subvol=/root` → `"257"`.
pub fn findmnt_opt(options: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    for tok in options.split([',', ' ', '\n']) {
        if let Some(v) = tok.strip_prefix(prefix.as_str()) {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// The subvolid the mount covering `mp` currently reports (findmnt; None =
/// not readable, not btrfs, or no subvolid option reported).
pub fn mounted_subvolid(mp: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("findmnt")
        .args(["-n", "-o", "FSTYPE,OPTIONS"])
        .arg(mp)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut it = line.split_whitespace();
    if it.next().unwrap_or("") != "btrfs" {
        return None;
    }
    let opts = it.collect::<Vec<_>>().join(" ");
    findmnt_opt(&opts, "subvolid")
}

pub(crate) fn device_of(path: &str) -> Option<String> {
    // `--target` resolves to the mount CONTAINING `path` (walking up); the
    // positional form only matches exact mount targets, which would miss
    // nested subvolume paths that are not separate mounts (e.g. /swap).
    let out = std::process::Command::new("findmnt")
        .args(["-n", "-o", "SOURCE", "--target", path])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let source = line.split_whitespace().next()?;
    Some(strip_subvol(source))
}
#[cfg(test)]
mod tests {
    use super::*;

    /// B1 (Kyo 2026-12-22): findmnt OPTIONS tokenising for the two-step
    /// mount — `subvolid=` / `subvol=` extraction, wrapped lines, misses.
    #[test]
    fn findmnt_opt_extracts_subvol_identity() {
        let opts = "rw,relatime,seclabel,ssd,discard=async,space_cache=v2,subvolid=257,subvol=/root";
        assert_eq!(findmnt_opt(opts, "subvolid").as_deref(), Some("257"));
        assert_eq!(findmnt_opt(opts, "subvol").as_deref(), Some("/root"));
        // Wrapped OPTIONS (findmnt wraps long lines) + a top-level mount
        // (subvolid=5; the raw `subvol=/` value trims to empty — the
        // caller filters it, see the offline mount in tui/offline.rs).
        let wrapped = "rw,relatime,subvolid=5,subvol=/\n ro,seclabel";
        assert_eq!(findmnt_opt(wrapped, "subvolid").as_deref(), Some("5"));
        assert_eq!(findmnt_opt(wrapped, "subvol").as_deref(), Some("/"));
        assert_eq!(findmnt_opt(opts, "fstype"), None);
    }

    // Only the tests below probe container state; keep the import test-local so a
    // plain (non-test) build doesn't see an unused import.
    use crate::detect::sys::running_in_container;

    #[test]
    fn parse_findmnt_btrfs_subvol() {
        let line = "/dev/nvme1n1p3[/root] btrfs c9128c9a-51e9-42fd-aaaa-7874cff6d0f3 rw,relatime,seclabel,subvol=/root";
        let (source, fstype, uuid, options) = parse_findmnt(line).expect("parse");
        assert_eq!(source, "/dev/nvme1n1p3[/root]");
        assert_eq!(fstype, "btrfs");
        assert_eq!(uuid, "c9128c9a-51e9-42fd-aaaa-7874cff6d0f3");
        assert!(options.contains("subvol=/root"));
        assert_eq!(strip_subvol(&source), "/dev/nvme1n1p3");
    }

    #[test]
    fn strip_subvol_plain_and_nested() {
        // device_of() relies on this to compare filesystems: the subvolume
        // suffix must be stripped so two subvolumes of one device compare equal.
        assert_eq!(strip_subvol("/dev/nvme1n1"), "/dev/nvme1n1");
        assert_eq!(strip_subvol("/dev/nvme0n1p3[/root]"), "/dev/nvme0n1p3");
        assert_eq!(strip_subvol("/dev/nvme0n1p3[/home]"), "/dev/nvme0n1p3");
        assert_eq!(strip_subvol("/dev/mapper/luks-abc[root]"), "/dev/mapper/luks-abc");
    }

    #[test]
    fn parse_findmnt_ext4_plain() {
        let line = "/dev/nvme1n1p2 ext4 ea2c1065-a1bd-4d01-a5e9-da0b9f74e9ce rw,relatime,seclabel";
        let (source, fstype, uuid, _options) = parse_findmnt(line).expect("parse");
        assert_eq!(source, "/dev/nvme1n1p2");
        assert_eq!(fstype, "ext4");
        assert_eq!(uuid, "ea2c1065-a1bd-4d01-a5e9-da0b9f74e9ce");
        assert_eq!(strip_subvol(&source), "/dev/nvme1n1p2");
    }

    #[test]
    fn parse_findmnt_short_line_is_none() {
        assert_eq!(parse_findmnt("only-two"), None);
    }

    #[test]
    fn fs_identity_live_root_btrfs_single() {
        if running_in_container() {
            eprintln!("skipping: live host test (inside a container)");
            return;
        }
        let id = fs_identity(Path::new("/")).expect("fs_identity(/)");
        assert_eq!(id.fstype, "btrfs");
        assert!(!id.uuid.is_empty());
        assert_eq!(id.members.len(), 1, "single-device btrfs has one member");
        assert!(id.data_raid.is_some(), "btrfs carries a data raid level");
    }

    #[test]
    fn fs_identity_live_data_array_raid0() {
        if running_in_container() {
            eprintln!("skipping: live host test (inside a container)");
            return;
        }
        if !Path::new("/mnt/data").is_dir() {
            eprintln!("skipping: /mnt/data not mounted");
            return;
        }
        let id = fs_identity(Path::new("/mnt/data")).expect("fs_identity(/mnt/data)");
        assert_eq!(id.fstype, "btrfs");
        assert_eq!(id.members.len(), 2, "two-member array");
        assert_eq!(id.data_raid.as_deref(), Some("raid0"));
        assert!(id.members[0].serial.is_some(), "member serial captured");
    }

    #[test]
    fn parse_subvol_option_variants() {
        // real findmnt OPTIONS from FELINE
        assert_eq!(
            parse_subvol_option(
                "rw,relatime,seclabel,ssd,discard=async,space_cache=v2,subvolid=257,subvol=/root"
            ),
            Some("root".to_string())
        );
        assert_eq!(
            parse_subvol_option("rw,relatime,subvolid=256,subvol=/home"),
            Some("home".to_string())
        );
        // top-level → None
        assert_eq!(
            parse_subvol_option("rw,noatime,subvolid=5,subvol=/"),
            None
        );
        // non-btrfs (no subvol= token) → None
        assert_eq!(parse_subvol_option("rw,relatime,seclabel"), None);
        // nested subvolume paths keep their relative structure
        assert_eq!(
            parse_subvol_option("rw,subvol=/var/lib/machines"),
            Some("var/lib/machines".to_string())
        );
        assert_eq!(parse_subvol_option(""), None);
        // regression: trailing newline from raw findmnt stdout must not leak
        // into the value (live-host subvol_live_feline_layout caught this)
        assert_eq!(
            parse_subvol_option("rw,relatime,subvolid=257,subvol=/root\n"),
            Some("root".to_string())
        );
    }

    /// Pure core of [`subvol_path_from_top`] — the capture-side fix for
    /// Kyo's field report 2026-12-19 (unmounted nested subvolume roots lost
    /// their manifest name → restore could not rename the received stream).
    #[test]
    fn subvol_path_from_mount_joins_containing_subvol_and_rel() {
        use std::path::Path;
        // Nested subvol inside a NAMED containing subvolume (lab-pc shape:
        // /var/lib/portables inside the root subvol "root").
        assert_eq!(
            subvol_path_from_mount(
                Path::new("/var/lib/portables"),
                "/ rw,relatime,subvolid=257,subvol=/root"
            )
            .as_deref(),
            Some("root/var/lib/portables")
        );
        // Nested subvol inside a TOP-LEVEL (subvolid=5) containing mount.
        assert_eq!(
            subvol_path_from_mount(
                Path::new("/mnt/data/GIT/x"),
                "/mnt/data rw,subvolid=5,subvol=/"
            )
            .as_deref(),
            Some("GIT/x")
        );
        // No subvol= token at all (top-level mount) → bare relative path.
        assert_eq!(
            subvol_path_from_mount(Path::new("/var/lib/foo"), "/ rw,relatime").as_deref(),
            Some("var/lib/foo")
        );
        // The path IS the mount point → a mounted subvol (subvol_of owns it).
        assert_eq!(
            subvol_path_from_mount(Path::new("/"), "/ rw,subvolid=257,subvol=/root"),
            None
        );
        // The path is not under the reported mount → cannot compute.
        assert_eq!(
            subvol_path_from_mount(Path::new("/var/lib/foo"), "/mnt/data rw,subvol=/"),
            None
        );
        // Degenerate findmnt line → None.
        assert_eq!(subvol_path_from_mount(Path::new("/x"), ""), None);
    }

    /// [`subvol_path_from_top`] end-to-end on the live host. FELINE carries
    /// no unmounted nested subvolume to exercise the positive path (that is
    /// the pure test's job), so this asserts the two None shapes that hold
    /// on ANY host: a non-subvolume directory, and a mount point itself.
    #[test]
    fn subvol_path_from_top_live_none_shapes() {
        if running_in_container() {
            eprintln!("skipping: live host test (inside a container)");
            return;
        }
        // /usr/share is a plain directory inside the root fs — not a
        // subvolume root (inode != 256) → None regardless of fstype.
        assert_eq!(
            subvol_path_from_top(Path::new("/usr/share")),
            None,
            "a plain directory is not a subvolume root"
        );
        // / is a mount point — even when it IS a subvolume root, the
        // relative part is empty → None (subvol_of owns mounted subvols).
        assert_eq!(subvol_path_from_top(Path::new("/")), None, "the mount point itself");
    }

    #[test]
    fn subvol_live_feline_layout() {
        if running_in_container() {
            eprintln!("skipping: live host test (inside a container)");
            return;
        }
        // FELINE: / and /home are named subvolumes on nvme1n1p3; /mnt/data
        // is the btrfs filesystem top level.
        assert_eq!(subvol_of(Path::new("/")).as_deref(), Some("root"));
        assert_eq!(subvol_of(Path::new("/home")).as_deref(), Some("home"));
        if Path::new("/mnt/data").is_dir() {
            assert_eq!(subvol_of(Path::new("/mnt/data")), None, "data fs is top-level");
        }
        // ext4 /boot: no subvol concept
        assert_eq!(subvol_of(Path::new("/boot")), None);
    }

    #[test]
    fn fs_identity_live_boot_ext4() {
        if running_in_container() {
            eprintln!("skipping: live host test (inside a container)");
            return;
        }
        if !Path::new("/boot").is_dir() {
            eprintln!("skipping: /boot not present");
            return;
        }
        let id = fs_identity(Path::new("/boot")).expect("fs_identity(/boot)");
        assert_eq!(id.fstype, "ext4");
        assert!(!id.uuid.is_empty());
        assert_eq!(id.members.len(), 1);
        assert!(id.data_raid.is_none(), "non-btrfs has no raid level");
        assert!(id.meta_raid.is_none());
    }
}
