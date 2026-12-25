//! mksquashfs capture: exclude ladder (borg-style globs -> mksquashfs -e),
//! live progress parsing, zstd-compressed image output.

use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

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
pub(crate) fn squashfs_excludes(excludes: &[String]) -> Vec<String> {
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

pub(crate) struct SquashfsConfig<'a> {
    /// Directory whose contents are imaged (the tree root).
    pub src: &'a Path,
    /// Exclude patterns, already expanded with [`squashfs_excludes`].
    pub excludes: &'a [String],
    pub out: &'a Path,
    /// zstd level for `-Xcompression-level` (mksquashfs bundles zstd).
    pub zstd_level: u8,
    /// raw bytes moved (estimate × finished fraction), image bytes so far.
    /// The `raw` side is driven by `mksquashfs -percentage` on stdout — one
    /// bare integer per changed percent (Bug#2 fix, 2026-12-17: the old
    /// `-progress` counter line is throttled to multiples of 100 work units
    /// in pipe mode, so fast runs showed only the `written` side moving).
    /// It only reaches a pipe INCREMENTALLY when stdout is unbuffered:
    /// `stdbuf -o0` (Linux) or a TTY. The callback fires on every poll tick
    /// (~120 ms) as a heartbeat regardless — `written` then keeps showing
    /// image growth even when no tick arrived (field-test bug #3); the
    /// preflight SourceTotal estimate still weights the run-total bar.
    pub(crate) on_progress: &'a dyn Fn(u64, u64),
}

/// Parse one `mksquashfs -progress` segment:
/// `[======|      ] 19200/29473  65%` → `Some((done, total))` work units.
///
/// Manual scan (no regex dep): the first `digits/digits` pair — the bracket
/// bar itself never contains digits. `None` for segments without a counter
/// (header/footer text) or a zero total (nothing to divide by).
pub(crate) fn parse_squashfs_progress(seg: &str) -> Option<(u64, u64)> {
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

/// One progress tick from mksquashfs's stdout (Bug#2, 2026-12-17).
///
/// `-percentage` prints a BARE integer per changed percent (the mode made
/// for dialog --gauge-style consumers — upstream progressbar.c
/// `display_percentage`). Older/other builds (or a `-progress` fallback)
/// print the bracket-bar counter line `[==|==] done/total  NN%`. Both fold
/// into one signal: the fraction of work done, applied to the raw estimate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SquashfsTick {
    /// `-percentage` mode: integer percent done (0..=100).
    Percent(u64),
    /// `-progress` counter line: (done, total) work units.
    Counter(u64, u64),
}

impl SquashfsTick {
    /// Raw bytes moved for this tick, given the engine's `du -sb` estimate.
    pub fn apply(self, raw_estimate: u64) -> u64 {
        match self {
            SquashfsTick::Percent(p) => {
                ((raw_estimate as u128) * (p.min(100) as u128) / 100) as u64
            }
            SquashfsTick::Counter(done, total) => {
                if total == 0 {
                    0
                } else {
                    ((raw_estimate as u128) * (done as u128) / (total as u128)) as u64
                }
            }
        }
    }
}

/// Parse one stdout segment from mksquashfs into a [`SquashfsTick`]:
/// a bare integer → [`SquashfsTick::Percent`]; a `digits/digits` pair →
/// [`SquashfsTick::Counter`]; anything else (header/footer, blank) → None.
pub(crate) fn parse_squashfs_tick(seg: &str) -> Option<SquashfsTick> {
    let t = seg.trim();
    if t.is_empty() {
        return None;
    }
    // Bare integer = percentage mode (the whole segment is the number).
    if t.bytes().all(|b| b.is_ascii_digit()) {
        return t.parse::<u64>().ok().map(SquashfsTick::Percent);
    }
    // Otherwise fall back to the counter-line scan.
    parse_squashfs_progress(t).map(|(d, tot)| SquashfsTick::Counter(d, tot))
}

