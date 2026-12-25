//! tar streaming capture: GNU tar -> zstd -> stream file.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};

use super::proc::stderr_text;
use super::stream::SentStream;

pub(crate) struct TarStreamConfig<'a> {
    /// Directory whose *contents* are archived (the tree root).
    pub src: &'a Path,
    /// Exclude patterns, passed to tar verbatim. The portable `**/name`
    /// form matches `name` at any depth (GNU tar 1.35, verified empirically
    /// 2026-12-14); so does a bare `name`; a pattern containing `/` without
    /// the `**/` prefix is anchored to the archive root. Canonical form:
    /// `**/name` (see the excludes docs in profile::SourceSpec::Tree).
    pub excludes: &'a [String],
    pub out: &'a Path,
    pub zstd_level: u8,
    /// `None` → `-T0` (auto).
    pub zstd_threads: Option<usize>,
    /// raw_bytes, compressed_so_far
    pub(crate) on_progress: &'a dyn Fn(u64, u64),
}

/// `tar -c --exclude=… -C <src> . | zstd` → stream file.
///
/// Archive paths are relative to the tree root (`./a/b.txt`), so extracting
/// into any directory reproduces the tree. Excludes are applied by tar
/// itself — excluded files are never read or stored. Works on any filesystem
/// (the point of this engine); when the source is a btrfs subvolume the
/// caller should point `src` at the CoW snapshot for consistency.
pub(crate) fn tar_stream(cfg: &TarStreamConfig) -> Result<SentStream> {

    // Compressor: zstd reads stdin, writes the output file.
    let mut zargs: Vec<String> = Vec::new();
    zargs.push(format!("-{}", cfg.zstd_level));
    zargs.push(match cfg.zstd_threads {
        Some(n) => format!("-T{n}"),
        None => "-T0".to_string(),
    });
    zargs.extend(["-q", "-f", "-o"].iter().map(|s| s.to_string()));
    zargs.push(cfg.out.to_string_lossy().to_string());

    let mut zstd = Command::new("zstd")
        .args(&zargs)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn zstd")?;
    super::cleanup::register_child(zstd.id());

    // Archiver: options FIRST (GNU tar rejects options after positional
    // args, and `-C` is positional: everything after it is archived from
    // that directory). `.` = the whole tree, stored root-relative.
    // `--one-file-system`: stay inside the source's filesystem — no-op for
    // CoW snapshots (mount points are empty dirs inside them), but for
    // live-tree fallback sources (non-btrfs, e.g. /boot) it keeps tar out of
    // foreign mounts (/boot/efi vfat would otherwise be captured twice).
    // `--xattrs`: STORE extended attributes (verified empirically on tar
    // 1.35: default -c stores NO xattrs; the security.selinux seen on
    // extracted files is kernel-assigned at extraction, not from the
    // archive). Without this a restore yields a mislabeled system: every
    // file gets the live-image process's default context → systemd cannot
    // compute exec contexts → red "Unable to fix SELinux security context"
    // storm, and the /.autorelabel safety net itself cannot exec (death
    // spiral). Field bug: 2026-12-18 tar day. Restore side must pass
    // --xattrs AND --xattrs-include='*': tar 1.35's extract side restores
    // ONLY user.* xattrs without an include pattern (xattrs.c:
    // xattrs_kw_included with archiving=false) — security.selinux is
    // masked out before setxattr is ever called, silently, exit 0. The ESP
    // (vfat) extract stays on defaults: the fs cannot hold xattrs (the
    // policy's genfscon synthesizes dosfs_t) and the flag would spam a
    // per-file ENOTSUP warning.
    let mut targs: Vec<String> =
        vec!["-c".to_string(), "--one-file-system".to_string(), "--xattrs".to_string()];
    for e in cfg.excludes {
        targs.push(format!("--exclude={e}"));
    }
    targs.push("-C".to_string());
    targs.push(cfg.src.to_string_lossy().to_string());
    targs.push(".".to_string());

    let mut tar = Command::new("tar")
        .args(&targs)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn `tar`")?;
    super::cleanup::register_child(tar.id());

    let mut t_out = tar.stdout.take().expect("stdout piped");
    let mut z_in = zstd.stdin.take().expect("stdin piped");
    let raw = std::sync::Arc::new(AtomicU64::new(0));

    // Pump thread: tar → compressor, counting raw bytes.
    let raw_pump = raw.clone();
    let pump = std::thread::spawn(move || {
        let mut buf = [0u8; 1 << 16];
        loop {
            match t_out.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if z_in.write_all(&buf[..n]).is_err() {
                        break; // compressor died
                    }
                    raw_pump.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
        // z_in dropped here → compressor sees EOF.
    });

    // Progress: poll until the compressor finishes.
    loop {
        if zstd.try_wait().ok().flatten().is_some() {
            break;
        }
        let written = std::fs::metadata(cfg.out).map(|m| m.len()).unwrap_or(0);
        (cfg.on_progress)(raw.load(Ordering::Relaxed), written);
        std::thread::sleep(std::time::Duration::from_millis(120));
    }

    let t_err_h = tar.stderr.take();
    let t_status = tar.wait().context("waiting for tar")?;
    let t_err = t_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    let pump_res = pump.join();
    let z_err_h = zstd.stderr.take();
    let z_status = zstd.wait().context("waiting for zstd")?;
    let z_err = z_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();

    let raw_total = raw.load(Ordering::Relaxed);

    if pump_res.is_err() {
        bail!("pipe pump thread panicked while tarring {}", cfg.src.display());
    }
    if !t_status.success() {
        let _ = std::fs::remove_file(cfg.out);
        bail!(
            "`tar {}` failed ({}): {}",
            cfg.src.display(),
            t_status.code().map(|c| c.to_string()).unwrap_or_default(),
            t_err.trim()
        );
    }
    if !z_status.success() {
        let _ = std::fs::remove_file(cfg.out);
        bail!("zstd compression failed: {}", z_err.trim());
    }

    let size = std::fs::metadata(cfg.out).map(|m| m.len()).unwrap_or(0);
    Ok(SentStream {
        snapshot: cfg.src.to_path_buf(), // path actually read (snapshot or live tree)
        raw_bytes: raw_total,
        size_bytes: size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live: real GNU tar with exclude patterns. Gated on tar+zstd presence
    /// (skips where they're missing).
    ///
    /// Semantics pinned empirically 2026-12-14 (GNU tar 1.35):
    /// - `**/name` matches `name` (file or dir) at ANY depth, including
    ///   directly under the tree root.
    /// - a bare `name` (no glob/slash) ALSO matches at any depth in GNU tar
    ///   — but matches NOTHING in borg (borg matches patterns against the
    ///   full path), which is why the portable keel form is `**/name`.
    /// - a pattern containing `/` without the `**/` prefix is anchored to
    ///   the archive root: `a/blobs` matches only `<root>/a/blobs`.
    #[test]
    fn live_tar_exclude_semantics() {
        if crate::detect::which("tar").is_none() {
            return;
        }
        // zstd must actually WORK, not merely exist — the devenv image once
        // shipped a broken binary/library mix (zstd 1.5.7 binary against
        // libzstd 1.6.0) where even `--version` fails. Round-trip smoke:
        let zstd_ok = Command::new("sh")
            .args(["-c", "echo x | zstd -q -c | zstd -dc >/dev/null 2>&1"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !zstd_ok {
            return;
        }
        let base = std::env::temp_dir().join(format!("keel-live-tar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        for d in ["keep", "a/blobs", "a/b/c/blobs", "blobs"] {
            std::fs::create_dir_all(src.join(d)).unwrap();
        }
        std::fs::write(src.join("keep/data.txt"), b"keep").unwrap();
        std::fs::write(src.join("a/blobs/x"), b"x").unwrap();
        std::fs::write(src.join("a/b/c/blobs/y"), b"y").unwrap();
        std::fs::write(src.join("blobs/z"), b"z").unwrap();
        std::fs::write(src.join("rootfile"), b"r").unwrap();

        // Run tar_stream with the given excludes; return member names
        // (normalized: leading `./` stripped).
        let members = |excludes: &[&str]| -> Vec<String> {
            let out = base.join("out.zst");
            let _ = std::fs::remove_file(&out);
            let ex: Vec<String> = excludes.iter().map(|s| s.to_string()).collect();
            tar_stream(&TarStreamConfig {
                src: &src,
                excludes: &ex,
                out: &out,
                zstd_level: 3,
                zstd_threads: None,
                on_progress: &|_, _| {},
            })
            .expect("tar_stream failed");
            let sh = format!(
                "zstd -dc '{}' | tar -tf -",
                out.to_string_lossy().replace('\'', "'\\''")
            );
            let o = Command::new("sh").args(["-c", &sh]).output().expect("zstd | tar -tf");
            assert!(
                o.status.success(),
                "listing failed: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.strip_prefix("./").unwrap_or(l).to_string())
                .collect()
        };
        let has_blob = |ms: &[String]| ms.iter().any(|m| m.split('/').any(|c| c == "blobs"));

        // Portable form: every `blobs` gone (any depth, incl. root level),
        // everything else kept.
        let ms = members(&["**/blobs"]);
        assert!(!has_blob(&ms), "`**/blobs` must exclude at any depth: {ms:?}");
        assert!(ms.iter().any(|m| m == "keep/data.txt"), "keep/data.txt missing: {ms:?}");
        assert!(ms.iter().any(|m| m == "rootfile"), "rootfile missing: {ms:?}");

        // Bare name: GNU tar matches at any depth too (borg does NOT — see
        // live_borg_exclude_semantics in borg.rs).
        let ms = members(&["blobs"]);
        assert!(!has_blob(&ms), "GNU tar matches bare names at any depth: {ms:?}");

        // Slash pattern: anchored to the archive root.
        let ms = members(&["a/blobs"]);
        assert!(
            !ms.iter().any(|m| m == "a/blobs" || m.starts_with("a/blobs/")),
            "anchored `a/blobs` must exclude <root>/a/blobs: {ms:?}"
        );
        assert!(
            ms.iter().any(|m| m == "a/b/c/blobs/y"),
            "anchored `a/blobs` must NOT touch a/b/c/blobs: {ms:?}"
        );
        assert!(
            ms.iter().any(|m| m == "blobs/z"),
            "anchored `a/blobs` must NOT touch root-level blobs: {ms:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
