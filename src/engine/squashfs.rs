//! mksquashfs capture: exclude ladder (borg-style globs -> mksquashfs -e),
//! live progress parsing, zstd-compressed image output.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use super::proc::stderr_text;
use super::stream::SentStream;

/// Expand exclude patterns for mksquashfs (squashfs-tools 4.7.4 semantics,
/// verified empirically 2026-12-14): with `-wildcards`, `*` never crosses
/// `/` and `**` collapses to `*` — so `**/name` only matches paths with
/// EXACTLY one prefix component (probed: `**/a/blobs` matched `x/a/blobs`
/// but not root-level `a/blobs` nor `x/y/a/blobs`). No single pattern can
/// match at *any* depth, so we emit a depth ladder — `core`, `*/core`,
/// `*/*/core`, … — covering the top level and every nesting depth.
///
/// Laddered: bare simple names (`blobs`, legacy form — GNU tar happens to
/// match those at any depth too) and the portable `**/core` form, where
/// core is glob-free. Multi-component cores (`**/ollama-models/blobs`)
/// ladder too — that was a real gap until 4e-b: tar and borg match those
/// at any depth, squashfs would have matched one level only.
///
/// Pass-through: anything with glob characters, and slash-bearing patterns
/// WITHOUT the `**/` prefix (those are archive-root-anchored in tar, match
/// nothing in borg — laddering them would diverge from the other engines).
pub fn squashfs_excludes(excludes: &[String]) -> Vec<String> {
    const MAX_DEPTH: usize = 8;
    let mut out = Vec::new();
    for e in excludes {
        let (core, portable) = match e.strip_prefix("**/") {
            Some(core) => (core, true),
            None => (e.as_str(), false),
        };
        let ladderable = !core.is_empty()
            && !core.contains('*')
            && !core.contains('?')
            && !core.contains('[')
            && !core.ends_with('/')
            // bare (non-portable) names only ladder when they're simple;
            // `a/blobs` without `**/` stays anchored like tar/borg see it
            && (portable || !core.contains('/'));
        if ladderable {
            for depth in 0..=MAX_DEPTH {
                let pre = vec!["*".to_string(); depth].join("/");
                out.push(if depth == 0 {
                    core.to_string()
                } else {
                    format!("{pre}/{core}")
                });
            }
        } else {
            out.push(e.clone());
        }
    }
    out
}

pub struct SquashfsConfig<'a> {
    /// Directory whose contents are imaged (the tree root).
    pub src: &'a Path,
    /// Exclude patterns, already expanded with [`squashfs_excludes`].
    pub excludes: &'a [String],
    pub out: &'a Path,
    /// zstd level for `-Xcompression-level` (mksquashfs bundles zstd).
    pub zstd_level: u8,
    /// raw bytes moved (estimate × finished block fraction), image bytes so
    /// far. The `raw` side is driven by `mksquashfs -progress` on stdout —
    /// but that only reaches a pipe INCREMENTALLY when stdout is unbuffered:
    /// `stdbuf -o0` (Linux, probed 2026-12-13: `[===|===] 19200/29473 65%`
    /// mid-run) or a TTY. Without it (e.g. BSD, no stdbuf) the counter side
    /// never advances. The callback fires on every poll tick (~120 ms) as a
    /// heartbeat regardless — `written` then keeps showing image growth even
    /// when no counter pair arrived (field-test bug #3); the preflight
    /// SourceTotal estimate still weights the run-total bar.
    pub on_progress: &'a dyn Fn(u64, u64),
}

/// Parse one `mksquashfs -progress` segment:
/// `[======|      ] 19200/29473  65%` → `Some((done, total))` work units.
///
/// Manual scan (no regex dep): the first `digits/digits` pair — the bracket
/// bar itself never contains digits. `None` for segments without a counter
/// (header/footer text) or a zero total (nothing to divide by).
pub fn parse_squashfs_progress(seg: &str) -> Option<(u64, u64)> {
    let b = seg.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let s1 = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i < b.len() && b[i] == b'/' {
            let s2 = i + 1;
            i = s2;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i > s2 {
                let (ds, ts) = seg[s1..i].split_once('/')?;
                let done: u64 = ds.parse().ok()?;
                let total: u64 = ts.parse().ok()?;
                if total > 0 {
                    return Some((done, total));
                }
                return None;
            }
        }
    }
    None
}

