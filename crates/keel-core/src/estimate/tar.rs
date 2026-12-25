//! Tar archive size estimate — the tar engine's progress-bar total (keel #9).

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
pub(crate) fn estimate_tar_bytes(root: &Path, excludes: &[String], skip: &[PathBuf]) -> u64 {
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

use super::glob_match;
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::{tmpdir, write_file};
    use std::fs;
    use std::path::PathBuf;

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
}
