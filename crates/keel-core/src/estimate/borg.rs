//! Borg archive size estimate — the borg engine's progress-bar total (P9-B).

// ---- borg archive estimate (P9-B) ----------------------------------------
//
// borg `create` streams original_size per batch (`--log-json --progress`,
// commit 2c51c5c), but the bar still needs a DENOMINATOR: the bytes borg
// will PROCESS. borg's semantics differ from `du -sb` / the squashfs
// estimate: borg PRUNES its exclude patterns (a matching directory's whole
// subtree is never walked), counts apparent sizes. borg runs on the
// SNAPSHOT (mounts under the tree are empty dirs there), so the walk also
// prunes the live mount points via the `skip` set. keel normalizes excludes
// to the portable `**/name` form, which
// borg matches against the FULL path as given on the command line (fnmatch,
// `*` crosses `/`) — a bare relative name matches NOTHING (pinned empirically
// 2026-12-14, see borg.rs). keel passes the ABSOLUTE snapshot path, so this
// walk matches patterns against the absolute path form only (the
// member-relative form never applies to real borg), prunes at matching
// directories exactly like the tar walk, and treats `re:` regex patterns as
// unmatchable (no cheap match — they count conservatively; the bar clamps on
// drift anyway).

/// Size (bytes) borg `create` would process from `root` under the profile's
/// borg exclude patterns — the finite total for the borg engine's progress
/// bar (P9-B). Apparent sizes, hardlinked names counted once per inode
/// (du semantics — borg stores hardlink items referencing the first inode).
/// `skip` = absolute paths pruned whole (the live mount points under the
/// tree: the engines' snapshot shows them as empty dirs). Directories on a
/// different st_dev (nested btrfs subvolumes, other mounts) are never
/// descended into — same snapshot-equivalence rule as the tar walk.
pub(crate) fn estimate_borg_bytes(root: &Path, excludes: &[String], skip: &[PathBuf]) -> u64 {
    let Ok(root_meta) = fs::metadata(root) else {
        return 0;
    };
    // `fs::metadata` follows symlinks; a file root is sized directly.
    if root_meta.is_file() {
        return count_file(&root_meta, SizeBasis::Apparent);
    }
    let skip_set: HashSet<&Path> = skip.iter().map(|p| p.as_path()).collect();
    let root_dev = root_meta.dev();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut bytes = 0u64;
    if dbg_sizing() {
        eprintln!("[keel-walk] borg START root={} skip={}", root.display(), skip.len());
    }
    borg_walk(root, root, root_dev, excludes, &skip_set, &mut bytes, &mut seen, "");
    if dbg_sizing() {
        eprintln!("[keel-walk] borg DONE root={} visited={} bytes={}", root.display(), VISITED.with(|c| c.get()), bytes);
        let mut tops: Vec<(String, u64)> =
            PER_TOP.with(|m| m.borrow().iter().map(|(k, v)| (k.clone(), *v)).collect());
        tops.sort_by(|a, b| b.1.cmp(&a.1));
        for (k, v) in &tops {
            eprintln!("[keel-walk]   TOP {k}: {v}");
        }
    }
    bytes
}

/// KEEL_DEBUG_SIZING gate for the walk tracing (stderr only; unset = zero
/// cost beyond one cached env lookup per process).
fn dbg_sizing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("KEEL_DEBUG_SIZING").is_some())
}

thread_local! {
    static VISITED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static PER_TOP: std::cell::RefCell<std::collections::HashMap<String, u64>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Accumulate apparent bytes under `path`. `prefix` is the member path of
/// `path` relative to the archive root (empty at the root) — the exclude
/// check needs the full member path, and `root.join(member)` reconstructs
/// the absolute form borg's fnmatch sees (keel passes absolute snapshot
/// paths). Excluded entries are skipped whole: a matching DIRECTORY prunes
/// its subtree — exactly like borg.
fn borg_walk(
    root: &Path,
    path: &Path,
    root_dev: u64,
    excludes: &[String],
    skip: &HashSet<&Path>,
    bytes: &mut u64,
    seen: &mut HashSet<(u64, u64)>,
    prefix: &str,
) {
    let Ok(rd) = fs::read_dir(path) else {
        return; // unreadable dir → best effort, skip
    };
    for entry in rd.flatten() {
        let p = entry.path();
        // Skip set (live mount points under the tree): pruned whole —
        // the engines' snapshot shows them as empty dirs.
        if skip.contains(p.as_path()) {
            continue;
        }
        if dbg_sizing() {
            VISITED.with(|c| c.set(c.get() + 1));
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let member = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let abs = root.join(&member).to_string_lossy().into_owned();
        if borg_excluded(excludes, &abs) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue }; // lstat-based
        let ft = meta.file_type();
        if ft.is_dir() {
            // xdev boundary — same rule as tar_walk/walk: a different
            // st_dev is a nested subvolume or other mount; the snapshot
            // shows it as an empty dir, so borg never sees its contents.
            if meta.dev() == root_dev {
                borg_walk(root, &p, root_dev, excludes, skip, bytes, seen, &member);
            }
        } else if ft.is_file() {
            // Hardlinks: count each inode once — du semantics.
            if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
                continue;
            }
            let sz = count_file(&meta, SizeBasis::Apparent);
            if dbg_sizing() && sz >= 100_000_000 {
                eprintln!("[keel-walk]   BIG {sz} {abs}");
            }
            if dbg_sizing() {
                let top = member.split('/').next().unwrap_or("?").to_string();
                PER_TOP.with(|m| *m.borrow_mut().entry(top).or_default() += sz);
            }
            *bytes += sz;
        }
        // symlinks / sockets / fifos / devices: borg archives symlinks as
        // tiny items — best-effort skip, like every other estimate walk.
    }
}

