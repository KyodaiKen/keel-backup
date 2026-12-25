//! Preflight size estimation for backup sources — gives the progress bar a
//! finite total before any bytes move.
//!
//! The estimate is a *best-effort* walk, not an exact figure: unreadable
//! entries are skipped (like `find` as non-root) and the bar clamps at 100%
//! if the stream overshoots.
//!
//! What must NOT be swept in (each is streamed as its own artifact and
//! counted separately by the caller):
//!   - nested btrfs subvolumes — exclusion is DETERMINISTIC via an explicit
//!     path set ([`EstimateOpts::exclude`]). The old st_dev-only check was
//!     kernel behaviour, not a guarantee: current kernels give each subvolume
//!     its own st_dev (major 0, subvolume id as minor), but bedroom-PC's
//!     rootfs estimate still swept nested subvolumes in and the bar stalled
//!     at a fraction of the real total (2026-12-13, keel #10). st_dev stays
//!     as a second line of defence for unmounted subvolumes.
//!   - other sources' trees — also via the explicit exclude set (one count
//!     per tree, consistent with #12 coverage).
//!   - live mounts (tmpfs, network fs, nested subvol mounts) —
//!     [`mount_points_under`] parses /proc/self/mountinfo (root-free).
//!
//! Counting basis ([`SizeBasis`]): apparent size matches what tar/zstd reads
//! from a tree; the on-disk basis (`min(st_size, blocks*512)`, hardlinks
//! deduped per inode) matches what `btrfs send` streams — extents, not
//! logical size — so sparse files and fs-level compression stop inflating
//! the denominator.
//!
//! SNAPSHOT EQUIVALENCE (field-test Bug 20a7115:2): the engines image the
//! CoW SNAPSHOT (`Capture::Tree::read_from`), in which every mount point
//! under the tree is an EMPTY directory — /proc, /sys, /dev, /run, the
//! destination mount, bind mounts. Every estimate walk therefore skips
//! the live mount points ([`mount_points_under`] → the `skip`/`exclude`
//! sets) and stops at the device boundary (`xdev`), or the denominator
//! carries bytes no stream will ever move: the old live-tree walk swept
//! /proc/kcore's 128 TiB st_size into `/`'s totals, pinning every bar
//! at ~0% with ETAs in the hundreds of hours.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// What to count per regular file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SizeBasis {
    /// Logical size (`st_size`) — what `tar` reads from the tree, holes
    /// and all.
    #[default]
    Apparent,
    /// `min(st_size, allocated blocks × 512)` — holes and fs-level
    /// compression contribute their on-disk footprint, which is what
    /// `btrfs send` streams.
    OnDisk,
}

/// Options for [`estimate_tree_bytes_with`].
#[derive(Debug, Clone, Copy)]
pub struct EstimateOpts<'a> {
    /// Directories to skip entirely — not counted, not descended into:
    /// nested btrfs subvolumes that get their own stream, other sources'
    /// trees, live mount points under the root. Exact absolute paths.
    pub exclude: &'a [PathBuf],
    /// Per-file counting basis (see [`SizeBasis`]).
    pub basis: SizeBasis,
    /// Stop at filesystem boundaries (only descend into directories that
    /// share the root's `st_dev`). Every engine images the CoW SNAPSHOT,
    /// where mounts under the tree are empty dirs — so all estimates walk
    /// xdev-style and pair this with [`mount_points_under`] in `exclude`
    /// (bind mounts share the root's st_dev; only the explicit set catches
    /// them). `false` remains the escape hatch for the degraded
    /// snapshot-failed fallback (engines read the live tree then).
    pub xdev: bool,
}

impl Default for EstimateOpts<'_> {
    fn default() -> Self {
        Self { exclude: &[], basis: SizeBasis::default(), xdev: true }
    }
}

/// Apparent size (bytes) of the tree at `root`, staying on `root`'s
/// filesystem. Convenience wrapper for [`estimate_tree_bytes_with`] with
/// default options (apparent basis, no exclusions).
#[cfg(test)]
pub fn estimate_tree_bytes(root: &Path) -> u64 {
    estimate_tree_bytes_with(root, &EstimateOpts::default())
}

/// Size (bytes) of the tree at `root` under [`EstimateOpts`].
///
/// Regular files contribute per [`SizeBasis`]; hardlinked files count once
/// per inode (du semantics). Directories are recursed into only when they
/// live on the same device as `root` AND are not in `exclude`. Symlinks,
/// sockets and other non-regular entries are skipped and never followed.
/// If `root` is itself a regular file, its size is returned. Returns 0 when
/// `root` cannot be stat-ed.
pub fn estimate_tree_bytes_with(root: &Path, opts: &EstimateOpts<'_>) -> u64 {
    let Ok(root_meta) = fs::metadata(root) else {
        return 0;
    };
    // `fs::metadata` follows symlinks; a file root is sized directly.
    if root_meta.is_file() {
        return count_file(&root_meta, opts.basis);
    }
    let root_dev = root_meta.dev();
    let excl: HashSet<&Path> = opts.exclude.iter().map(|p| p.as_path()).collect();
    // Hardlink dedup: (dev, ino) of every nlink>1 file already counted.
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    walk(root, root_dev, opts, &excl, &mut seen)
}

