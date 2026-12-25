//! Swap awareness — root-free detection of what is (or claims to be) swap,
//! so neither `suggest` nor the run engine offers or snapshots it.
//!
//! Background (bedroom-PC, #8b): `/swap` was a real btrfs subvolume
//! holding an active swapfile. Snapshotting it failed with EBUSY
//! ("Text file busy") and killed the whole run. btrfs refuses CoW snapshots
//! of subvolumes whose own tree holds an active swapfile — there is no flag
//! to work around that; the subvolume must be skipped (or `swapoff` first).
//!
//! Three signal sources, all root-free:
//! - [`active`] — `/proc/swaps`: the authoritative list of *currently*
//!   active swap sources (files and devices). `swapon --output=NAME,TYPE`
//!   reads the same kernel state, so `/proc/swaps` is used directly (no
//!   subprocess, no failure mode).
//! - [`fstab_declared`] — `/etc/fstab` entries with fstype `swap`: declared
//!   but maybe inactive; for the suggest-side filter (#4).
//! - [`conventional`] — root-level `swap*` paths: a heuristic for the
//!   suggest side (swap partitions/files that are neither active nor in
//!   fstab). Never used to justify skipping a run-side capture on its own.

use std::path::Path;

/// Parse `/proc/swaps` content: `Filename Type Size Used Priority` per line,
/// header skipped. The filename is everything before the last four fields
/// (robust against paths that contain spaces). Returns paths/devices as
/// written by the kernel (absolute for files, `/dev/…` for devices).
pub(crate) fn active_from(proc_swaps: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(proc_swaps) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("Filename") || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        // Filename Type Size Used Priority → at least 5 fields; the name is
        // everything except the last four.
        if f.len() >= 5 {
            out.push(f[..f.len() - 4].join(" "));
        }
    }
    out
}

/// Currently active swap sources (files + devices), from `/proc/swaps`.
/// Unreadable/missing → empty (best effort, never fatal).
pub fn active() -> Vec<String> {
    active_from(Path::new("/proc/swaps"))
}

/// fstab entries declaring fstype `swap` — the device spec as written
/// (`/dev/…`, `UUID=…`, `LABEL=…`). Inactive entries are included on
/// purpose: the suggest side must not offer them either. Unreadable → empty.
pub(crate) fn fstab_declared() -> Vec<String> {
    fstab_declared_from(Path::new("/etc/fstab"))
}

/// fstab parsing split out for tests.
pub(crate) fn fstab_declared_from(fstab: &Path) -> Vec<String> {
    let Ok(content) = std::fs::read_to_string(fstab) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        // <spec> <mountpoint> <fstype> <opts> …
        if f.len() >= 3 && f[2] == "swap" {
            out.push(f[0].to_string());
        }
    }
    out
}

/// Heuristic: conventional swap paths at the filesystem root — any entry
/// named `swap*` (files and directories: `/swap`, `/swapfile`, `/swap.img`).
/// Used only by the suggest side (#4), never to skip a run capture.
pub(crate) fn conventional() -> Vec<String> {
    let Ok(rd) = std::fs::read_dir("/") else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("swap").then(|| format!("/{}", name))
        })
        .collect();
    out.sort();
    out
}

/// Normalize for comparison: strip trailing slashes (except a bare "/").
fn norm(p: &str) -> String {
    let t = p.trim_end_matches('/');
    if t.is_empty() { "/".to_string() } else { t.to_string() }
}

/// True when `path` is an active swap source or contains one — i.e. the
/// subvolume's own tree holds an active swapfile and a CoW snapshot of it
/// would fail with EBUSY.
///
/// Conservative by design: a swapfile living in a *deeper child subvolume*
/// under `path` also matches (string-prefix), which would skip `path` even
/// though its own tree might be snapshottable. That direction is safe (a
/// skipped backup with a loud note, never a corrupted one); the precise
/// per-subvolume refinement rides along with #13.
///
/// Device entries (`/dev/…`) are block devices, not paths inside a
/// subvolume tree — they never block a snapshot (partition swap is simply
/// not applicable here).
///
/// `path == "/"` matches any file swap (the root's own tree spans the whole
/// filesystem). The run code never passes the root here — the os root is
/// required, and if it holds an active swapfile the snapshot fails with a
/// real error the user must resolve (`swapoff`) — but the semantics are
/// defined for completeness.
pub(crate) fn blocks_snapshot(path: &str, active: &[String]) -> bool {
    active
        .iter()
        .filter(|s| !s.starts_with("/dev/"))
        .any(|s| under_swap(path, std::slice::from_ref(s)))
}

