//! btrfs-send engine: CoW snapshot → `btrfs send` → `zstd` → stream file.
//!
//! Progress is real: we count every raw byte that flows through the pipe and
//! poll the output file for the compressed size. No `pv` needed.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use serde::Serialize;

/// Sanitize a source path into a snapshot/stream name.
/// `/` → `rootfs`, `/home` → `home`, `/var/lib/portables` → `var_lib_portables`.
pub fn name_for(source: &Path) -> String {
    let s = source.to_string_lossy();
    if s == "/" {
        return "rootfs".into();
    }
    s.trim_start_matches('/').replace('/', "_")
}

/// Timestamp suffix for snapshots: UTC `YYYY-MM-DD-HH-MM-SS`.
pub fn ts_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}-{h:02}-{mi:02}-{s:02}")
}

/// UTC date `YYYY-MM-DD` from unix seconds (civil_from_days).
pub fn date_utc(secs: i64) -> String {
    let (y, mo, d, _, _, _) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}")
}

/// Local calendar date `YYYY-MM-DD` — the "today" a human means when they
/// look at backups (a run at 00:30 local time belongs to the new day, not
/// the old UTC one). Asks the system `date` (coreutils), which honors the
/// local timezone; falls back to UTC when it is unavailable.
pub fn date_local() -> String {
    std::process::Command::new("date")
        .arg("+%F")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() == 10 && s.chars().filter(|c| *c == '-').count() == 2)
        .unwrap_or_else(|| {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            date_utc(secs)
        })
}

fn civil(secs: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let h = rem / 3600;
    let mi = (rem % 3600) / 60;
    let s = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d, h, mi, s)
}

/// Deletes its snapshots on drop — on any exit path (success, error, panic,
/// early Ctrl-C). Call `consume()` on success to keep the cleanup list empty
/// (the stream is self-contained; the anchor snapshot is no longer needed).
pub struct SnapGuard(Vec<PathBuf>);

impl SnapGuard {
    pub fn new() -> Self {
        Self(Vec::new())
    }
    pub fn add(&mut self, p: PathBuf) {
        self.0.push(p);
    }
    /// Drop all tracked snapshots (idempotent).
    pub fn consume(&mut self) {
        for s in self.0.drain(..) {
            let _ = Command::new("btrfs").args(["subvolume", "delete"]).arg(&s).output();
        }
    }
}

impl Drop for SnapGuard {
    fn drop(&mut self) {
        self.consume();
    }
}

/// Result of one sent subvolume.
#[derive(Debug, Clone)]
pub struct SentStream {
    pub name: String,
    pub snapshot: PathBuf,
    pub out: PathBuf,
    /// Raw bytes emitted by `btrfs send`.
    pub raw_bytes: u64,
    /// Compressed file size on disk.
    pub size_bytes: u64,
}

/// Take a read-only CoW snapshot of a subvolume at the consistent moment
/// `t`. Returns the snapshot path. Caller owns cleanup via [`SnapGuard`].
pub fn snapshot(source: &Path) -> Result<PathBuf> {
    let name = name_for(source);
    // The snapshot MUST live on the same btrfs filesystem as the source —
    // the kernel rejects cross-device snapshots with EXDEV. Sibling of the
    // source keeps that invariant for any mount point: `/home` →
    // `/.keel-home-…` (unchanged), `/mnt/data/x` → `/mnt/data/.keel-x-…`.
    // (detect.rs already excludes `.keel-*` names from subvolume discovery,
    // and SnapGuard deletes them on drop — so a sibling never pollutes a
    // later run.)
    let snap = snapshot_dest(source, &name, &ts_utc());
    let so = Command::new("btrfs")
        .args(["subvolume", "snapshot", "-r"])
        .arg(source)
        .arg(&snap)
        .output()
        .context("failed to spawn `btrfs subvolume snapshot`")?;
    if !so.status.success() {
        let err = String::from_utf8_lossy(&so.stderr);
        bail!("snapshot of {} failed: {}", source.display(), err.trim());
    }
    Ok(snap)
}

/// Where a send snapshot for `source` lands: a sibling in the source's own
/// parent directory. The kernel rejects cross-device snapshots (EXDEV), so
/// the destination MUST share the source's filesystem — a sibling always
/// does. `/home` → `/.keel-home-…`; `/mnt/data/x` → `/mnt/data/.keel-x-…`;
/// `/` (no usable parent) → `/.keel-…` at the root, as before.
fn snapshot_dest(source: &Path, name: &str, ts: &str) -> PathBuf {
    let parent = source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/"));
    parent.join(format!(".keel-{name}-{ts}"))
}

pub struct SendStreamConfig<'a> {
    /// Display/manifest name for this source (e.g. `home`).
    pub name: &'a str,
    /// Snapshot to send (created with [`snapshot`]).
    pub snapshot: &'a Path,
    pub out: &'a Path,
    pub zstd_level: u8,
    /// `None` → `-T0` (auto).
    pub zstd_threads: Option<usize>,
    /// raw_bytes, compressed_so_far
    pub on_progress: &'a dyn Fn(u64, u64),
}