fn count_file(meta: &fs::Metadata, basis: SizeBasis) -> u64 {
    let apparent = meta.len();
    match basis {
        SizeBasis::Apparent => apparent,
        // Normal files have blocks*512 >= st_size (block rounding), so the
        // min only ever bites on holes / fs-level compression.
        SizeBasis::OnDisk => apparent.min(meta.blocks().saturating_mul(512)),
    }
}

/// Recursively sum file sizes under `path`, descending only into
/// directories that share `root_dev` (the xdev boundary) and are not in
/// `excl` (the deterministic boundary).
fn walk(
    path: &Path,
    root_dev: u64,
    opts: &EstimateOpts<'_>,
    excl: &HashSet<&Path>,
    seen: &mut HashSet<(u64, u64)>,
) -> u64 {
    let mut total = 0u64;
    let Ok(rd) = fs::read_dir(path) else {
        return 0; // unreadable dir → best effort, skip
    };
    for entry in rd.flatten() {
        // Excluded subtree (nested subvolume / other source / mount):
        // skipped whole — its stream owns those bytes. Checked before
        // stat, so we never descend into it.
        if excl.contains(entry.path().as_path()) {
            continue;
        }
        // DirEntry::metadata is lstat-based: it does NOT follow symlinks.
        let Ok(meta) = entry.metadata() else { continue };
        let ft = meta.file_type();
        if ft.is_dir() {
            if !opts.xdev || meta.dev() == root_dev {
                total += walk(&entry.path(), root_dev, opts, excl, seen);
            }
            // different device + xdev → nested subvolume / other mount:
            // excluded (the engines' snapshot shows it as an empty dir).
            // xdev=false crosses freely — degraded snapshot-fallback only.
        } else if ft.is_file() {
            // Hardlinks: count each inode once — a tree of N links to one
            // file stores (and streams) the data once.
            if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
                continue;
            }
            total += count_file(&meta, opts.basis);
        }
        // symlinks / sockets / fifos / devices: skipped
    }
    total
}

/// Live mount points strictly under `root`, parsed from
/// `/proc/self/mountinfo` (root-free; catches every mount regardless of
/// how the kernel numbers devices — the exclude set for [`estimate_tree_bytes_with`]).
pub fn mount_points_under(root: &Path) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    mount_points_from_mountinfo(&text, root)
}

/// Pure: mount points from mountinfo `text` that are strict descendants of
/// `root`. Field 5 of each line is the mount point (space-separated, with
/// `\040`-style escapes for space/tab/newline/backslash).
pub fn mount_points_from_mountinfo(text: &str, root: &Path) -> Vec<PathBuf> {
    text.lines()
        .filter_map(|line| {
            let mut f = line.split(' ');
            f.next()?; // mount id
            f.next()?; // parent id
            f.next()?; // major:minor
            f.next()?; // root of the mount within its fs
            let mp = f.next()?; // mount point
            let mp = unescape_mount_point(mp);
            let p = PathBuf::from(&mp);
            if p != root && p.starts_with(root) {
                Some(p)
            } else {
                None
            }
        })
        .collect()
}