/// mksquashfs CONTENTS-exclusion patterns for the live mounts under `src`.
///
/// mksquashfs has NO `--one-file-system` (tar/borg get theirs for free):
/// on a LIVE-tree source — every non-btrfs filesystem and every btrfs
/// directory that is not a subvolume root — nested mounts would be imaged
/// as ordinary tree content (field round 4: the `/boot` capture swallowed
/// the mounted ESP, boot.squashfs = boot.tar + ESP bytes). Snapshot
/// sources have no mounts under them (mountinfo lists live-tree mounts
/// only), so this is a no-op there.
///
/// Probed 2026-12-17 (squashfs-tools 4.7.4, `-wildcards`): `-e 'rel/*'`
/// excludes every direct child AND prunes mksquashfs's descent into them,
/// so ONE pattern per mount covers the whole subtree — no depth ladder
/// needed — while the mount-point directory itself stays in the image
/// (empty), exactly the shape tar/borg's `--one-file-system` produce.
/// Multi-component rels (`boot/efi/*`) work the same.
///
/// Mount-point paths containing glob characters (`*?[]`) would leak into
/// the pattern unescaped — pathological for real mount points, noted not
/// handled.
pub(crate) fn submount_excludes(src: &Path, mounts: &[std::path::PathBuf]) -> Vec<String> {
    mounts
        .iter()
        .filter_map(|m| {
            let rel = m.strip_prefix(src).ok()?;
            let rel = rel.to_str()?;
            if rel.is_empty() {
                return None;
            }
            Some(format!("{rel}/*"))
        })
        .collect()
}

/// `mksquashfs <src> <out> -noappend -quiet -comp zstd -Xcompression-level N
/// [-wildcards -e …]` → read-only image artifact.
///
/// Raw bytes are estimated with `du -sb` (counts profile-excluded files
/// too — it is a progress estimate, like any whole-tree archive; live
/// submount CONTENTS are excluded via `--exclude` so estimate and image
/// stay on the same basis). Excluded files are never imaged (mksquashfs
/// prunes them from the tree).
pub(crate) fn squashfs(cfg: &SquashfsConfig) -> Result<SentStream> {

    // Live mounts under the source (no-op for snapshot sources — see
    // `submount_excludes`). Gating happens HERE because mksquashfs has no
    // xdev-style flag; tar/borg mask the same case with --one-file-system.
    let submounts = crate::mounts::mount_points_under(cfg.src);
    let sub_excl = submount_excludes(cfg.src, &submounts);

    // Raw-size estimate for the progress bar. `du --exclude=<mount>` prunes
    // each nested mount's subtree (probed: basename-or-path match, descent
    // pruned) so the denominator matches what mksquashfs will image.
    let mut du = Command::new("du");
    du.args(["-sb"]);
    for m in &submounts {
        du.arg(format!("--exclude={}", m.display()));
    }
    let raw_estimate: u64 = match du.arg(cfg.src).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        _ => 0,
    };

    let args = mksquashfs_argv(cfg, &sub_excl);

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
    run_mksquashfs(cfg, cmd, raw_estimate)
}

/// Pure: the mksquashfs argv (after the binary name). Split out so the
/// submount-gating merge (profile excludes + `submount_excludes` patterns)
/// is unit-testable without the binary — the container has no mksquashfs.
fn mksquashfs_argv(cfg: &SquashfsConfig, sub_excl: &[String]) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    args.push(cfg.src.to_string_lossy().to_string());
    args.push(cfg.out.to_string_lossy().to_string());
    // `-noappend`: mksquashfs defaults to APPENDING onto an existing
    // destination (appending = TRUE, mksquashfs.c:339 — it reads the old
    // superblock and merges the new tree into it). Re-running a backup onto
    // an EXISTING day fed the old multi-GB image into that machinery — the
    // `free(): invalid pointer` crashes on lab-pc (Kyo 2026-12-23: the
    // crash only ever happened on an existing day; fresh days were clean).
    // Always overwrite.
    args.push("-noappend".into());
    args.push("-quiet".into());
    // `-percentage`: one bare integer per CHANGED percent. NOT `-progress`:
    // its pipe-mode bar throttles to multiples of 100 work units (upstream
    // progressbar.c), so fast/medium runs emit ~2 lines (field-test Bug#2).
    args.push("-percentage".into());
    args.extend(["-comp".into(), "zstd".into()]);
    args.extend(["-Xcompression-level".into(), cfg.zstd_level.to_string()]);
    let all_excl: Vec<&str> = cfg
        .excludes
        .iter()
        .map(|s| s.as_str())
        .chain(sub_excl.iter().map(|s| s.as_str()))
        .collect();
    if !all_excl.is_empty() {
        args.push("-wildcards".into());
        for e in all_excl {
            args.push("-e".into());
            args.push(e.to_string());
        }
    }
    args
}