/// True when any of `swap_paths` is `path` itself or lives inside it
/// (strict tree containment; no root/device special cases beyond "/" being
/// the ancestor of everything). Shared by the run-side skip
/// ([`blocks_snapshot`]) and the suggest-side filter ([`split_swap`]).
pub(crate) fn under_swap(path: &str, swap_paths: &[String]) -> bool {
    let p = norm(path);
    swap_paths.iter().any(|s| {
        let s = norm(s);
        if p == "/" {
            s.starts_with('/')
        } else {
            s == p || s.starts_with(&format!("{p}/"))
        }
    })
}

/// Split candidate source paths into (kept, excluded-by-swap). Used by
/// `suggest` so swap partitions/files/dirs are never offered (#4).
pub(crate) fn split_swap(subs: &[String], swap_paths: &[String]) -> (Vec<String>, Vec<String>) {
    let mut kept = Vec::new();
    let mut excluded = Vec::new();
    for s in subs {
        if under_swap(s, swap_paths) {
            excluded.push(s.clone());
        } else {
            kept.push(s.clone());
        }
    }
    (kept, excluded)
}

/// Every swap path known to this host, for the suggest side: active swap
/// files (`/proc/swaps`) + conventional root-level `swap*` paths + fstab
/// swap entries whose spec is a plain path. `UUID=`/`LABEL=`/device specs
/// can't be matched against paths without device resolution — they land
/// with the destination device picker (#5).
pub(crate) fn all_known() -> Vec<String> {
    let mut v = active();
    v.extend(conventional());
    for spec in fstab_declared() {
        if spec.starts_with('/') {
            v.push(spec);
        }
    }
    v.sort();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp_with(content: &str, name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("keel-swap-test-{name}"));
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        p
    }

    #[test]
    fn parses_proc_swaps() {
        let p = tmp_with(
            "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n\
             /swap/swapfile\t\t\t\tfile\t\t8.0G\t0B\t-2\n\
             /dev/dm-0\t\t\t\tpartition\t16.0G\t0B\t-1\n",
            "proc",
        );
        let got = active_from(&p);
        assert_eq!(got, vec!["/swap/swapfile", "/dev/dm-0"]);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn parses_proc_swaps_path_with_spaces() {
        // Filename = everything before the last four fields.
        let p = tmp_with(
            "Filename Type Size Used Priority\n/my swap dir/s f 1.0G 0B -2\n",
            "spaces",
        );
        let got = active_from(&p);
        assert_eq!(got, vec!["/my swap dir/s"]);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn unreadable_proc_swaps_is_empty() {
        assert!(active_from(Path::new("/nonexistent/proc/swaps")).is_empty());
    }

    #[test]
    fn fstab_swap_entries() {
        let p = tmp_with(
            "# comment\n\n\
             UUID=abc  /  btrfs  defaults  0 0\n\
             UUID=swapuuid  none  swap  sw  0 0\n\
             /dev/nvme0n1p3  none  swap  0 0\n\
             LABEL=data  /mnt/data  btrfs  defaults  0 0\n",
            "fstab",
        );
        let got = fstab_declared_from(&p);
        assert_eq!(got, vec!["UUID=swapuuid", "/dev/nvme0n1p3"]);
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn split_swap_separates_kept_and_excluded() {
        let subs = names2(&["/home", "/swap", "/mnt/data", "/swapfile"]);
        let paths = vec!["/swap/swapfile".to_string(), "/swapfile".to_string()];
        let (kept, excluded) = split_swap(&subs, &paths);
        assert_eq!(kept, names2(&["/home", "/mnt/data"]));
        assert_eq!(excluded, names2(&["/swap", "/swapfile"]));
    }

    fn names2(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn blocks_snapshot_matches_tree_and_self() {
        let active = vec!["/swap/swapfile".to_string(), "/dev/dm-0".to_string()];
        // The subvolume holding the swapfile → blocked.
        assert!(blocks_snapshot("/swap", &active));
        // A deeper child subvolume holding its own swapfile → blocked too.
        let active2 = vec!["/data/sub/swapfile".to_string()];
        assert!(blocks_snapshot("/data/sub", &active2));
        // …and conservatively its parent as well (string-prefix match; the
        // precise per-subvolume refinement rides with #13).
        assert!(blocks_snapshot("/data", &active2));
        // A sibling subtree does NOT contain the swapfile → not blocked.
        assert!(!blocks_snapshot("/swap/sub", &active));
        // Trailing slash on either side is fine.
        assert!(blocks_snapshot("/swap/", &active));
        // Unrelated trees are not blocked.
        assert!(!blocks_snapshot("/swapfile", &active));
        assert!(!blocks_snapshot("/home", &active));
        // "/" is the ancestor of everything → contains the swapfile → blocked.
        assert!(blocks_snapshot("/", &active));
        // Device-only swap never matches subvolume paths.
        assert!(!blocks_snapshot("/dev", &["/dev/dm-0".to_string()]));
    }
}