/// mountinfo escapes: space → `\040`, tab → `\011`, newline → `\012`,
/// backslash → `\134`.
fn unescape_mount_point(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

mod tar;
mod borg;

/// fnmatch-style glob: `*` matches any run of characters INCLUDING `/`,
/// `?` any single character; everything else literal. Two-pointer with
/// backtracking on `*` (linear-ish, no recursion). No `[...]` classes —
/// keel profiles use simple globs, and the bar clamps on drift anyway.
pub fn glob_match(pat: &str, text: &str) -> bool {
    let p = pat.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    // Backtrack point: pattern index after the last `*`, text index it ate.
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            // last `*` ate one more character — retry from just after it
            star_t += 1;
            ti = star_t;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    // any trailing pattern chars must be `*`
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

// Named re-exports: the pre-split crate::estimate::X paths keep
// working for plan/run.rs + engine/squashfs.rs.
pub use tar::estimate_tar_bytes;
pub use borg::estimate_borg_bytes;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Make a unique temp dir for a test; caller removes it.
    pub(crate) fn tmpdir(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("keel-estimate-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    pub(crate) fn write_file(p: &Path, bytes: usize) {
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

    #[test]
    fn hardlinks_count_once_per_inode() {
        let base = tmpdir("hardlink");
        write_file(&base.join("real"), 1000);
        std::fs::hard_link(base.join("real"), base.join("link1")).unwrap();
        std::fs::hard_link(base.join("real"), base.join("sub_link")).unwrap();
        // one inode, three names → counted once (du/send semantics)
        assert_eq!(estimate_tree_bytes(&base), 1000);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn exclude_set_skips_subtree_wholly() {
        let base = tmpdir("exclude");
        write_file(&base.join("top"), 100);
        // a "nested subvolume": a dir with its own files, excluded
        fs::create_dir_all(base.join("nested")).unwrap();
        write_file(&base.join("nested/inner"), 999);
        write_file(&base.join("nested/file2"), 888);
        fs::create_dir_all(base.join("nested/deeper/dir")).unwrap();
        write_file(&base.join("nested/deeper/dir/leaf"), 777);

        let opts = EstimateOpts {
            exclude: &[base.join("nested")],
            basis: SizeBasis::Apparent,
            xdev: true,
        };
        // only the top-level file counts; the excluded subtree (and
        // everything under it) is skipped without descending
        assert_eq!(estimate_tree_bytes_with(&base, &opts), 100);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn on_disk_basis_shrinks_sparse_files() {
        let base = tmpdir("sparse");
        // a 64 MiB hole: apparent 64 MiB, on-disk ~nothing
        let f = base.join("hole.img");
        let fh = fs::File::create(&f).unwrap();
        fh.set_len(64 * 1024 * 1024).unwrap();
        drop(fh);
        write_file(&base.join("normal"), 2048);

        let apparent = estimate_tree_bytes_with(
            &base,
            &EstimateOpts { exclude: &[], basis: SizeBasis::Apparent, xdev: true },
        );
        let on_disk = estimate_tree_bytes_with(
            &base,
            &EstimateOpts { exclude: &[], basis: SizeBasis::OnDisk, xdev: true },
        );
        assert_eq!(apparent, 64 * 1024 * 1024 + 2048);
        // the hole must contribute far less than its logical size; the
        // normal file contributes its full size either way
        assert!(
            on_disk < 1024 * 1024,
            "sparse file inflated the on-disk estimate: {on_disk}"
        );
        assert!(on_disk >= 2048, "normal file vanished: {on_disk}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn live_estimate_matches_du_xdev() {
        // Cross-check the walk against `du -sbx /` on whatever real
        // filesystem the test runs on: same xdev semantics, hardlink
        // dedup, apparent basis. Tolerance covers concurrent fs changes
        // while both walks run, and any sparse-file drift du doesn't have.
        let Ok(du) = std::process::Command::new("du").args(["-sbx", "/"]).output() else {
            return; // no du → skip
        };
        if !du.status.success() {
            return;
        }
        let du_total: u64 = String::from_utf8_lossy(&du.stdout)
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if du_total == 0 {
            return;
        }
        let excl = mount_points_under(Path::new("/"));
        let est = estimate_tree_bytes_with(
            Path::new("/"),
            &EstimateOpts { exclude: &excl, basis: SizeBasis::Apparent, xdev: true },
        );
        let diff = est.abs_diff(du_total);
        assert!(
            diff * 20 <= du_total,
            "estimate {est} drifted >5% from `du -sbx /` ({du_total})"
        );
    }

    #[test]
    fn mountinfo_parses_descendants_only() {
        // fixture: id parent maj:min root mp opts... - fstype src super
        let text = "\
36 35 259:4 / / rw,noatime shared:1 - ext4 /dev/nvme1n1p4 rw
37 36 0:30 / /home rw,relatime shared:2 - btrfs /dev/nvme0n1p3 rw
38 36 0:31 / /mnt\\040data rw - btrfs /dev/nvme0n1p3 rw
39 36 0:25 / /proc rw,nosuid - proc proc rw
40 36 0:26 / /nope/elsewhere rw - tmpfs tmpfs rw
";
        let mps = mount_points_from_mountinfo(text, Path::new("/"));
        assert!(mps.contains(&PathBuf::from("/home")));
        assert!(mps.contains(&PathBuf::from("/mnt data")), "escaped space: {mps:?}");
        assert!(mps.contains(&PathBuf::from("/proc")));
        assert!(mps.contains(&PathBuf::from("/nope/elsewhere")));
        // the root itself is the source, not an exclusion
        assert!(!mps.contains(&PathBuf::from("/")));
        // non-descendants of /srv are excluded even though they're mounts
        let mps2 = mount_points_from_mountinfo(text, Path::new("/srv"));
        assert!(mps2.is_empty(), "{mps2:?}");
    }
}