/// `btrfs send <snapshot> | zstd` → stream file. No snapshot management:
/// the caller keeps the anchor snapshot alive for as long as it wants (e.g.
/// while a borg archive of the same snapshot runs) and deletes it afterwards.
pub fn send_stream(cfg: &SendStreamConfig) -> Result<SentStream> {
    let name = cfg.name.to_string();
    let snap = cfg.snapshot.to_path_buf();

    // 2) Compressor: zstd reads stdin, writes the output file.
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

    // 3) Sender: btrfs send <snapshot> → stdout.
    let mut sender = Command::new("btrfs")
        .args(["send"])
        .arg(&snap)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn `btrfs send`")?;

    let mut s_out = sender.stdout.take().expect("stdout piped");
    let mut z_in = zstd.stdin.take().expect("stdin piped");
    let raw = std::sync::Arc::new(AtomicU64::new(0));

    // Pump thread: sender → compressor, counting raw bytes.
    let raw_pump = raw.clone();
    let pump = std::thread::spawn(move || {
        let mut buf = [0u8; 1 << 16];
        loop {
            match s_out.read(&mut buf) {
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

    // 4) Progress: poll until the compressor finishes.
    loop {
        if zstd.try_wait().ok().flatten().is_some() {
            break;
        }
        let written = std::fs::metadata(cfg.out).map(|m| m.len()).unwrap_or(0);
        (cfg.on_progress)(raw.load(Ordering::Relaxed), written);
        std::thread::sleep(std::time::Duration::from_millis(120));
    }

    let s_err_h = sender.stderr.take();
    let s_status = sender.wait().context("waiting for btrfs send")?;
    let s_err = s_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    let pump_res = pump.join();
    let z_err_h = zstd.stderr.take();
    let z_status = zstd.wait().context("waiting for zstd")?;
    let z_err = z_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();

    let raw_total = raw.load(Ordering::Relaxed);

    if pump_res.is_err() {
        bail!("pipe pump thread panicked while sending {}", snap.display());
    }
    if !s_status.success() {
        let _ = std::fs::remove_file(cfg.out);
        bail!(
            "`btrfs send {}` failed ({}): {}",
            snap.display(),
            s_status.code().map(|c| c.to_string()).unwrap_or_default(),
            s_err.trim()
        );
    }
    if !z_status.success() {
        let _ = std::fs::remove_file(cfg.out);
        bail!("zstd compression failed: {}", z_err.trim());
    }

    let size = std::fs::metadata(cfg.out).map(|m| m.len()).unwrap_or(0);
    Ok(SentStream {
        name,
        snapshot: snap,
        out: cfg.out.to_path_buf(),
        raw_bytes: raw_total,
        size_bytes: size,
    })
}

pub struct TarStreamConfig<'a> {
    /// Display/manifest name for this source (e.g. `boot`).
    pub name: &'a str,
    /// Directory whose *contents* are archived (the tree root).
    pub src: &'a Path,
    /// Exclude globs relative to the tree root (tar-style, unanchored),
    /// e.g. `blobs` skips `blobs/` wherever it appears under the root.
    pub excludes: &'a [String],
    pub out: &'a Path,
    pub zstd_level: u8,
    /// `None` → `-T0` (auto).
    pub zstd_threads: Option<usize>,
    /// raw_bytes, compressed_so_far
    pub on_progress: &'a dyn Fn(u64, u64),
}

/// `tar -c --exclude=… -C <src> . | zstd` → stream file.
///
/// Archive paths are relative to the tree root (`./a/b.txt`), so extracting
/// into any directory reproduces the tree. Excludes are applied by tar
/// itself — excluded files are never read or stored. Works on any filesystem
/// (the point of this engine); when the source is a btrfs subvolume the
/// caller should point `src` at the CoW snapshot for consistency.
pub fn tar_stream(cfg: &TarStreamConfig) -> Result<SentStream> {
    let name = cfg.name.to_string();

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

    // Archiver: options FIRST (GNU tar rejects options after positional
    // args, and `-C` is positional: everything after it is archived from
    // that directory). `.` = the whole tree, stored root-relative.
    let mut targs: Vec<String> = vec!["-c".to_string()];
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
        name,
        snapshot: cfg.src.to_path_buf(), // path actually read (snapshot or live tree)
        out: cfg.out.to_path_buf(),
        raw_bytes: raw_total,
        size_bytes: size,
    })
}

/// Run `bin` as-is, or (when `run_as` is set) wrap it in
/// `runuser -u <user> -- bin` — keel itself runs as root.
/// How to exec `bin` when the profile asks for `run_as`.
///
/// Prefer `machinectl shell <user>@ -- <abs-path>`: it starts a real PAM
/// session inside the target user's own systemd user slice. Rootless
/// container engines (podman) must manage their own cgroup/user namespaces
/// at startup — and they refuse to do that from a root-owned session
/// cgroup (`runuser` keeps the caller's cgroup, so rootless podman dies with
/// "error opening namespace handles: Permission denied"; verified on
/// FELINE, 2026-11-27). machinectl also demands an absolute binary path, so
/// we resolve it; if machinectl or the binary is unresolvable we fall back
/// to plain `runuser` (fine for tools that don't need their own cgroup).
fn as_user(bin: &str, run_as: Option<&str>) -> (String, Vec<String>) {
    let Some(u) = run_as else {
        return (bin.to_string(), Vec::new());
    };
    if let (Some(mach), Some(abspath)) =
        (crate::detect::which("machinectl"), crate::detect::which(bin))
    {
        return (
            mach,
            vec!["shell".into(), format!("{u}@"), "--".into(), abspath],
        );
    }
    (
        "runuser".to_string(),
        vec!["-u".into(), u.to_string(), "--".into(), bin.to_string()],
    )
}

/// Expand exclude patterns for mksquashfs (squashfs-tools 4.7.4 semantics,
/// verified empirically): with `-wildcards`, `*` never crosses `/` and `**`
/// collapses to `*` — so no single pattern can match a name at *any* depth.
/// For a simple name (no `/` or glob characters), or the portable `**/name`
/// form, emit a depth ladder — `name`, `*/name`, `*/*/name`, … — that covers
/// the top level and every nesting depth. Other patterns pass through as-is.
pub fn squashfs_excludes(excludes: &[String]) -> Vec<String> {
    const MAX_DEPTH: usize = 8;
    let mut out = Vec::new();
    for e in excludes {
        let core = e.strip_prefix("**/").unwrap_or(e.as_str());
        let simple = !core.is_empty()
            && !core.contains('/')
            && !core.contains('*')
            && !core.contains('?')
            && !core.contains('[');
        if simple {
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
    /// Display/manifest name for this source (e.g. `home`).
    pub name: &'a str,
    /// Directory whose contents are imaged (the tree root).
    pub src: &'a Path,
    /// Exclude patterns, already expanded with [`squashfs_excludes`].
    pub excludes: &'a [String],
    pub out: &'a Path,
    /// zstd level for `-Xcompression-level` (mksquashfs bundles zstd).
    pub zstd_level: u8,
    /// raw bytes moved (estimate × finished block fraction), image bytes so
    /// far. Driven by `mksquashfs -progress` on stdout — but that only
    /// reaches a pipe INCREMENTALLY when stdout is unbuffered: `stdbuf -o0`
    /// (Linux, probed 2026-12-13: `[===|===] 19200/29473 65%` mid-run) or a
    /// TTY. Without it (e.g. BSD, no stdbuf) the callback never fires and
    /// the UI bar stays indeterminate until the stream finishes — the
    /// preflight SourceTotal estimate still weights the run-total bar.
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
    let name = cfg.name.to_string();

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

    // Poll until the image is written, turning progress pairs into callbacks.
    let out_p = cfg.out.to_path_buf();
    loop {
        if mksq.try_wait().ok().flatten().is_some() {
            break;
        }
        while let Ok((done, total)) = prx.try_recv() {
            let raw = ((raw_estimate as u128) * (done as u128) / (total as u128)) as u64;
            let written = std::fs::metadata(&out_p).map(|m| m.len()).unwrap_or(0);
            (cfg.on_progress)(raw.min(raw_estimate), written);
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    // Process gone: drain whatever the reader still holds (the 100% line),
    // then make sure it exited cleanly.
    while let Ok((done, total)) = prx.recv() {
        let raw = ((raw_estimate as u128) * (done as u128) / (total as u128)) as u64;
        let written = std::fs::metadata(&out_p).map(|m| m.len()).unwrap_or(0);
        (cfg.on_progress)(raw.min(raw_estimate), written);
    }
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
        name,
        snapshot: cfg.src.to_path_buf(), // path actually read
        out: cfg.out.to_path_buf(),
        raw_bytes: raw_estimate,
        size_bytes: size,
    })
}

pub struct PgDumpConfig<'a> {
    pub database: &'a str,
    pub user: Option<&'a str>,
    pub host: Option<&'a str>,
    pub port: Option<u16>,
    /// OS user to run pg_dump as (via `runuser`).
    pub run_as: Option<&'a str>,
    /// Output dump file.
    pub out: &'a Path,
}

/// `pg_dump -Fc -f <out> [-U user] [-h host] [-p port] <db>` — custom-format
/// (self-compressing, sectioned) dump. The artifact is the portable form;
/// restore with `pg_restore`.
pub fn pg_dump(cfg: &PgDumpConfig) -> Result<u64> {
    let mut args: Vec<String> = vec!["-Fc".into(), "-f".into(), cfg.out.to_string_lossy().to_string()];
    if let Some(u) = cfg.user {
        args.push("-U".into());
        args.push(u.into());
    }
    if let Some(h) = cfg.host {
        args.push("-h".into());
        args.push(h.into());
    }
    if let Some(p) = cfg.port {
        args.push("-p".into());
        args.push(p.to_string());
    }
    args.push(cfg.database.into());

    let (bin, pre) = as_user("pg_dump", cfg.run_as);
    let o = Command::new(&bin)
        .args(&pre)
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("failed to spawn pg_dump (database {})", cfg.database))?;
    if !o.status.success() {
        let _ = std::fs::remove_file(cfg.out);
        bail!(
            "`pg_dump {}` failed ({}): {}",
            cfg.database,
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    let size = std::fs::metadata(cfg.out).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        let _ = std::fs::remove_file(cfg.out);
        bail!("pg_dump produced an empty dump (database {})", cfg.database);
    }
    Ok(size)
}

pub struct PodmanSaveConfig<'a> {
    pub images: &'a [String],
    /// Commit a live container to `tag` first, then save that tag too.
    pub commit: Option<&'a PodmanCommitSpec>,
    /// OS user to run podman as (via `runuser`).
    pub run_as: Option<&'a str>,
    pub out: &'a Path,
}

/// Container image spec for [`podman_save`].
pub struct PodmanCommitSpec {
    pub container: String,
    pub tag: String,
}

/// Optional `podman commit <container> <tag>` (consistent CoW state of a
/// live container — the legacy script's quadlet pattern), then
/// `podman save -o <out> <images…>`. Always `-o` (saving to stdout is
/// unreliable: progress text can leak into the tar). Returns the file size.
pub fn podman_save(cfg: &PodmanSaveConfig) -> Result<u64> {
    let mut to_save: Vec<String> = cfg.images.to_vec();
    if let Some(c) = cfg.commit {
        if !to_save.iter().any(|i| i == &c.tag) {
            to_save.push(c.tag.clone());
        }
        let (bin, pre) = as_user("podman", cfg.run_as);
        let o = Command::new(&bin)
            .args(&pre)
            .args(["commit", &c.container, &c.tag])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("failed to spawn podman commit {}", c.container))?;
        if !o.status.success() {
            bail!(
                "`podman commit {} {}` failed ({}): {}",
                c.container,
                c.tag,
                o.status.code().map(|c| c.to_string()).unwrap_or_default(),
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
    }
    if to_save.is_empty() {
        bail!("podman_save: nothing to save (no images and no commit)");
    }
    let (bin, pre) = as_user("podman", cfg.run_as);
    let mut cmd = Command::new(&bin);
    cmd.args(&pre).arg("save").arg("-o").arg(cfg.out);
    for i in &to_save {
        cmd.arg(i);
    }
    let o = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| "failed to spawn podman save")?;
    if !o.status.success() {
        let _ = std::fs::remove_file(cfg.out);
        bail!(
            "`podman save {}` failed ({}): {}",
            to_save.join(", "),
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    let size = std::fs::metadata(cfg.out).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        let _ = std::fs::remove_file(cfg.out);
        bail!(
            "podman save wrote no data to {} (image missing in that user's store, or the user cannot create files in the destination dir)",
            cfg.out.display()
        );
    }
    Ok(size)
}

/// One row of `systemctl list-unit-files`.
#[derive(Debug, Clone, Serialize)]
pub struct UnitFile {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub state: String,
}

#[derive(Debug, Serialize)]
struct SystemdStateDoc {
    format: String,
    captured_utc: String,
    units: Vec<UnitFile>,
}

/// `systemctl list-unit-files` → YAML artifact (unit, type, state) for
/// bare-metal restore: on the fresh system, `systemctl enable` the enabled
/// units and `systemctl mask` the masked ones. Returns the file size.
pub fn systemd_state(out: &Path) -> Result<u64> {
    let o = Command::new("systemctl")
        .args(["list-unit-files", "--no-legend", "--no-pager"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn systemctl list-unit-files")?;
    if !o.status.success() {
        bail!(
            "`systemctl list-unit-files` failed ({}): {}",
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    let mut units = Vec::new();
    for line in String::from_utf8_lossy(&o.stdout).lines() {
        let mut it = line.split_whitespace();
        let (Some(name), Some(ty), Some(state)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        units.push(UnitFile {
            name: name.into(),
            ty: ty.into(),
            state: state.into(),
        });
    }
    if units.is_empty() {
        bail!("systemctl list-unit-files returned no units — cannot capture systemd state");
    }
    let doc = SystemdStateDoc {
        format: "keel/systemd-state/1".into(),
        captured_utc: ts_utc(),
        units,
    };
    let text = serde_yaml::to_string(&doc).context("serializing systemd state")?;
    std::fs::write(out, text.as_bytes())
        .with_context(|| format!("writing systemd state to {}", out.display()))?;
    let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    Ok(size)
}

fn stderr_text(h: &mut std::process::ChildStderr) -> String {
    use std::io::Read as _;
    let mut b = Vec::new();
    let _ = h.read_to_end(&mut b);
    String::from_utf8_lossy(&b).into_owned()
}

// ---------------------------------------------------------------------------
// Phase 5: bare-metal capture — GPT layout, EFI NVRAM, credentials
// ---------------------------------------------------------------------------

/// Baseline credential files, relative to `/` (always captured when present;
/// absent baseline entries are recorded, not fatal).
pub const CREDS_BASELINE: [&str; 6] = [
    "etc/shadow",
    "etc/shadow-",
    "etc/gshadow",
    "etc/gshadow-",
    "etc/sudoers.d",
    "etc/machine-id",
];

/// One partition of the captured disk (partition-info artifact).
#[derive(Debug, Clone, Serialize)]
pub struct PartInfo {
    pub num: u32,
    /// First sector.
    pub start: u64,
    /// Length in sectors.
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    /// `vfat`, `btrfs`, `ext4`, … ("" when unknown — e.g. raw/swap).
    pub fstype: String,
    /// Role derived from live mounts: `efi`, `boot`, `root`, `home`, `swap`,
    /// the raw mountpoint for anything else, or "" when unmounted.
    pub role: String,
}

#[derive(Debug, Serialize)]
struct PartitionInfoDoc {
    format: String,
    captured_utc: String,
    disk: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    sector_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    partitions: Vec<PartInfo>,
    /// Swap devices active at capture time (e.g. `/dev/nvme0n1p3` or a file).
    swaps: Vec<String>,
}

fn sys_str(path: &str) -> Option<String> {
    Some(std::fs::read_to_string(path).ok()?.trim().to_string())
}

/// Run a small read-only helper, returning trimmed stdout on success.
/// Run a command, return its (trimmed) stdout as a single value — the
/// first non-empty line. Used for single-value queries like
/// `findmnt -no FSTYPE <dev>` (one line per mountpoint; the first wins).
fn cmd_out(prog: &str, args: &[&str]) -> Option<String> {
    std::process::Command::new(prog)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| {
            s.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(String::from)
        })
}

/// Parse one /proc/self/mountinfo line into (major:minor, mountpoint).
/// Pure so it is unit-testable; `None` for malformed lines.
/// Parse one /proc/self/mountinfo line → (devpair, mountpoint, source devname).
///
/// The source device (e.g. `nvme0n1p3`) is the second field after the ` - `
/// separator. btrfs subvolume mounts report a pseudo devpair (like `0:38`)
/// that cannot be resolved through /sys/dev/block — the source field is the
/// reliable device identity, so prefer it over devpair resolution.
pub fn parse_mountinfo_line(line: &str) -> Option<(String, String, String)> {
    let (head, rest) = line.split_once(" - ").unwrap_or((line, ""));
    let fields: Vec<&str> = head.split_whitespace().collect();
    if fields.len() < 5 {
        return None;
    }
    let tfields: Vec<&str> = rest.split_whitespace().collect();
    let source = tfields.get(1).copied().unwrap_or("");
    let devname = source.strip_prefix("/dev/").unwrap_or(source).to_string();
    Some((fields[2].to_string(), fields[4].to_string(), devname))
}

/// Map of block device name (`nvme0n1p2`) → mountpoint, from mountinfo.
pub fn mountpoints() -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return out;
    };
    for line in text.lines() {
        let Some((devpair, mp, devname)) = parse_mountinfo_line(line) else {
            continue;
        };
        let name = if devname.is_empty() {
            // No source in the line (tmpfs, …) — resolve the devpair via sysfs.
            let link = std::path::Path::new("/sys/dev/block").join(&devpair);
            std::fs::canonicalize(&link)
                .ok()
                .and_then(|t| t.file_name().and_then(|n| n.to_str().map(String::from)))
                .unwrap_or_default()
        } else {
            devname
        };
        if name.is_empty() {
            continue;
        }
        // A device may host several mounts (btrfs subvolumes: / and /home).
        // The root mount is the one that matters for role detection.
        if mp == "/" || !out.contains_key(&name) {
            out.insert(name, mp);
        }
    }
    out
}

/// Active swap devices (first field of /proc/swaps), files included.
pub fn swap_devices() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string("/proc/swaps") else {
        return Vec::new();
    };
    text.lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// Build the partition-info document for a whole disk, joining live mounts
/// and swap onto each partition (all reads are /sys + /proc — no mounts,
/// no probing).
pub fn partition_info(disk: &str) -> Result<PartitionInfoDoc> {
    partition_info_at(
        &std::path::PathBuf::from(format!("/sys/block/{disk}")),
        disk,
    )
}

/// Testable core of [`partition_info`]: same, but with the sysfs base
/// (`/sys/block/<disk>`) injected.
pub fn partition_info_at(base: &std::path::Path, disk: &str) -> Result<PartitionInfoDoc> {
    let base = base.to_string_lossy().into_owned();
    if !Path::new(&base).is_dir() {
        bail!("{base} not found — is '{disk}' a whole disk on this host?");
    }
    let mounts = mountpoints();
    let swaps = swap_devices();
    let sector_size = sys_str(&format!("{base}/queue/logical_block_size"))
        .or_else(|| sys_str(&format!("{base}/queue/physical_block_size")))
        .and_then(|s| s.parse().ok());
    let size_bytes = sys_str(&format!("{base}/size"))
        .and_then(|s| s.parse().ok())
        .map(|sectors: u64| sectors.saturating_mul(sector_size.unwrap_or(512)));

    let mut parts: Vec<(u32, String)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&base) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            // /sys/block/<disk>/ entries are the FULL device names:
            // nvme0n1p1… for NVMe, sda1… for legacy.
            let Some(suffix) = n.strip_prefix(disk) else {
                continue;
            };
            let digits = suffix.strip_prefix('p').unwrap_or(suffix);
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                parts.push((digits.parse().unwrap_or(0), n));
            }
        }
    }
    parts.sort_by_key(|(num, _)| *num);

    let mut partitions = Vec::new();
    for (num, name) in parts {
        let p = format!("{base}/{name}");
        let devname = name.clone();
        let mut fstype = std::fs::canonicalize(Path::new(&p).join("fs/type"))
            .ok()
            .and_then(|t| t.file_name().map(|f| f.to_string_lossy().into_owned()))
            .unwrap_or_default();
        // Many kernels don't expose fs/ at all — fall back to findmnt
        // (mounted partitions, no root needed), then blkid (probes the
        // superblock, needs root).
        if fstype.is_empty() {
            let dev = format!("/dev/{devname}");
            fstype = cmd_out("findmnt", &["-no", "FSTYPE", &dev])
                .or_else(|| cmd_out("blkid", &["-o", "value", "-s", "FSTYPE", &dev]))
                .unwrap_or_default();
        }
        let role = if fstype.is_empty() && swaps.iter().any(|s| crate::detect::disk_of(s) == devname || s == &devname || s == &format!("/dev/{devname}")) {
            "swap".to_string()
        } else if let Some(mp) = mounts.get(&devname) {
            match mp.as_str() {
                "/" => "root".to_string(),
                "/boot/efi" | "/efi" => "efi".to_string(),
                "/boot" => "boot".to_string(),
                "/home" => "home".to_string(),
                other => other.to_string(),
            }
        } else if swaps.iter().any(|s| s == &devname || s == &format!("/dev/{devname}")) {
            "swap".to_string()
        } else {
            String::new()
        };
        partitions.push(PartInfo {
            num,
            start: sys_str(&format!("{p}/start")).and_then(|s| s.parse().ok()).unwrap_or(0),
            size: sys_str(&format!("{p}/size")).and_then(|s| s.parse().ok()).unwrap_or(0),
            uuid: sys_str(&format!("{p}/uuid")),
            fstype,
            role,
        });
    }

    Ok(PartitionInfoDoc {
        format: "keel/partition-info/1".into(),
        captured_utc: ts_utc(),
        disk: disk.to_string(),
        sector_size,
        size_bytes,
        partitions,
        swaps,
    })
}