/// `mksquashfs <src> <out> -quiet -comp zstd -Xcompression-level N
/// [-wildcards -e …]` → read-only image artifact.
///
/// Raw bytes are estimated with `du -sb` (counts excluded files too — it is a
/// progress estimate, like any whole-tree archive). Excluded files are never
/// imaged (mksquashfs prunes them from the tree).
pub fn squashfs(cfg: &SquashfsConfig) -> Result<SentStream> {

    // Raw-size estimate for the progress bar.
    let raw_estimate: u64 = match Command::new("du").args(["-sb"]).arg(cfg.src).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        _ => 0,
    };

    let mut args: Vec<String> = Vec::new();
    args.push(cfg.src.to_string_lossy().to_string());
    args.push(cfg.out.to_string_lossy().to_string());
    args.push("-quiet".into());
    args.push("-progress".into());
    args.extend(["-comp".into(), "zstd".into()]);
    args.extend(["-Xcompression-level".into(), cfg.zstd_level.to_string()]);
    if !cfg.excludes.is_empty() {
        args.push("-wildcards".into());
        for e in cfg.excludes {
            args.push("-e".into());
            args.push(e.clone());
        }
    }

    // `stdbuf -o0` when available (Linux): mksquashfs's libc buffers a
    // non-TTY stdout until exit otherwise (probed 2026-12-13), and the
    // progress parser would only ever see the final 100% line.
    let mut cmd = match crate::detect::which("stdbuf") {
        Some(_) => {
            let mut c = Command::new("stdbuf");
            c.arg("-o0");
            c
        }
        None => Command::new("mksquashfs"),
    };
    cmd.arg("mksquashfs").args(&args);
    let mut mksq = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn mksquashfs")?;

    // Progress reader: drains the `-progress` pipe (a full pipe would block
    // mksquashfs), splits on \r/\n, and ships (done, total) pairs to the
    // polling loop below, which turns them into raw-bytes callbacks. The
    // callback itself stays on the main thread — `&dyn Fn` is not Send.
    let (ptx, prx) = std::sync::mpsc::channel::<(u64, u64)>();
    let stdout_h = mksq.stdout.take().expect("stdout piped");
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut r = stdout_h;
        let mut acc: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            for &byte in &buf[..n] {
                if byte == b'\r' || byte == b'\n' {
                    if let Some((d, t)) =
                        parse_squashfs_progress(&String::from_utf8_lossy(&acc))
                    {
                        let _ = ptx.send((d, t));
                    }
                    acc.clear();
                } else {
                    acc.push(byte);
                }
            }
        }
        // trailing segment without a newline (final 100% line)
        if let Some((d, t)) = parse_squashfs_progress(&String::from_utf8_lossy(&acc)) {
            let _ = ptx.send((d, t));
        }
    });

    // Poll until the image is written. mksquashfs counter lines are bursty
    // (probed 2026-12-16: ~every 10 s on throttled runs, and only once at
    // the very end on fast multi-processor runs) — so the callback fires on
    // EVERY tick as a heartbeat (field-test bug #3: the TUI bar froze
    // between counter lines). `raw` (estimate × counter fraction) moves only
    // when a counter pair lands; `written` (output-file size) is re-read
    // every tick and shows the image growing while the counter side lags.
    let out_p = cfg.out.to_path_buf();
    let mut last_raw: u64 = 0;
    loop {
        if mksq.try_wait().ok().flatten().is_some() {
            break;
        }
        while let Ok((done, total)) = prx.try_recv() {
            last_raw = ((raw_estimate as u128) * (done as u128) / (total as u128)) as u64;
        }
        let written = std::fs::metadata(&out_p).map(|m| m.len()).unwrap_or(0);
        (cfg.on_progress)(last_raw.min(raw_estimate), written);
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    // Process gone: drain whatever the reader still holds (the 100% line),
    // then fire one final progress with the true end state.
    while let Ok((done, total)) = prx.recv() {
        last_raw = ((raw_estimate as u128) * (done as u128) / (total as u128)) as u64;
    }
    let written = std::fs::metadata(&out_p).map(|m| m.len()).unwrap_or(0);
    (cfg.on_progress)(last_raw.min(raw_estimate), written);
    let _ = reader.join();

    let e_h = mksq.stderr.take();
    let status = mksq.wait().context("waiting for mksquashfs")?;
    let err = e_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    if !status.success() {
        let _ = std::fs::remove_file(cfg.out);
        bail!(
            "`mksquashfs {}` failed ({}): {}",
            cfg.src.display(),
            status.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    let size = std::fs::metadata(cfg.out).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        let _ = std::fs::remove_file(cfg.out);
        bail!("mksquashfs produced an empty image (source {}?)", cfg.src.display());
    }
    Ok(SentStream {
        snapshot: cfg.src.to_path_buf(), // path actually read
        raw_bytes: raw_estimate,
        size_bytes: size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    // The live test spans two methods (squashfs image + systemd state capture).
    use crate::engine::systemd::systemd_state;

    #[test]
    fn squashfs_exclude_ladder() {
        let ex = squashfs_excludes(&vec!["**/blobs".to_string()]);
        assert_eq!(ex[0], "blobs");
        assert_eq!(ex[1], "*/blobs");
        assert_eq!(ex[2], "*/*/blobs");
        assert_eq!(ex.len(), 9); // depths 0..=8
        assert!(ex[1..].iter().all(|e| e.ends_with("/blobs")));
        // portable **/name and plain name give the same ladder
        assert_eq!(squashfs_excludes(&vec!["blobs".to_string()]), ex);
        // wildcard patterns pass through untouched
        let ex2 = squashfs_excludes(&vec!["*.cache".to_string(), "dir/sub".to_string()]);
        assert_eq!(ex2, vec!["*.cache".to_string(), "dir/sub".to_string()]);

        // 4e-b: multi-component portable form ladders too — `**/a/b` only
        // matched one prefix level in mksquashfs before, tar/borg match any
        // depth, so the ladder is what keeps the engines consistent.
        let ex3 = squashfs_excludes(&vec!["**/ollama-models/blobs".to_string()]);
        assert_eq!(ex3.len(), 9); // depths 0..=8
        assert_eq!(ex3[0], "ollama-models/blobs");
        assert_eq!(ex3[1], "*/ollama-models/blobs");
        assert_eq!(ex3[2], "*/*/ollama-models/blobs");
        assert!(ex3.iter().all(|e| e.ends_with("ollama-models/blobs")));

        // degenerate portable forms pass through rather than ladder junk
        let ex4 = squashfs_excludes(&vec![
            "**/".to_string(),
            "**/a/".to_string(),
            "**/a/**/b".to_string(),
        ]);
        assert_eq!(
            ex4,
            vec!["**/".to_string(), "**/a/".to_string(), "**/a/**/b".to_string()]
        );
    }

    /// Live: multi-component `**/a/b` excludes at every depth through the
    /// real mksquashfs + unsquashfs round-trip. Gated on both binaries.
    /// Pins the 4e-b fix: before it, `**/a/blobs` only matched paths with
    /// exactly one prefix component (probed against squashfs-tools 4.7.4).
    #[test]
    fn live_squashfs_multicomponent_exclude() {
        if crate::detect::which("mksquashfs").is_none() || crate::detect::which("unsquashfs").is_none() {
            return;
        }
        let base = std::env::temp_dir().join(format!("keel-live-sqmc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        for d in ["a/blobs", "x/a/blobs", "x/y/a/blobs", "keep"] {
            std::fs::create_dir_all(src.join(d)).unwrap();
        }
        std::fs::write(src.join("a/blobs/f0"), b"d0").unwrap();
        std::fs::write(src.join("x/a/blobs/f1"), b"d1").unwrap();
        std::fs::write(src.join("x/y/a/blobs/f2"), b"d2").unwrap();
        std::fs::write(src.join("keep/data.txt"), b"keep").unwrap();

        let out = base.join("out.squashfs");
        let _ = squashfs(&SquashfsConfig {
            src: &src,
            excludes: &squashfs_excludes(&["**/a/blobs".to_string()]),
            out: &out,
            zstd_level: 3,
            on_progress: &|_, _| {},
        })
        .expect("mksquashfs run failed");
        let o = Command::new("unsquashfs")
            .arg("-l")
            .arg(out.to_string_lossy().as_ref())
            .output()
            .expect("unsquashfs -l");
        let list = String::from_utf8_lossy(&o.stdout).to_string();
        assert!(list.contains("keep/data.txt"), "kept file missing:\n{list}");
        assert!(
            !list.contains("a/blobs"),
            "`**/a/blobs` must exclude at every depth (incl. root level):\n{list}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_squashfs_progress_line() {
        // Real mksquashfs -progress segment (probed 2026-12-13): bracket bar,
        // then `done/total  pct%`.
        assert_eq!(
            parse_squashfs_progress(
                "[======================================|                     ] 19200/29473  65%"
            ),
            Some((19200, 29473))
        );
        // Final line, no trailing content.
        assert_eq!(
            parse_squashfs_progress("[===========================================================/] 29473/29473 100%"),
            Some((29473, 29473))
        );
        // Leading CR (mksquashfs rewrites one line with \r) is skipped.
        assert_eq!(parse_squashfs_progress("\r[====|====] 5/10 50%"), Some((5, 10)));
        // Zero total → None (nothing to divide by).
        assert_eq!(parse_squashfs_progress("[          ] 0/0 0%"), None);
        // No counter at all (header/footer text) → None.
        assert_eq!(parse_squashfs_progress("mksquashfs version 4.6"), None);
        // Digits before the pair don't confuse the first-pair scan.
        assert_eq!(parse_squashfs_progress("file 42 of 100 [==] 7/9 77%"), Some((7, 9)));
    }

    /// Live: real `mksquashfs` with excludes + real `systemctl` capture.
    /// Gated on binary presence (CI without squashfs-tools/systemd skips).
    #[test]
    fn live_squashfs_and_systemd_state() {
        let base = std::env::temp_dir().join(format!("keel-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(src.join("keep")).unwrap();
        std::fs::create_dir_all(src.join("excl")).unwrap();
        std::fs::write(src.join("keep/data.txt"), b"hello phase4").unwrap();
        std::fs::write(src.join("excl/big.bin"), vec![7u8; 1 << 20]).unwrap();

        // squashfs + exclude ladder (gated on mksquashfs)
        if crate::detect::which("mksquashfs").is_some() {
            let out = base.join("out.squashfs");
            let s = squashfs(&SquashfsConfig {
                src: &src,
                excludes: &squashfs_excludes(&["excl".to_string()]),
                out: &out,
                zstd_level: 3,
                on_progress: &|_, _| {},
            })
            .expect("mksquashfs run failed");
            assert!(s.size_bytes > 0);
            if crate::detect::which("unsquashfs").is_some() {
                let o = Command::new("unsquashfs")
                    .arg("-l")
                    .arg(out.to_string_lossy().as_ref())
                    .output()
                    .expect("unsquashfs -l");
                let list = String::from_utf8_lossy(&o.stdout).to_string();
                assert!(list.contains("keep/data.txt"), "kept file missing from image:\n{list}");
                assert!(!list.contains("big.bin"), "excluded file leaked into image:\n{list}");
            }
        }

        // systemd state capture (gated on systemctl)
        if crate::detect::which("systemctl").is_some() {
            let out = base.join("state.yaml");
            let size = systemd_state(&out).expect("systemd_state failed");
            assert!(size > 0);
            let text = std::fs::read_to_string(&out).unwrap();
            assert!(text.contains("keel/systemd-state/1"), "missing format tag");
            let n_units = text.lines().filter(|l| l.trim_start().starts_with("- name:")).count();
            assert!(
                n_units > 0,
                "no units in capture:\n{}",
                &text[..text.len().min(400)]
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
