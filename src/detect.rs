//! Capability registry: what THIS system can back up, and why.
//!
//! Every entry carries an applicability verdict plus a human-readable reason
//! and evidence. The TUI dropdown shows only the applicable ones; the "i"
//! button reveals the rest with their reasons. The CLI does the same via
//! `keel doctor`.

use std::path::Path;

use anyhow::{Context, Result};

/// One backup capability as seen by the current system.
#[derive(Debug, Clone)]
pub struct Capability {
    /// Stable id, e.g. `btrfs-send`.
    pub id: &'static str,
    /// Human title.
    pub title: String,
    /// True when this system could use this capability.
    pub applicable: bool,
    /// Why it is applicable / hidden (one line, shown in the "i" view).
    pub reason: String,
    /// Concrete evidence (fstypes, binary paths, mounts).
    pub evidence: Vec<String>,
    /// True when the keel engine for it is implemented in this version.
    /// Applicable-but-unimplemented engines are visible but not selectable.
    pub implemented: bool,
}

/// Filesystem type of the mount containing `path` (from /proc/mounts).
pub fn fs_type(path: &Path) -> Option<String> {
    let mounts = std::fs::read_to_string("/proc/mounts").ok()?;
    let mut best: Option<(usize, String)> = None;
    let path_str = path.to_str()?;
    for line in mounts.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let mnt = cols[1];
        let contained = if mnt == "/" {
            true
        } else {
            path_str == mnt || path_str.starts_with(&format!("{mnt}/"))
        };
        if !contained {
            continue;
        }
        let cand = (mnt.len(), cols[2].to_string());
        match &best {
            Some((len, _)) if *len >= cand.0 => {}
            _ => best = Some(cand),
        }
    }
    best.map(|(_, fs)| fs)
}

/// True when `path` is its own mount point (a separate partition/subvolume).
pub fn is_mountpoint(path: &str) -> bool {
    let mounts = match std::fs::read_to_string("/proc/mounts") {
        Ok(m) => m,
        Err(_) => return false,
    };
    mounts
        .lines()
        .any(|l| l.split_whitespace().nth(1) == Some(path))
}

/// Locate a binary on PATH.
pub fn which(bin: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let cand = dir.join(bin);
        if cand.is_file() {
            return Some(cand.to_string_lossy().to_string());
        }
    }
    None
}

/// The uid/gid of a user from /etc/passwd (Linux).
pub fn user_ids(user: &str) -> Option<(u32, u32)> {
    let pw = std::fs::read_to_string("/etc/passwd").ok()?;
    for line in pw.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() >= 5 && f[0] == user {
            let uid: u32 = f[2].parse().ok()?;
            let gid: u32 = f[3].parse().ok()?;
            return Some((uid, gid));
        }
    }
    None
}

/// The effective UID (from /proc/self/status; Linux).
pub fn euid() -> u32 {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            if let Some(t) = rest.split_whitespace().next() {
                if let Ok(v) = t.parse() {
                    return v;
                }
            }
        }
    }
    u32::MAX
}

/// Hostname (short).
pub fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .arg("-s")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_else(|| "unknown-host".into())
}