/// Normalize a disk reference (`nvme0n1`, `/dev/nvme0n1`) to a bare name.
pub fn disk_name(dev: &str) -> String {
    dev.trim().trim_start_matches("/dev/").trim().to_string()
}

/// `sfdisk -d <disk>` → raw layout text + partition-info YAML sidecar.
/// Both files are plain text, safe to diff, and are what the generated
/// RESTORE.sh replays onto the target disk. Returns the size of the sfdisk dump.
pub fn gpt(disk: &str, gpt_out: &Path, info_out: &Path) -> Result<u64> {
    let disk = disk_name(disk);
    if disk.is_empty() {
        bail!("gpt: empty disk name");
    }
    let devpath = format!("/dev/{disk}");
    if !Path::new(&devpath).exists() {
        bail!("gpt: {devpath} does not exist on this host");
    }
    let o = Command::new("sfdisk")
        .args(["-d", &devpath])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn sfdisk")?;
    if !o.status.success() {
        bail!(
            "`sfdisk -d {devpath}` failed ({}): {}",
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
    if stdout.trim().is_empty() {
        bail!("`sfdisk -d {devpath}` produced no output (no partition table?)");
    }
    std::fs::write(gpt_out, stdout.as_bytes())
        .with_context(|| format!("writing GPT dump to {}", gpt_out.display()))?;

    let info = partition_info(&disk)?;
    let yaml = serde_yaml::to_string(&info).context("serializing partition info")?;
    std::fs::write(info_out, yaml.as_bytes())
        .with_context(|| format!("writing partition info to {}", info_out.display()))?;

    let size = std::fs::metadata(gpt_out).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        let _ = std::fs::remove_file(gpt_out);
        bail!("gpt dump is empty: {}", gpt_out.display());
    }
    Ok(size)
}

/// `efibootmgr -v` → NVRAM boot variables text. Returns the file size.
pub fn efi_nvram(out: &Path) -> Result<u64> {
    let o = Command::new("efibootmgr")
        .arg("-v")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to spawn efibootmgr (efibootmgr package missing?)")?;
    let stdout = String::from_utf8_lossy(&o.stdout).into_owned();
    if !o.status.success() && stdout.trim().is_empty() {
        bail!(
            "`efibootmgr -v` failed ({}): {}",
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    if stdout.trim().is_empty() {
        bail!("`efibootmgr -v` produced no output (no UEFI firmware or no variables readable)");
    }
    let mut text = String::new();
    text.push_str("# efibootmgr -v — NVRAM boot variables (captured by keel)\n");
    text.push_str(&stdout);
    if !stdout.ends_with('\n') {
        text.push('\n');
    }
    let warn_lossy = String::from_utf8_lossy(&o.stderr);
    let warn = warn_lossy.trim();
    if !warn.is_empty() {
        text.push_str("\n# efibootmgr stderr:\n#");
        for l in warn.lines() {
            text.push_str(" ");
            text.push_str(l);
            text.push('\n');
        }
    }
    std::fs::write(out, text.as_bytes())
        .with_context(|| format!("writing EFI NVRAM to {}", out.display()))?;
    Ok(std::fs::metadata(out).map(|m| m.len()).unwrap_or(0))
}

/// Credentials snapshot: baseline set (plus explicit `include` extras)
/// copied as *flat files* into `dir` (tar preserves permissions and
/// ownership; the packager methods then archive `dir` like any capture).
/// Baseline files that are absent are recorded in `missing`; explicit
/// include paths that do not exist are an error (typo guard).
/// Returns (bytes captured, present, missing).
pub fn creds(include: &[PathBuf], dir: &Path) -> Result<(u64, Vec<String>, Vec<String>)> {
    let mut present: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut paths: Vec<String> = Vec::new();
    for b in CREDS_BASELINE {
        if Path::new("/").join(b).exists() {
            present.push(b.to_string());
            paths.push(b.to_string());
        } else {
            missing.push(b.to_string());
        }
    }
    for inc in include {
        if !inc.is_absolute() {
            bail!("creds: include path must be absolute (got {})", inc.display());
        }
        let rel = inc.strip_prefix("/").map(|r| r.to_string_lossy().into_owned()).unwrap_or_default();
        if rel.is_empty() {
            bail!("creds: refusing to snapshot / itself");
        }
        if !Path::new(inc).exists() {
            bail!("creds: explicitly included path does not exist: {} (typo guard)", inc.display());
        }
        if !present.iter().any(|p| p == &rel) && !paths.iter().any(|p| p == &rel) {
            present.push(rel.clone());
            paths.push(rel);
        }
    }
    if paths.is_empty() {
        bail!(
            "creds: nothing to snapshot — none of the baseline files {} are present (and no include: extras)",
            CREDS_BASELINE.join(", ")
        );
    }

    // tar --numeric-owner -C / <paths…>  |  tar -x --numeric-owner -C dir
    let mut targs: Vec<String> = vec![
        "-c".to_string(),
        "--numeric-owner".to_string(),
        "-C".to_string(),
        "/".to_string(),
    ];
    targs.extend(paths.iter().cloned());
    let mut tar_c = Command::new("tar")
        .args(&targs)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn `tar` (creds)")?;
    let mut tar_x = Command::new("tar")
        .args(["-x", "--numeric-owner", "-C"])
        .arg(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn `tar` (creds extract)")?;
    let mut t_out = tar_c.stdout.take().expect("stdout piped");
    let mut x_in = tar_x.stdin.take().expect("stdin piped");
    let pump: Result<(), String> = {
        let mut buf = [0u8; 1 << 16];
        loop {
            match t_out.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if x_in.write_all(&buf[..n]).is_err() {
                        break Err("extract pipe broken (extractor exited?)".to_string());
                    }
                }
                Err(e) => break Err(format!("tar read: {e}")),
            }
        }
    };
    drop(x_in);
    if let Err(pe) = pump {
        bail!("creds copy pipe failed: {pe}");
    }
    let mut t_c_err = tar_c.stderr.take().expect("stderr piped");
    let mut t_x_err = tar_x.stderr.take().expect("stderr piped");
    let t_res = tar_c.wait().context("waiting for tar (creds)")?;
    let x_res = tar_x.wait().context("waiting for tar (creds extract)")?;
    if !t_res.success() {
        bail!(
            "creds tar failed ({}): {}",
            t_res.code().map(|c| c.to_string()).unwrap_or_default(),
            stderr_text(&mut t_c_err).trim()
        );
    }
    if !x_res.success() {
        bail!(
            "creds extract failed ({}): {}",
            x_res.code().map(|c| c.to_string()).unwrap_or_default(),
            stderr_text(&mut t_x_err).trim()
        );
    }

    let mut size: u64 = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(p) = stack.pop() {
        for e in std::fs::read_dir(&p).with_context(|| format!("scanning {}", p.display()))? {
            let e = e.with_context(|| format!("scanning {}", p.display()))?;
            let ft = e.file_type().with_context(|| format!("scanning {}", p.display()))?;
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                size += e.metadata().with_context(|| format!("stat {}", e.path().display()))?.len();
            }
        }
    }
    if size == 0 {
        bail!("creds capture is empty (permission problem in source files?)");
    }
    Ok((size, present, missing))
}

/// Human-readable bytes (binary).
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Truncate `s` to at most `max` chars (char-boundary safe), adding `…`.
pub fn trunc(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(name_for(Path::new("/")), "rootfs");
        assert_eq!(name_for(Path::new("/home")), "home");
        assert_eq!(name_for(Path::new("/var/lib/portables")), "var_lib_portables");
    }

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

    #[test]
    fn civil_date() {
        // 1970-01-01 00:00:00 UTC
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        // 2026-01-01 00:00:00 UTC = 20454 days
        assert_eq!(civil(20454 * 86400), (2026, 1, 1, 0, 0, 0));
        // 2026-01-01 13:45:07 UTC
        assert_eq!(civil(20454 * 86400 + 13 * 3600 + 45 * 60 + 7), (2026, 1, 1, 13, 45, 7));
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
                name: "keel-test",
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

    #[test]
    fn as_user_no_run_as_is_plain() {
        let (bin, args) = as_user("podman", None);
        assert_eq!(bin, "podman");
        assert!(args.is_empty());
    }

    #[test]
    fn as_user_run_as_prefers_user_session() {
        let (bin, args) = as_user("podman", Some("kyo"));
        if crate::detect::which("machinectl").is_some()
            && crate::detect::which("podman").is_some()
        {
            // machinectl demands an absolute binary path and shells into the
            // target user's own session (their slice/cgroup).
            assert_eq!(
                bin,
                crate::detect::which("machinectl").unwrap()
            );
            assert_eq!(
                args,
                vec![
                    "shell".to_string(),
                    "kyo@".to_string(),
                    "--".to_string(),
                    crate::detect::which("podman").unwrap(),
                ]
            );
        } else {
            assert_eq!(bin, "runuser");
            assert!(args.contains(&"kyo".to_string()));
        }
    }

    #[test]
    fn parse_mountinfo_line_cases() {
        // real-world shaped line (Fedora btrfs root):
        //   36 35 253:5 / / btrfs rw,relatime,ssd,space_cache,subvolid=253,subvol=/... 0 0
        let line = "36 35 253:5 / / btrfs rw,relatime,ssd 0 0";
        let (dev, mp, src) = parse_mountinfo_line(line).expect("should parse");
        assert_eq!(dev, "253:5");
        assert_eq!(mp, "/");
        assert_eq!(src, ""); // no " - " separator in this synthetic line
        let line2 = "120 119 259:1 / /boot/efi - vfat /dev/nvme0n1p1 rw";
        let (dev2, mp2, src2) = parse_mountinfo_line(line2).expect("should parse");
        assert_eq!(dev2, "259:1");
        assert_eq!(mp2, "/boot/efi");
        assert_eq!(src2, "nvme0n1p1");
        // btrfs subvolume mount: pseudo devpair, but the source names the device
        let line3 = "46 1 0:38 /home /home rw,relatime shared:154 - btrfs /dev/nvme0n1p3 rw,subvol=/home";
        let (dev3, mp3, src3) = parse_mountinfo_line(line3).expect("should parse");
        assert_eq!(dev3, "0:38");
        assert_eq!(mp3, "/home");
        assert_eq!(src3, "nvme0n1p3");
        // malformed (too few fields)
        assert!(parse_mountinfo_line("1 2 3").is_none());
    }

    #[test]
    fn date_local_format() {
        let d = date_local();
        assert_eq!(d.len(), 10, "YYYY-MM-DD, got {d}");
        assert_eq!(d.chars().filter(|c| *c == '-').count(), 2);
        let y: i64 = d[..4].parse().unwrap();
        assert!((2024..2035).contains(&y), "sane year, got {d}");
    }

    #[test]
    fn partition_info_live_btrfs_subvolumes() {
        // Real-host regression: btrfs subvolume mounts report a pseudo
        // devpair (0:38) in mountinfo — device identity must come from the
        // source field, and fstype from findmnt when sysfs fs/ is absent.
        //
        if crate::detect::running_in_container() {
            eprintln!("skipping: live host test (inside a container)");
            return;
        }
        // Target the disk that actually holds `/` (the same auto-detect keel
        // uses for the gpt source) — NVMe device names are NOT stable across
        // reboots, so a hardcoded name goes stale (nvme0n1 ↔ nvme1n1 swap,
        // observed 2026-11-28).
        let Some(disk) = crate::detect::disk_for_mountpoint("/") else {
            eprintln!("skipping: could not detect the disk holding /");
            return;
        };
        let info = partition_info(&disk).expect("parse real layout");
        let root_part = info
            .partitions
            .iter()
            .find(|p| p.role == "root")
            .expect("a partition mounted at / must exist");
        assert_eq!(root_part.fstype, "btrfs", "findmnt fallback must fill fstype");
    }

    #[test]
    fn disk_name_normalizes() {
        assert_eq!(disk_name("nvme0n1"), "nvme0n1");
        assert_eq!(disk_name("/dev/nvme0n1"), "nvme0n1");
        assert_eq!(disk_name("  /dev/sda  "), "sda");
        assert_eq!(disk_name(""), "");
    }

    #[test]
    fn creds_baseline_is_stable() {
        assert!(CREDS_BASELINE.contains(&"etc/shadow"));
        assert!(CREDS_BASELINE.contains(&"etc/sudoers.d"));
        assert!(CREDS_BASELINE.contains(&"etc/machine-id"));
    }

    /// Regression: /sys/block/<nvme>/ entries are FULL names (nvme0n1p1…),
    /// not bare "p1". The old code matched none of them → `partitions: []`
    /// → restore couldn't find a root partition on any NVMe host.
    #[test]
    fn partition_info_nvme_full_names() {
        use std::fs;
        let base = std::env::temp_dir().join(format!("keel-pinfo-nvme-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("nvme0n1");
        let mk = |part: &str, fstype: &str| {
            let d = root.join(part);
            fs::create_dir_all(d.join("fs")).unwrap();
            let target = base.join(fstype);
            fs::write(&target, b"").unwrap();
            let _ = fs::remove_file(d.join("fs/type"));
            std::os::unix::fs::symlink(&target, d.join("fs/type")).unwrap();
            fs::write(d.join("start"), b"2048").unwrap();
            fs::write(d.join("size"), b"1048576").unwrap();
            fs::write(d.join("uuid"), format!("uuid-{part}")).unwrap();
        };
        mk("nvme0n1p1", "vfat");
        mk("nvme0n1p2", "ext4");
        mk("nvme0n1p3", "btrfs");
        fs::write(root.join("size"), b"1953525168").unwrap();
        fs::create_dir_all(root.join("queue")).unwrap();
        fs::write(root.join("queue/logical_block_size"), b"512").unwrap();

        let doc = partition_info_at(&base.join("nvme0n1"), "nvme0n1").expect("should parse");
        let _ = fs::remove_dir_all(&base);

        assert_eq!(doc.partitions.len(), 3, "all three NVMe partitions must be found: {:?}", doc.partitions);
        assert_eq!(doc.partitions[0].num, 1);
        assert_eq!(doc.partitions[2].num, 3);
        assert_eq!(doc.partitions[0].fstype, "vfat");
        assert_eq!(doc.partitions[2].fstype, "btrfs");
        assert_eq!(doc.partitions[0].start, 2048);
        assert_eq!(doc.partitions[0].size, 1048576);
        assert_eq!(doc.sector_size, Some(512));
    }

    #[test]
    fn snapshot_dest_is_sibling_on_source_filesystem() {
        // Regression: snapshots were hardcoded at `/.keel-*` on the ROOT fs.
        // A source on another btrfs filesystem (e.g. /mnt/data on a separate
        // disk) then failed with EXDEV "Invalid cross-device link" — btrfs
        // requires snapshot destination and source on the SAME filesystem.
        // Sibling placement keeps that invariant for any mount point.
        use std::path::{Path, PathBuf};
        let d = snapshot_dest(Path::new("/mnt/data/keel-smoke/src"), "src", "TS");
        assert_eq!(d, PathBuf::from("/mnt/data/keel-smoke/.keel-src-TS"));
        // Root-fs sources keep the historical location.
        let d = snapshot_dest(Path::new("/home"), "home", "TS");
        assert_eq!(d, PathBuf::from("/.keel-home-TS"));
        // Nested subvolume: parent sits inside the source — still same fs,
        // and the send loop snapshots each target just before its own send
        // (ancestors first), so it never pollutes the parent's stream.
        let d = snapshot_dest(Path::new("/mnt/data/x/nested"), "nested", "TS");
        assert_eq!(d, PathBuf::from("/mnt/data/x/.keel-nested-TS"));
        // `/` has no usable parent → fall back to root, as before.
        let d = snapshot_dest(Path::new("/"), "root", "TS");
        assert_eq!(d, PathBuf::from("/.keel-root-TS"));
    }
}
