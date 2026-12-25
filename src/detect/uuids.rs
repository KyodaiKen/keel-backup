//! Root-free UUID/label maps from udev's /dev/disk symlinks — no blkid,
//! world-readable, stable identifiers for destinations and sources.

use std::path::Path;

use super::fs::device_of;

/// Extract `label=…` from a findmnt OPTIONS string, if present.
pub(crate) fn label_from_options(options: &str) -> Option<String> {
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
/// --dest` to stamp a stable `kind: uuid` destination candidate (#5).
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

// --- block-device candidates for the TUI destination picker (#5b) ---

/// Root-free map of filesystem labels from udev's `/dev/disk/by-label`
/// symlinks (canonical device path → label). World-readable, no blkid.
#[cfg(feature = "tui")]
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
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_from_options_found_and_absent() {
        assert_eq!(label_from_options("rw,label=data,seclabel"), Some("data".into()));
        assert_eq!(label_from_options("rw,relatime,seclabel"), None);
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
}