/// Free bytes on the filesystem containing `path` (df, bytes).
pub fn free_bytes(path: &Path) -> Option<u64> {
    let out = std::process::Command::new("df")
        .args(["-B1", "--output=avail"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(1)?
        .trim()
        .parse()
        .ok()
}

/// Parse a human size like `"50G"`, `"1T"`, `"512M"`, `"2gib"`, or plain bytes.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().trim_end_matches(['b', 'B']).trim_end_matches(['i', 'I']);
    let (num_part, mult) = match s.chars().last() {
        Some(c) if c.is_ascii_alphabetic() => {
            let m = match c {
                'K' | 'k' => 1 << 10,
                'M' | 'm' => 1 << 20,
                'G' | 'g' => 1 << 30,
                'T' | 't' => 1 << 40,
                'P' | 'p' => 1 << 50,
                _ => return None,
            };
            (&s[..s.len() - c.len_utf8()], m)
        }
        _ => (s, 1),
    };
    let n: u64 = num_part.parse().ok()?;
    Some(n * mult)
}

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

/// The full capability verdict for the current system.
pub fn registry() -> Vec<Capability> {
    let mut caps = Vec::new();

    let root_fs = fs_type(Path::new("/"));
    let home_fs = fs_type(Path::new("/home"));
    let btrfs_bin = which("btrfs");
    let zstd_bin = which("zstd");
    let tar_bin = which("tar");
    let squash_bin = which("mksquashfs");
    let borg_bin = which("borg");
    let pg_bin = which("pg_dump");
    let podman_bin = which("podman");
    let sfdisk_bin = which("sfdisk");
    let root = euid() == 0;

    let any_btrfs = matches!(root_fs.as_deref(), Some("btrfs")) || matches!(home_fs.as_deref(), Some("btrfs"));

    caps.push(Capability {
        id: "btrfs-send",
        title: "btrfs send/receive — subvolume streams".into(),
        applicable: any_btrfs && btrfs_bin.is_some() && zstd_bin.is_some() && root,
        reason: if any_btrfs && btrfs_bin.is_some() && zstd_bin.is_some() && root {
            format!("btrfs on /: {}, /home: {}; tools present",
                    matches!(root_fs.as_deref(), Some("btrfs")),
                    matches!(home_fs.as_deref(), Some("btrfs")))
        } else if !any_btrfs {
            "no btrfs mounts on this system".into()
        } else if !root {
            "btrfs found but keel needs root to snapshot (re-run via sudo)".into()
        } else {
            "btrfs tools or zstd missing".into()
        },
        evidence: vec![
            format!("/ fstype = {:?}", root_fs),
            format!("/home fstype = {:?}", home_fs),
            format!("btrfs = {:?}", btrfs_bin),
            format!("zstd = {:?}", zstd_bin),
            format!("euid = {}", euid()),
        ],
        implemented: true,
    });

    caps.push(Capability {
        id: "tar-zstd",
        title: "tar + zstd — whole-tree archive".into(),
        applicable: tar_bin.is_some() && zstd_bin.is_some(),
        reason: if tar_bin.is_some() && zstd_bin.is_some() {
            "fallback engine for non-COW filesystems (ext4, xfs without reflinks…)".into()
        } else {
            "tar or zstd missing".into()
        },
        evidence: vec![format!("tar = {:?}", tar_bin), format!("zstd = {:?}", zstd_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "squashfs",
        title: "mksquashfs — read-only image".into(),
        applicable: squash_bin.is_some(),
        reason: if squash_bin.is_some() {
            "image engine for home/extra payloads".into()
        } else {
            "mksquashfs missing".into()
        },
        evidence: vec![format!("mksquashfs = {:?}", squash_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "borg",
        title: "borg — deduplicated, incremental archives".into(),
        applicable: borg_bin.is_some(),
        reason: if borg_bin.is_some() {
            "repo + passphrase file configured per profile (methods.borg); passphrase is never hardcoded".into()
        } else {
            "borg binary missing".into()
        },
        evidence: vec![format!("borg = {:?}", borg_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "pg-dump",
        title: "pg_dump -Fc — PostgreSQL".into(),
        applicable: pg_bin.is_some(),
        reason: if pg_bin.is_some() {
            "databases are listed in the profile".into()
        } else {
            "pg_dump missing (no PostgreSQL tools found)".into()
        },
        evidence: vec![format!("pg_dump = {:?}", pg_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "podman-save",
        title: "podman commit+save — container state".into(),
        applicable: podman_bin.is_some(),
        reason: if podman_bin.is_some() {
            "containers are listed in the profile".into()
        } else {
            "podman missing".into()
        },
        evidence: vec![format!("podman = {:?}", podman_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "systemd-state",
        title: "systemctl list-unit-files — unit state snapshot".into(),
        applicable: which("systemctl").is_some(),
        reason: if which("systemctl").is_some() {
            "enabled/masked unit list captured for bare-metal restore".into()
        } else {
            "systemctl missing (not a systemd host?)".into()
        },
        evidence: vec![format!("systemctl = {:?}", which("systemctl"))],
        implemented: true,
    });

    caps.push(Capability {
        id: "gpt",
        title: "GPT / bare-metal layout dump".into(),
        applicable: sfdisk_bin.is_some(),
        reason: if sfdisk_bin.is_some() {
            "partition table + drive metadata for bare-metal restore".into()
        } else {
            "sfdisk missing".into()
        },
        evidence: {
            let mut v = vec![format!("sfdisk = {:?}", sfdisk_bin)];
            if let Some(d) = disk_for_mountpoint("/") {
                v.push(format!("disk holding / = /dev/{}", d));
            }
            v
        },
        implemented: true,
    });

    caps.push(Capability {
        id: "efi",
        title: "UEFI / boot partition archive".into(),
        applicable: Path::new("/boot/efi").is_dir() || Path::new("/boot").is_dir(),
        reason: if Path::new("/boot/efi").is_dir() {
            "/boot/efi present".into()
        } else if Path::new("/boot").is_dir() {
            "/boot present (no /boot/efi found)".into()
        } else {
            "no /boot directory".into()
        },
        evidence: vec![
            format!("/boot/efi = {:?}", Path::new("/boot/efi").is_dir()),
            format!("/boot = {:?}", Path::new("/boot").is_dir()),
            format!("efibootmgr = {:?}", which("efibootmgr")),
        ],
        implemented: true,
    });

    caps.push(Capability {
        id: "creds",
        title: "credentials snapshot (shadow, sudoers.d, machine-id)".into(),
        applicable: Path::new("/etc/shadow").exists(),
        reason: if Path::new("/etc/shadow").exists() {
            "/etc/shadow present (root can read it)".into()
        } else {
            "no /etc/shadow found".into()
        },
        evidence: vec![format!("/etc/shadow = {:?}", Path::new("/etc/shadow").exists())],
        implemented: true,
    });

    caps
}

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

/// Resolve the stable, filesystem-agnostic identity of the filesystem holding
/// `path` (or the mount containing it).
///
/// Root-free: `findmnt` (source/fstype/uuid), `btrfs filesystem show`/`df`
/// (via the mountpoint) for btrfs member + RAID topology, and sysfs for member
/// serials. `findmnt` reports essentially every Linux/BSD filesystem, so this
/// is portable across ext4, xfs, btrfs, f2fs, zfs, ufs, …
pub fn fs_identity(path: &Path) -> Result<crate::manifest::FsIdentity> {
    use crate::manifest::{FsIdentity, FsMember};

    // 1) findmnt: SOURCE FSTYPE UUID OPTIONS
    let out = std::process::Command::new("findmnt")
        .args(["-n", "-o", "SOURCE,FSTYPE,UUID,OPTIONS"])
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
fn strip_subvol(source: &str) -> String {
    source.split('[').next().unwrap_or(source).to_string()
}

/// The subvolume `path` lives in, relative to the filesystem top
/// (`root`, `home`, `var/lib/machines`, …). `None` = top-level, non-btrfs,
/// or unresolvable. Root-free: parses `findmnt`'s OPTIONS `subvol=` field.
///
/// Restore tooling needs this: a received btrfs stream lands as a subvolume
/// under the snapshot's name, and renaming it to the captured name is what
/// makes fstab's `subvol=` entries (and therefore the first boot) work.
pub fn subvol_of(path: &Path) -> Option<String> {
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

/// True when running inside a container: podman/docker drop this marker file.
/// Live host-topology tests use it to skip gracefully in containers, where
/// findmnt/mountinfo show the container's overlay instead of the host's real
/// filesystems (the tests assert the host's btrfs/ext4/RAID layout).
pub fn running_in_container() -> bool {
    std::path::Path::new("/run/.containerenv").exists()
}

/// Resolve the block device backing the filesystem that contains `path`
/// (e.g. `/dev/nvme0n1p3`), stripping any btrfs subvolume suffix.
///
/// Used to tell nested subvolumes on the SAME filesystem apart from separate
/// disks/filesystems that `find -xdev` happens to stat (btrfs gives each
/// subvolume a distinct st_dev, so st_dev comparison is unreliable here).
/// Root-free: `findmnt` works unprivileged. Returns `None` when the path
/// can't be resolved.
pub fn device_of(path: &str) -> Option<String> {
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

/// Extract `label=…` from a findmnt OPTIONS string, if present.
fn label_from_options(options: &str) -> Option<String> {
    options
        .split(',')
        .find_map(|kv| kv.strip_prefix("label=").map(|l| l.to_string()))
}

/// Root-free map of filesystem UUIDs from udev's `/dev/disk/by-uuid` symlinks.
/// Each entry is named by its UUID and points at the block device (e.g.
/// `../../sda1`). Returns canonical device path (`/dev/sda1`) → UUID. No root
/// and no `blkid` needed — the symlinks are world-readable.
pub fn by_uuid_map() -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    let Ok(rd) = std::fs::read_dir("/dev/disk/by-uuid") else {
        return m;
    };
    for ent in rd.flatten() {
        let uuid = ent.file_name().to_string_lossy().to_string();
        if let Ok(target) = ent.path().canonicalize() {
            m.insert(target.to_string_lossy().to_string(), uuid);
        }
    }
    m
}

/// True for filesystem-UUID shapes: the standard 8-4-4-4-12 hex form, or the
/// short FAT/vfat serial (4 hex - 4 hex).
fn is_fs_uuid_shape(s: &str) -> bool {
    let hex = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_hexdigit());
    let parts: Vec<&str> = s.split('-').collect();
    match parts.len() {
        5 => {
            parts[0].len() == 8
                && parts[1..4].iter().all(|p| p.len() == 4)
                && parts[4].len() == 12
                && parts.iter().all(|p| hex(p))
        }
        2 => parts[0].len() == 4 && parts[1].len() == 4 && hex(parts[0]) && hex(parts[1]),
        _ => false,
    }
}

/// Resolve a destination specifier to a filesystem UUID, root-free.
///
/// Accepts, in order:
///   - a UUID already (returned as-is if it has a UUID shape),
///   - a `/dev/…` block-device path (canonicalized, then looked up in
///     `/dev/disk/by-uuid`; a whole disk falls back to its first partition
///     that has a UUID),
///   - an existing mounted path (the block device backing it via findmnt).
///
/// Returns `None` when nothing resolvable is found. Used by `keel suggest
/// --dest` to stamp a stable `kind: uuid` destination candidate (TODO #5).
pub fn fs_uuid_for(dest: &str) -> Option<String> {
    let dest = dest.trim();
    if dest.is_empty() {
        return None;
    }
    if is_fs_uuid_shape(dest) {
        return Some(dest.to_string());
    }
    let map = by_uuid_map();
    let dev = if dest.starts_with("/dev/") {
        std::fs::canonicalize(dest).ok()?
    } else if Path::new(dest).exists() {
        std::path::PathBuf::from(device_of(dest)?)
    } else {
        return None;
    };
    let dev_s = dev.to_string_lossy().to_string();
    if let Some(u) = map.get(&dev_s) {
        return Some(u.clone());
    }
    // Whole disk given but the fs lives on a partition: first partition of the
    // disk that has a UUID (e.g. /dev/sda → /dev/sda1). Partitions are never
    // direct children of /sys/block, so a direct child means `name` is a disk;
    // the partition suffix must then be <digits> (sda1) or p<digits> (nvme0n1p1)
    // — a looser prefix match would hit nvme0n10p1 for disk nvme0n1.
    let name = dev_s.rsplit('/').next().unwrap_or("").to_string();
    if !Path::new("/sys/block").join(&name).is_dir() {
        return None;
    }
    map.iter()
        .find(|(d, _)| {
            let base = d.rsplit('/').next().unwrap_or("");
            if !base.starts_with(&name) || base.len() <= name.len() {
                return false;
            }
            let rest = &base[name.len()..];
            rest.chars().all(|c| c.is_ascii_digit())
                || (rest.starts_with('p') && rest.len() > 1 && rest[1..].chars().all(|c| c.is_ascii_digit()))
        })
        .map(|(_, u)| u.clone())
}

// --- block-device candidates for the TUI destination picker (TODO #5b) ---

/// One block device as the destination picker sees it: a whole disk or a
/// partition, with everything needed to choose a backup target — all
/// root-free (sysfs + udev symlinks + mountinfo).
#[derive(Debug, Clone, PartialEq)]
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

/// Enumerate block-device candidates for the destination picker (TODO #5b).
///
/// Root-free: `/sys/block` (disks + partition dirs), `/dev/disk/by-uuid`
/// and `by-label` (fs identities), `/proc/self/mountinfo` (what is where).
/// Virtual devices (loop/zram/ram/dm-) are excluded; device-mapper *holders*
/// of real disks flag the disk but do not hide it.
///
/// Ordering: each disk immediately followed by its partitions — the picker
/// renders them indented under the disk.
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
fn part_suffix_num(name: &str, disk: &str) -> u64 {
    let suffix = &name[disk.len()..];
    let digits = suffix.strip_prefix('p').unwrap_or(suffix);
    digits.parse().unwrap_or(0)
}

/// Root-free map of filesystem labels from udev's `/dev/disk/by-label`
/// symlinks (canonical device path → label). World-readable, no blkid.
pub fn by_label_map() -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    let Ok(rd) = std::fs::read_dir("/dev/disk/by-label") else {
        return m;
    };
    for ent in rd.flatten() {
        let label = ent.file_name().to_string_lossy().to_string();
        if let Ok(target) = ent.path().canonicalize() {
            m.insert(target.to_string_lossy().to_string(), label);
        }
    }
    m
}

/// The destination candidate a picker selection should stamp (TODO #5b):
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

/// Parse `btrfs filesystem show` output into member device paths.
///
/// Member lines look like `devid    1 size 0 used 0 path /dev/nvme0n1 MISSING`
/// — `path` is a mid-line token, so scan for it and take the following token.
fn btrfs_members_from_show(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let mut dev = None;
            while let Some(tok) = it.next() {
                if tok == "path" {
                    dev = it.next();
                    break;
                }
            }
            dev.filter(|d| d.starts_with("/dev/")).map(|d| d.to_string())
        })
        .collect()
}

/// Parse `btrfs filesystem df` output into (data_raid, meta_raid).
fn btrfs_raid_from_df(out: &str) -> (Option<String>, Option<String>) {
    let mut data = None;
    let mut meta = None;
    for l in out.lines() {
        let t = l.trim();
        if let Some(rest) = t.strip_prefix("Data,") {
            data = Some(raid_token(rest));
        } else if let Some(rest) = t.strip_prefix("Metadata,") {
            meta = Some(raid_token(rest));
        }
    }
    (data, meta)
}

/// ` RAID0:` → `raid0`, ` single:` → `single`.
fn raid_token(rest: &str) -> String {
    rest.trim()
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

/// Parse the `Label: '…'` value from `btrfs filesystem show` output.
fn btrfs_label_from_show(out: &str) -> Option<String> {
    for l in out.lines() {
        let t = l.trim();
        if let Some(rest) = t.strip_prefix("Label:") {
            let rest = rest.trim();
            if let Some(start) = rest.find('\'') {
                let after = &rest[start + 1..];
                if let Some(end) = after.find('\'') {
                    return Some(after[..end].to_string());
                }
            }
            return rest.split_whitespace().next().map(|s| s.to_string());
        }
    }
    None
}

/// Vendor serial of a block device via sysfs (world-readable).
fn member_serial(device: &str) -> Option<String> {
    let name = device.strip_prefix("/dev/")?;
    let p = format!("/sys/block/{name}/device/serial");
    std::fs::read_to_string(&p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// stdout of a command as a String (empty on error) — for best-effort
/// topology probing.
fn stdout_of(prog: &str, args: &[&str]) -> String {
    std::process::Command::new(prog)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_sizes() {
        assert_eq!(parse_size("50G"), Some(50 * (1 << 30)));
        assert_eq!(parse_size("1T"), Some(1 << 40));
        assert_eq!(parse_size("512M"), Some(512 * (1 << 20)));
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size("2gib"), Some(2 * (1 << 30)));
        assert_eq!(parse_size("bogus"), None);
    }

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
    fn fs_type_root() {
        assert!(fs_type(Path::new("/")).is_some());
        assert!(fs_type(Path::new("/definitely/not/mounted")).is_some());
    }

    #[test]
    fn user_ids_lookup() {
        assert_eq!(user_ids("root"), Some((0, 0)));
        assert_eq!(user_ids("definitely_not_a_user_xyz"), None);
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

    // ---- FsIdentity: pure parsers ---------------------------------------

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
    fn label_from_options_found_and_absent() {
        assert_eq!(label_from_options("rw,label=data,seclabel"), Some("data".into()));
        assert_eq!(label_from_options("rw,relatime,seclabel"), None);
    }

    #[test]
    fn btrfs_members_from_show_two_devices() {
        let out = "Label: 'Data'  uuid: 4e9169ee-0de2-4cb8-bab9-a1b109ea26cc\n\
                   \tTotal devices 2 FS bytes used 106.98GiB\n\
                   \tdevid    1 size 0 used 0 path /dev/nvme0n1 MISSING\n\
                   \tdevid    2 size 0 used 0 path /dev/nvme2n1 MISSING\n";
        assert_eq!(btrfs_members_from_show(out), vec!["/dev/nvme0n1", "/dev/nvme2n1"]);
    }

    #[test]
    fn btrfs_members_from_show_single_device() {
        let out = "Label: ''  uuid: c9128c9a-51e9-42fd-aaaa-7874cff6d0f3\n\
                   \tTotal devices 1\n\
                   \tdevid    1 size 931G used 215G path /dev/nvme1n1p3\n";
        assert_eq!(btrfs_members_from_show(out), vec!["/dev/nvme1n1p3"]);
    }

    #[test]
    fn btrfs_raid_from_df_raid0() {
        let out = "Data, RAID0: total=112.00GiB, used=106.79GiB\n\
                   System, RAID1: total=32.00MiB, used=16.00KiB\n\
                   Metadata, RAID1: total=1.00GiB, used=192.95MiB\n";
        let (data, meta) = btrfs_raid_from_df(out);
        assert_eq!(data, Some("raid0".into()));
        assert_eq!(meta, Some("raid1".into()));
    }

    #[test]
    fn btrfs_raid_from_df_single_dup() {
        let out = "Data, single: total=215.00GiB, used=208.43GiB\n\
                   System, DUP: total=32.00MiB, used=48.00KiB\n\
                   Metadata, DUP: total=2.00GiB, used=1.48GiB\n";
        let (data, meta) = btrfs_raid_from_df(out);
        assert_eq!(data, Some("single".into()));
        assert_eq!(meta, Some("dup".into()));
    }

    #[test]
    fn btrfs_label_from_show_quoted_and_empty() {
        assert_eq!(btrfs_label_from_show("Label: 'Data'  uuid: x\n"), Some("Data".into()));
        assert_eq!(btrfs_label_from_show("Label: ''  uuid: x\n"), Some("".into()));
        assert_eq!(btrfs_label_from_show("uuid: x\n"), None);
    }

    // ---- FsIdentity: live host (this box: btrfs /, ext4 /boot, RAID0 /mnt/data) ----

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

    #[test]
    fn fs_uuid_shape_recognises_uuids() {
        assert!(is_fs_uuid_shape("c9128c9a-51e9-42fd-aaaa-7874cff6d0f3"));
        assert!(is_fs_uuid_shape("1A2B-3C4D")); // vfat serial
        assert!(is_fs_uuid_shape("1234-abcd"));
        assert!(!is_fs_uuid_shape(""));
        assert!(!is_fs_uuid_shape("/dev/sda1"));
        assert!(!is_fs_uuid_shape("/mnt/backup"));
        assert!(!is_fs_uuid_shape("BACKUP"));
        assert!(!is_fs_uuid_shape("zzzz-1234")); // not hex
        assert!(!is_fs_uuid_shape("c9128c9a-51e9-42fd-aaaa")); // 4 groups, wrong
    }

    #[test]
    fn fs_uuid_for_passes_through_a_uuid() {
        // A well-formed UUID is returned untouched (no device probing).
        let u = "c9128c9a-51e9-42fd-aaaa-7874cff6d0f3";
        assert_eq!(fs_uuid_for(u).as_deref(), Some(u));
        assert_eq!(fs_uuid_for("  1A2B-3C4D  ").as_deref(), Some("1A2B-3C4D"));
    }

    #[test]
    fn fs_uuid_for_rejects_garbage() {
        assert_eq!(fs_uuid_for(""), None);
        assert_eq!(fs_uuid_for("not-a-uuid-and-not-a-path"), None);
        assert_eq!(fs_uuid_for("/definitely/not/a/device"), None);
    }

    #[test]
    fn by_uuid_map_is_readable_and_wellformed() {
        // /dev/disk/by-uuid exists on any udev system; every entry must map a
        // canonical /dev path to a non-empty UUID string.
        let m = by_uuid_map();
        for (dev, uuid) in &m {
            assert!(dev.starts_with("/dev/"), "key must be a /dev path, got {dev}");
            assert!(!uuid.is_empty(), "{dev} mapped to empty UUID");
        }
    }

    // --- block-device enumeration for the destination picker (TODO #5b) ----

    /// Build a synthetic /sys/block tree: each (disk, [(part, size_sectors)])
    /// becomes a disk dir with `size`, optional `device/model`, `removable`,
    /// and partition subdirs each carrying a `dev` marker file. Also drops a
    /// non-partition `queue/` dir and a `holders/` dir on the first disk.
    /// `tag` keeps concurrent tests from sharing one directory.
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
    fn block_devices_from_partitions_ordered_numerically() {
        // sda10 must sort after sda2 (numeric, not lexicographic).
        let root = synth_sysblock("order", &[("sda", &[("sda10", 1), ("sda2", 1), ("sda1", 1)])]);
        let devs = block_devices_from(&root, &Default::default(), &Default::default(), &Default::default());
        let parts: Vec<&str> = devs.iter().filter(|d| !d.is_disk).map(|d| d.name.as_str()).collect();
        assert_eq!(parts, vec!["sda1", "sda2", "sda10"]);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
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