/// Spawn and drive a prepared `mksquashfs` command (argv + stdbuf wrapper
/// already built by [`squashfs`]). Split out so tests can inject a stand-in
/// binary — the stderr-flood deadlock regression needs exactly that.
fn run_mksquashfs(cfg: &SquashfsConfig, mut cmd: Command, raw_estimate: u64) -> Result<SentStream> {
    let mut mksq = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn mksquashfs")?;
    // stdbuf execs INTO mksquashfs (execve keeps the pid), so this pid is
    // mksquashfs's in both branches.
    super::cleanup::register_child(mksq.id());

    // Progress reader: drains the `-percentage` pipe (a full pipe would
    // block mksquashfs), splits on \r/\n, and ships ticks to the polling
    // loop below, which turns them into raw-bytes callbacks. A bare integer
    // = percentage mode; a `done/total` pair (older build / `-progress`
    // fallback) still parses. The callback stays on the main thread —
    // `&dyn Fn` is not Send.
    let (ptx, prx) = std::sync::mpsc::channel::<SquashfsTick>();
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
                    if let Some(t) = parse_squashfs_tick(&String::from_utf8_lossy(&acc)) {
                        let _ = ptx.send(t);
                    }
                    acc.clear();
                } else {
                    acc.push(byte);
                }
            }
        }
        // trailing segment without a newline (final 100% line)
        if let Some(t) = parse_squashfs_tick(&String::from_utf8_lossy(&acc)) {
            let _ = ptx.send(t);
        }
    });

    // Stderr drain thread: mksquashfs prints one warning line per file it
    // cannot read — on a tree with pseudo-filesystems that is THOUSANDS of
    // lines, far past the 64 KiB pipe buffer. Reading stderr only AFTER
    // wait() deadlocks the child on the full pipe: zero CPU, zero I/O,
    // hung forever (field bug 2026-12-17 — mksquashfs on live `/`). Drain
    // concurrently, exactly like stdout.
    let stderr_h = mksq.stderr.take().expect("stderr piped");
    let err_reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut h = stderr_h;
        let mut acc: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match h.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => acc.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }
        acc
    });

    // Poll until the image is written. `-percentage` ticks land at the
    // progress thread's 250 ms cadence (probed 2026-12-17: 49 ticks over a
    // 12 s run on 32 cores) — so the callback fires on EVERY tick as a
    // heartbeat (field-test bug #3: the TUI bar froze between ticks). `raw`
    // (estimate × percentage) moves when a tick lands; `written` (output-file
    // size) is re-read every tick and shows the image growing between ticks.
    let out_p = cfg.out.to_path_buf();
    let mut last_raw: u64 = 0;
    loop {
        if mksq.try_wait().ok().flatten().is_some() {
            break;
        }
        while let Ok(t) = prx.try_recv() {
            last_raw = t.apply(raw_estimate);
        }
        let written = std::fs::metadata(&out_p).map(|m| m.len()).unwrap_or(0);
        (cfg.on_progress)(last_raw.min(raw_estimate), written);
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    // Process gone: drain whatever the reader still holds (the 100% line),
    // then fire one final progress with the true end state.
    while let Ok(t) = prx.recv() {
        last_raw = t.apply(raw_estimate);
    }
    let written = std::fs::metadata(&out_p).map(|m| m.len()).unwrap_or(0);
    (cfg.on_progress)(last_raw.min(raw_estimate), written);
    let _ = reader.join();

    let status = mksq.wait().context("waiting for mksquashfs")?;
    let err_bytes = err_reader.join().unwrap_or_default();
    let err = String::from_utf8_lossy(&err_bytes).into_owned();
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

    #[test]
    fn mksquashfs_argv_merges_submount_patterns() {
        let src = std::path::Path::new("/boot");
        let out = std::path::Path::new("/day/boot.squashfs");
        let cfg = SquashfsConfig {
            src,
            excludes: &["blobs".to_string()],
            out,
            zstd_level: 3,
            on_progress: &|_, _| {},
        };
        // no submounts → no -wildcards/-e at all when no profile excludes
        let cfg2 = SquashfsConfig { excludes: &[], ..cfg };
        let argv = mksquashfs_argv(&cfg2, &[]);
        assert!(!argv.contains(&"-wildcards".to_string()));
        assert!(!argv.iter().any(|a| a == "-e"));
        // -noappend ALWAYS (Kyo 2026-12-23: re-running onto an existing day
        // took mksquashfs's append path → free(): invalid pointer crashes)
        assert!(argv.contains(&"-noappend".to_string()));
        // profile excludes + submount gating merge, -wildcards present
        let argv = mksquashfs_argv(&cfg, &["efi/*".to_string()]);
        assert!(argv.contains(&"-noappend".to_string()));
        let w = argv.iter().position(|a| a == "-wildcards");
        assert!(w.is_some(), "-wildcards required once any pattern exists");
        let es: Vec<&str> = argv
            .iter()
            .zip(argv.iter().skip(1))
            .filter(|(a, _)| a.as_str() == "-e")
            .map(|(_, b)| b.as_str())
            .collect();
        assert_eq!(es, vec!["blobs", "efi/*"]);
    }

    #[test]
    fn submount_excludes_contents_only() {
        let src = Path::new("/boot");
        let mounts = vec![
            std::path::PathBuf::from("/boot/efi"),
            std::path::PathBuf::from("/boot/efi/nested"),
            // src itself never appears (mount_points_under filters it) —
            // the helper stays robust if it ever does:
            std::path::PathBuf::from("/boot"),
        ];
        let ex = submount_excludes(src, &mounts);
        assert_eq!(ex, vec!["efi/*".to_string(), "efi/nested/*".to_string()]);
        // empty mount list → nothing (snapshot sources hit this path)
        assert!(submount_excludes(src, &[]).is_empty());
        // non-descendant mounts are skipped defensively
        let ex2 = submount_excludes(src, &[std::path::PathBuf::from("/home")]);
        assert!(ex2.is_empty());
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

    /// Field bug 2026-12-17 (mksquashfs hang, zero CPU/I/O): the engine
    /// read stderr only AFTER wait() — a child writing more than the 64 KiB
    /// pipe buffer deadlocks. A stand-in binary floods 256 KiB to stderr
    /// before exiting; with the concurrent drain the engine completes.
    /// Watchdog: on a regression the test FAILS after 30 s instead of
    /// hanging the suite.
    #[test]
    fn squashfs_stderr_flood_does_not_deadlock() {
        use std::os::unix::fs::PermissionsExt;
        let base =
            std::env::temp_dir().join(format!("keel-live-stderrflood-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("f"), b"x").unwrap();
        let out = base.join("out.squashfs");

        // Stand-in for mksquashfs: $1=src $2=out; flood stderr synchronously
        // (blocks once the 64 KiB pipe is full and nobody drains it), then
        // write a non-empty "image" and exit 0.
        let script = base.join("fake-mksquashfs");
        std::fs::write(
            &script,
            "#!/bin/sh\nhead -c 262144 /dev/zero >&2\necho done > \"$2\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let out_c = out.clone();
        std::thread::spawn(move || {
            // argv mirrors the real engine: <src> <out> (flags irrelevant
            // to the stand-in).
            // Absorb the exec-vs-filesystem ETXTBSY race: writing/chmod-ing
            // the stand-in script under parallel test load can transiently
            // yield "Text file busy" (os error 26). Retry ONLY that error
            // class (max 3 attempts). A real deadlock regression still fails
            // via the 30 s watchdog below; any other engine error fails
            // immediately (refactor phase 0 — pre-existing parallel flake).
            for attempt in 0..3 {
                let mut c = Command::new(&script);
                c.arg(&src).arg(&out_c);
                let res = run_mksquashfs(
                    &SquashfsConfig {
                        src: &src,
                        excludes: &[],
                        out: &out_c,
                        zstd_level: 3,
                        on_progress: &|_, _| {},
                    },
                    c,
                    1000,
                );
                let busy = matches!(&res, Err(e) if e.chain().any(|c| {
                    let s = c.to_string();
                    s.contains("Text file busy") || s.contains("os error 26")
                }));
                if !busy || attempt == 2 {
                    let _ = tx.send(res);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        });
        match rx.recv_timeout(std::time::Duration::from_secs(30)) {
            Ok(r) => {
                r.expect("engine must succeed with the flooded-stderr stand-in");
                assert!(out.exists(), "image file must exist");
            }
            Err(_) => {
                crate::engine::cleanup::kill_tracked_children();
                panic!("deadlock: engine did not finish in 30 s — stderr is not drained concurrently");
            }
        }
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

    /// Bug#2 (2026-12-17): `-percentage` mode prints a bare integer per
    /// changed percent; the tick parser must fold that AND the old
    /// counter-line form into one signal.
    #[test]
    fn parse_squashfs_tick_percentage_and_counter() {
        // Bare integer = percentage mode.
        assert_eq!(parse_squashfs_tick("47"), Some(SquashfsTick::Percent(47)));
        assert_eq!(parse_squashfs_tick("100"), Some(SquashfsTick::Percent(100)));
        assert_eq!(parse_squashfs_tick("0"), Some(SquashfsTick::Percent(0)));
        // Whitespace-padded bare integer still parses.
        assert_eq!(parse_squashfs_tick(" 62 \n"), Some(SquashfsTick::Percent(62)));
        // Counter line falls back to the pair scan.
        assert_eq!(
            parse_squashfs_tick("[====|====] 19200/29473  65%"),
            Some(SquashfsTick::Counter(19200, 29473))
        );
        // Blank / non-numeric / zero-total → None.
        assert_eq!(parse_squashfs_tick(""), None);
        assert_eq!(parse_squashfs_tick("mksquashfs version 4.7.4"), None);
        assert_eq!(parse_squashfs_tick("[          ] 0/0 0%"), None);
        // A bare integer that is NOT a valid u64 (huge) → None, not a panic.
        assert_eq!(parse_squashfs_tick("999999999999999999999999"), None);
    }

    /// Bug#2: the tick → raw-bytes mapping. Percent clamps at 100; a
    /// counter with zero total contributes 0 (no divide-by-zero).
    #[test]
    fn squashfs_tick_apply_maps_to_raw_bytes() {
        let est = 1000u64;
        assert_eq!(SquashfsTick::Percent(0).apply(est), 0);
        assert_eq!(SquashfsTick::Percent(50).apply(est), 500);
        assert_eq!(SquashfsTick::Percent(100).apply(est), 1000);
        // Over-100 clamps (defensive; mksquashfs never emits it).
        assert_eq!(SquashfsTick::Percent(150).apply(est), 1000);
        assert_eq!(SquashfsTick::Counter(5, 10).apply(est), 500);
        assert_eq!(SquashfsTick::Counter(0, 0).apply(est), 0);
        assert_eq!(SquashfsTick::Counter(10, 10).apply(est), 1000);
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
