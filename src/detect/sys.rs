//! Small OS helpers: mounts, users, host basics, size parsing.

use std::path::Path;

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

/// True when running inside a container: podman/docker drop this marker file.
/// Live host-topology tests use it to skip gracefully in containers, where
/// findmnt/mountinfo show the container's overlay instead of the host's real
/// filesystems (the tests assert the host's btrfs/ext4/RAID layout).
pub fn running_in_container() -> bool {
    std::path::Path::new("/run/.containerenv").exists()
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
    fn fs_type_root() {
        assert!(fs_type(Path::new("/")).is_some());
        assert!(fs_type(Path::new("/definitely/not/mounted")).is_some());
    }

    #[test]
    fn user_ids_lookup() {
        assert_eq!(user_ids("root"), Some((0, 0)));
        assert_eq!(user_ids("definitely_not_a_user_xyz"), None);
    }
}
