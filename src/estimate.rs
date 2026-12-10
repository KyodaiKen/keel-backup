//! Preflight size estimation for backup sources — gives the progress bar a
//! finite total before any bytes move.
//!
//! The estimate is a *best-effort* apparent-size walk, not an exact figure:
//! unreadable entries are skipped (like `find` as non-root) and the bar clamps
//! at 100% if the stream overshoots. It stays on the source's own filesystem
//! (st_dev comparison — same semantics as `du -sbx` / `find -xdev`), so nested
//! btrfs subvolumes and other mounts are NOT swept in; those are sent as their
//! own streams and estimated separately.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Apparent size (bytes) of the tree at `root`, staying on `root`'s filesystem.
///
/// Regular files contribute their `st_size`; directories are recursed into only
/// when they live on the same device as `root` (a different `st_dev` means a
/// nested subvolume / separate mount, which is excluded). Symlinks, sockets and
/// other non-regular entries are skipped and never followed. If `root` is
/// itself a regular file, its size is returned. Returns 0 when `root` cannot be
/// stat-ed.
pub fn estimate_tree_bytes(root: &Path) -> u64 {
    let Ok(root_meta) = fs::metadata(root) else {
        return 0;
    };
    // `fs::metadata` follows symlinks; a file root is sized directly.
    if root_meta.is_file() {
        return root_meta.len();
    }
    let root_dev = root_meta.dev();
    walk(root, root_dev)
}

/// Recursively sum regular-file sizes under `path`, descending only into
/// directories that share `root_dev` (the xdev boundary).
fn walk(path: &Path, root_dev: u64) -> u64 {
    let mut total = 0u64;
    let Ok(rd) = fs::read_dir(path) else {
        return 0; // unreadable dir → best effort, skip
    };
    for entry in rd.flatten() {
        // DirEntry::metadata is lstat-based: it does NOT follow symlinks.
        let Ok(meta) = entry.metadata() else { continue };
        let ft = meta.file_type();
        if ft.is_dir() {
            if meta.dev() == root_dev {
                total += walk(&entry.path(), root_dev);
            }
            // different device → nested subvolume / other mount: excluded (xdev)
        } else if ft.is_file() {
            total += meta.len();
        }
        // symlinks / sockets / fifos / devices: skipped
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Make a unique temp dir for a test; caller removes it.
    fn tmpdir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("keel-estimate-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn write_file(p: &Path, bytes: usize) {
        fs::write(p, vec![7u8; bytes]).unwrap();
    }

    #[test]
    fn sums_regular_file_sizes() {
        let base = tmpdir("files");
        write_file(&base.join("a"), 1000);
        write_file(&base.join("b"), 250);
        assert_eq!(estimate_tree_bytes(&base), 1250);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn recurses_into_nested_dirs() {
        let base = tmpdir("nest");
        write_file(&base.join("top"), 10);
        fs::create_dir_all(base.join("sub/deep")).unwrap();
        write_file(&base.join("sub/mid"), 20);
        write_file(&base.join("sub/deep/leaf"), 30);
        assert_eq!(estimate_tree_bytes(&base), 60);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn empty_tree_is_zero() {
        let base = tmpdir("empty");
        fs::create_dir_all(base.join("emptydir")).unwrap();
        assert_eq!(estimate_tree_bytes(&base), 0);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn file_root_returns_its_size() {
        let base = tmpdir("fileroot");
        let f = base.join("only.bin");
        write_file(&f, 4242);
        assert_eq!(estimate_tree_bytes(&f), 4242);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_root_is_zero() {
        let base = tmpdir("missing");
        assert_eq!(estimate_tree_bytes(&base.join("nope")), 0);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn symlinks_are_not_followed_or_counted() {
        let base = tmpdir("symlink");
        write_file(&base.join("real"), 500);
        // symlink pointing at the real file (and at a dir) — must be skipped
        std::os::unix::fs::symlink(base.join("real"), base.join("link_file")).unwrap();
        std::os::unix::fs::symlink(&base, base.join("link_dir")).unwrap();
        // only the real file counts; the link's own st_size is not added
        assert_eq!(estimate_tree_bytes(&base), 500);
        let _ = fs::remove_dir_all(&base);
    }
}
