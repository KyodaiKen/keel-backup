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

// ---- tar archive estimate (keel #9) --------------------------------------
//
// The tar engine streams `tar -C <src> .` — an UNCOMPRESSED tar archive.
// GNU tar (1.35, calibrated byte-exact on 2026-12-13) lays it out as:
//   - every regular file: 512-byte header + data padded to a 512 multiple
//     (holes are NOT detected when tar writes to a pipe — full st_size
//     counts, verified with a 64 MiB sparse file → 67112960 archive bytes);
//   - hardlinked files: data stored ONCE (verified — a 1 MB pair archived
//     to 1003520, i.e. one copy);
//   - every directory, including the root `.`: a 512-byte header;
//   - the whole archive padded to a multiple of tar's default blocking
//     factor: 20 × 512 = 10240 (an empty tree archives to exactly 10240).
// Symlinks contribute their 512-byte header (target lives in the header);
// devices/fifos/sockets are skipped (best effort — a few hundred bytes).
// tar runs on the SNAPSHOT (mounts are empty dirs there), so the walk skips
// the live mount points via the `skip` set — the profile's excludes are the
// second pruning layer, exactly as they are for tar itself.

/// tar's default blocking factor in bytes (20 × 512).
const TAR_BLOCK: u64 = 10240;

/// One file member's archive footprint: header + data rounded to 512.
fn tar_member_bytes(size: u64) -> u64 {
    512 + size.div_ceil(512) * 512
}

/// Pad a raw member-byte total to tar's blocking-factor multiple.
fn pad_tar_block(bytes: u64) -> u64 {
    bytes.div_ceil(TAR_BLOCK) * TAR_BLOCK
}

/// Size (bytes) of the tar archive `tar -C <root> .` would produce, under
/// the profile's `--exclude` patterns — the finite total for the tar
/// engine's progress bar (keel #9 two-tier bars). Hardlinks count once per
/// inode, apparent sizes (no sparse detection — tar to a pipe doesn't do
/// it). `skip` = absolute paths pruned whole (the live mount points under
/// the tree: the engines' snapshot shows them as empty dirs). Directories
/// on a different st_dev (nested btrfs subvolumes, other mounts) are never
/// descended into — the snapshot shows them as empty dirs too (bedroom-PC
/// `/swap`: 128 GiB active swapfile, field bug 2026-12-17).
pub fn estimate_tar_bytes(root: &Path, excludes: &[String], skip: &[PathBuf]) -> u64 {
    let Ok(root_meta) = fs::metadata(root) else {
        return 0;
    };
    // `fs::metadata` follows symlinks; a file root is sized directly.
    if root_meta.is_file() {
        return pad_tar_block(tar_member_bytes(root_meta.len()));
    }
    let skip_set: HashSet<&Path> = skip.iter().map(|p| p.as_path()).collect();
    let root_dev = root_meta.dev();
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    // the root `.` member's header — tar -C src . always stores it
    let mut bytes = 512u64;
    tar_walk(root, root_dev, excludes, &skip_set, &mut bytes, &mut seen, "");
    pad_tar_block(bytes)
}