/// borg exclude matching for the estimate: a pattern excludes an entry when
/// its glob matches the ABSOLUTE path — borg matches patterns against the
/// full path as given on the command line (keel passes the absolute
/// snapshot path), so the member-relative form never applies. `re:` regex
/// patterns are never matched here (counted conservatively). NOTE the
/// deliberate asymmetry vs tar: a BARE name (`blobs`) excludes NOTHING —
/// borg matches full paths, and a bare pattern matches none (the `**/name`
/// ladder is the portable form; glob_match's `*` crosses `/`, so
/// `**/name` hits any depth of the absolute path).
fn borg_excluded(excludes: &[String], abs: &str) -> bool {
    excludes.iter().any(|p| {
        if p.starts_with("re:") {
            return false;
        }
        glob_match(p, abs)
    })
}

use super::{count_file, glob_match, SizeBasis};
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::{tmpdir, write_file};
    use std::fs;

    // ---- borg estimate (P9-B) ---------------------------------------------

    #[test]
    fn borg_estimate_sums_and_prunes_like_borg() {
        let base = tmpdir("borgest");
        write_file(&base.join("keep"), 100);
        write_file(&base.join("x.log"), 700);
        // `**/blobs` at every depth + top level; `*.log` at any depth.
        for d in ["a/blobs", "a/b/c/blobs", "blobs"] {
            fs::create_dir_all(base.join(d)).unwrap();
            write_file(&base.join(format!("{d}/f")), 5000);
        }
        fs::create_dir_all(base.join("sub")).unwrap();
        write_file(&base.join("sub/y.log"), 800);
        let ex: Vec<String> = ["**/blobs", "*.log"].iter().map(|s| s.to_string()).collect();
        // only `keep` (100) survives: blobs pruned at all depths (top-level
        // via the absolute-path form), logs pruned.
        assert_eq!(estimate_borg_bytes(&base, &ex, &[]), 100);
        // without excludes: keep + x.log + 3 blobs/f + sub/y.log
        assert_eq!(estimate_borg_bytes(&base, &[], &[]), 100 + 700 + 3 * 5000 + 800);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn borg_estimate_bare_name_excludes_nothing_and_hardlinks_once() {
        let base = tmpdir("borgest2");
        write_file(&base.join("real"), 1000);
        std::fs::hard_link(base.join("real"), base.join("link")).unwrap();
        fs::create_dir_all(base.join("blobs")).unwrap();
        write_file(&base.join("blobs/x"), 999);
        // bare `blobs` matches NOTHING in borg (full-path semantics) —
        // unlike tar's basename rule.
        let ex = vec!["blobs".to_string()];
        assert_eq!(estimate_borg_bytes(&base, &ex, &[]), 1000 + 999);
        // hardlinked inode counted once
        let _ = fs::remove_dir_all(&base.join("blobs"));
        assert_eq!(estimate_borg_bytes(&base, &[], &[]), 1000);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn borg_estimate_regex_patterns_are_not_matched() {
        let base = tmpdir("borgest3");
        write_file(&base.join("a"), 10);
        write_file(&base.join("b"), 20);
        // re: patterns count conservatively (no cheap match) — the bar
        // clamps on drift.
        let ex = vec!["re:^/.*/a$".to_string()];
        assert_eq!(estimate_borg_bytes(&base, &ex, &[]), 30);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn borg_estimate_skip_set_prunes_subtree() {
        // Same snapshot-equivalence rule for the borg walk (P9-B).
        let base = tmpdir("borgskip");
        fs::create_dir_all(base.join("mnt")).unwrap();
        write_file(&base.join("mnt/huge"), 5000);
        write_file(&base.join("keep"), 1000);
        let with_skip = estimate_borg_bytes(&base, &[], &[base.join("mnt")]);
        assert_eq!(with_skip, 1000);
        let alone = tmpdir("borgskip2");
        write_file(&alone.join("keep"), 1000);
        assert_eq!(with_skip, estimate_borg_bytes(&alone, &[], &[]));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&alone);
    }
}