/// Accumulate tar member bytes under `path`. `prefix` is the member path of
/// `path` itself relative to the ARCHIVE root (empty at the root) — member
/// names must be full relative paths, or path-anchored excludes like
/// `ollama-models/blobs` never match their nested members. Excluded entries
/// are skipped whole (a matching DIRECTORY prunes its subtree — exactly
/// like tar).
fn tar_walk(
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
        // Skip set (live mount points under the tree): pruned whole before
        // anything else — the engines' snapshot shows them as empty dirs.
        if skip.contains(p.as_path()) {
            continue;
        }
        // Member name = path relative to the archive root, no `./` prefix —
        // the form tar matches --exclude patterns against (it strips the
        // `./` that `-C src .` stores).
        let name = entry.file_name().to_string_lossy().into_owned();
        let member = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if tar_excluded(excludes, &member) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue }; // lstat-based
        let ft = meta.file_type();
        if ft.is_dir() {
            *bytes += 512; // the directory's own header (tar stores the dir
            // even where it stops — a nested subvolume shows as an empty
            // dir in the snapshot)
            // xdev boundary: a different st_dev = nested btrfs subvolume
            // or other mount — the engines' snapshot shows it as an empty
            // dir, so never descend (bedroom-PC `/swap`: a 128 GiB active
            // swapfile in a nested subvolume inflated every live-tree
            // estimate walk — field bug 2026-12-17).
            if meta.dev() == root_dev {
                tar_walk(&p, root_dev, excludes, skip, bytes, seen, &member);
            }
        } else if ft.is_file() {
            // Hardlinks: tar stores the data once (calibrated) — count it once.
            if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
                continue;
            }
            *bytes += tar_member_bytes(meta.len());
        } else if ft.is_symlink() {
            *bytes += 512; // header only; target string lives in the header
        }
        // devices / fifos / sockets: skipped (best effort)
    }
}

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
pub fn estimate_borg_bytes(root: &Path, excludes: &[String], skip: &[PathBuf]) -> u64 {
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

/// GNU tar `--exclude` matching (the estimate must skip exactly what tar
/// skips): a pattern matches a member when its glob matches the member's
/// FULL name (`*` crosses `/` — tar's default, no FNM_PATHNAME) or its
/// BASENAME (bare `foo` excludes every file/dir named foo at any depth).
///
/// A literal path-anchored pattern (`foo/bar`, contains `/`, no wildcard)
/// ALSO matches everything beneath the matched directory: tar prunes the
/// subtree at the directory member, so a deep member is excluded even
/// though neither its full name nor its basename equals the pattern. (The
/// walk prunes at the directory member itself, so this rule mainly makes
/// the predicate complete for direct queries.)
fn tar_excluded(excludes: &[String], member: &str) -> bool {
    let base = member.rsplit('/').next().unwrap_or(member);
    excludes.iter().any(|p| {
        glob_match(p, member)
            || glob_match(p, base)
            || (p.contains('/')
                && !p.contains('*')
                && !p.contains('?')
                && member.len() > p.len()
                && member.as_bytes()[p.len()] == b'/'
                && member.starts_with(p.as_str()))
    })
}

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

    // ---- tar estimate (keel #9) ------------------------------------------

    #[test]
    fn glob_matcher_basics() {
        assert!(glob_match("*.log", "a/b/c.log")); // * crosses /
        assert!(glob_match("foo", "foo"));
        assert!(!glob_match("foo", "bar"));
        assert!(glob_match("*.log", "c.log"));
        assert!(!glob_match("*.log", "c.txt"));
        assert!(glob_match("a?*c", "abc"));
        assert!(!glob_match("a?*c", "ac")); // ? needs one char
        assert!(glob_match("*", "anything/at/all"));
        assert!(glob_match("**", "anything")); // ** collapses to * (tar does too)
        assert!(!glob_match("*.log", "")); // * needs at least the empty run — "" vs "*.log": no
        assert!(glob_match("dir/*", "dir/any/deep")); // * crosses /
        assert!(!glob_match("dir", "dir/sub")); // full-name match fails (basename handles it)
    }

    #[test]
    fn tar_excludes_match_tar_semantics() {
        let ex = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // bare name: matches at any depth (full-name fails, basename wins)
        assert!(tar_excluded(&ex(&["build"]), "src/build"));
        assert!(tar_excluded(&ex(&["build"]), "build"));
        // member-level match only — subtree exclusion happens because the
        // WALK prunes at the matching directory member ("a/b/build"), so
        // deeper members are never reached
        assert!(!tar_excluded(&ex(&["build"]), "a/b/build/out"));
        assert!(!tar_excluded(&ex(&["build"]), "builder"));
        // glob crossing /: *.log at any depth via full name
        assert!(tar_excluded(&ex(&["*.log"]), "var/log/app.log"));
        assert!(tar_excluded(&ex(&["*.log"]), "x.log"));
        // path-anchored glob
        assert!(tar_excluded(&ex(&["ollama-models/blobs"]), "ollama-models/blobs/sha256"));
        assert!(!tar_excluded(&ex(&["ollama-models/blobs"]), "other/blobs"));
        // no patterns → nothing excluded
        assert!(!tar_excluded(&[], "anything"));
    }

    #[test]
    fn tar_estimate_framing_formula() {
        // pad10240(Σ(512 + round512(size)) + 512·dirs) — the calibrated
        // GNU tar 1.35 layout. Empty tree: one `.` header, padded to a
        // full block.
        let base = tmpdir("tarframe");
        assert_eq!(estimate_tar_bytes(&base, &[], &[]), TAR_BLOCK);
        write_file(&base.join("a"), 1000); // 512 + 1024
        // + root dir header (512) + file (1536) = 2048 → one block
        assert_eq!(estimate_tar_bytes(&base, &[], &[]), TAR_BLOCK);
        write_file(&base.join("b"), 2048); // 512 + 2048 = 2560
        // 2048 + 2560 = 4608 → still one block
        assert_eq!(estimate_tar_bytes(&base, &[], &[]), TAR_BLOCK);
        fs::create_dir_all(base.join("sub")).unwrap(); // +512 dir header
        // 4608 + 512 = 5120 → still one block (matches the calibration probe)
        assert_eq!(estimate_tar_bytes(&base, &[], &[]), TAR_BLOCK);
        write_file(&base.join("sub/big"), 100_000); // 512 + 100_352… no: round512(100000)=100_352? 100000/512=195.3→196×512=100352 → member 100864
        // 5120 + 100864 = 105984 → ceil(105984/10240)=11 blocks = 112640
        assert_eq!(estimate_tar_bytes(&base, &[], &[]), 112_640);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tar_estimate_hardlinks_count_once() {
        let base = tmpdir("tarhl");
        write_file(&base.join("a"), 1_000_000);
        std::fs::hard_link(base.join("a"), base.join("b")).unwrap();
        // GNU tar stores the data once and the second link gets NO member
        // at all (calibrated: the 1 MB pair archived to exactly 1003520):
        // 512 (root) + 1000960 (a: header + data padded to 512) =
        // 1001472 → 98 blocks = 1003520
        assert_eq!(estimate_tar_bytes(&base, &[], &[]), 1_003_520);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tar_estimate_sparse_counts_full_size() {
        // tar to a pipe does NOT detect sparse files (calibrated): a 64 MiB
        // hole archives as 64 MiB, so the estimate must count st_size.
        let base = tmpdir("tarsparse");
        let f = base.join("hole.img");
        let fh = fs::File::create(&f).unwrap();
        fh.set_len(64 * 1024 * 1024).unwrap();
        drop(fh);
        // member = 512 + 67108864 (a 512 multiple) = 67109376; + root 512
        // = 67109888 → 6554 blocks = 67112960 (matches the probe exactly)
        assert_eq!(estimate_tar_bytes(&base, &[], &[]), 67_112_960);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tar_estimate_excludes_prune_subtrees() {
        let base = tmpdir("tarchk");
        write_file(&base.join("keep"), 100);
        fs::create_dir_all(base.join("build")).unwrap();
        write_file(&base.join("build/artifact"), 5000);
        write_file(&base.join("x.log"), 700);
        fs::create_dir_all(base.join("sub")).unwrap();
        write_file(&base.join("sub/y.log"), 800);
        let ex: Vec<String> = ["build", "*.log"].iter().map(|s| s.to_string()).collect();
        // keep: root header (512) + keep member (512 + round512(100) =
        // 1024) = 1536 → one block. build/ and *.log pruned.
        assert_eq!(estimate_tar_bytes(&base, &ex, &[]), TAR_BLOCK);
        // without excludes everything counts: root 512 + build dir 512 +
        // artifact (512+5120) + x.log (512+1024) + sub_y.log (512+1024) +
        // keep (512+512) = 10752 → two blocks
        assert_eq!(estimate_tar_bytes(&base, &[], &[]), 2 * TAR_BLOCK);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tar_estimate_matches_gnu_tar_byte_exact() {
        // The whole formula, end-to-end against the real thing: build the
        // calibration trees, run `tar -cf - -C <tree> .`, compare archive
        // size byte for byte (GNU tar 1.35 — the probe of 2026-12-13).
        let Ok(_) = std::process::Command::new("tar").arg("--version").output() else {
            return; // no tar → skip
        };
        let base = tmpdir("tartar");

        let mut cases: Vec<(PathBuf, Vec<String>)> = Vec::new();
        // tree: nested dirs + files of assorted sizes
        let t1 = base.join("t1");
        fs::create_dir_all(t1.join("sub")).unwrap();
        write_file(&t1.join("f1"), 1000);
        write_file(&t1.join("sub/f2"), 2048);
        cases.push((t1, vec![]));
        // empty tree
        let t2 = base.join("t2");
        fs::create_dir_all(&t2).unwrap();
        cases.push((t2, vec![]));
        // hardlink pair
        let t3 = base.join("t3");
        fs::create_dir_all(&t3).unwrap();
        write_file(&t3.join("a"), 1_000_000);
        std::fs::hard_link(t3.join("a"), t3.join("b")).unwrap();
        cases.push((t3, vec![]));
        // sparse file (full size — no pipe sparse detection)
        let t4 = base.join("t4");
        fs::create_dir_all(&t4).unwrap();
        let fh = fs::File::create(t4.join("hole.img")).unwrap();
        fh.set_len(64 * 1024 * 1024).unwrap();
        drop(fh);
        cases.push((t4, vec![]));
        // many tiny files
        let t5 = base.join("t5");
        fs::create_dir_all(&t5).unwrap();
        for i in 0..100 {
            write_file(&t5.join(format!("f{i}")), 2);
        }
        cases.push((t5, vec![]));
        // excludes: *.log + a pruned dir
        let t6 = base.join("t6");
        fs::create_dir_all(t6.join("build")).unwrap();
        write_file(&t6.join("build/artifact"), 5000);
        write_file(&t6.join("keep"), 100);
        write_file(&t6.join("x.log"), 700);
        write_file(&t6.join("sub_y.log"), 800); // basename glob, top level
        cases.push((t6, vec!["build".to_string(), "*.log".to_string()]));

        for (tree, excludes) in &cases {
            let est = estimate_tar_bytes(tree, excludes, &[]);
            // GNU tar: options FIRST — everything after -C is archived
            // from that directory (same rule the tar engine follows).
            let mut cmd = std::process::Command::new("tar");
            cmd.arg("-cf").arg("-");
            for e in excludes {
                cmd.arg(format!("--exclude={e}"));
            }
            cmd.arg("-C").arg(tree).arg(".");
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "tar failed: {}", String::from_utf8_lossy(&out.stderr));
            let actual = out.stdout.len() as u64;
            assert_eq!(
                est, actual,
                "tar estimate drifted for {} (excludes {excludes:?}): est {est} vs actual {actual}",
                tree.display()
            );
        }
        let _ = fs::remove_dir_all(&base);
    }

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
    fn tar_estimate_skip_set_prunes_subtree() {
        // Field-test Bug 20a7115:2 — the engines image the CoW SNAPSHOT,
        // in which mount points under the tree are empty dirs. The skip
        // set must prune them whole, exactly like a directory that isn't
        // there. Values chosen so tar's 10240 block padding cannot hide
        // the difference (unpruned = 112_640, pruned = one block).
        let base = tmpdir("tarskip");
        fs::create_dir_all(base.join("mnt")).unwrap();
        write_file(&base.join("mnt/huge"), 100_000);
        write_file(&base.join("keep"), 1000);
        let with_skip = estimate_tar_bytes(&base, &[], &[base.join("mnt")]);
        assert_eq!(with_skip, TAR_BLOCK);
        let alone = tmpdir("tarskip2");
        write_file(&alone.join("keep"), 1000);
        assert_eq!(with_skip, estimate_tar_bytes(&alone, &[], &[]));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&alone);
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
