//! btrfs-send flow: CoW snapshot, `btrfs send`, zstd compression, stream file.
//! Progress is real: raw bytes are counted in the pipe; SnapGuard removes the
//! snapshots again when the run ends (or fails).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};

use super::proc::stderr_text;
use super::stream::SentStream;
use super::time::name_for;

/// Deletes its snapshots on drop — on any exit path (success, error, panic,
/// early Ctrl-C). Call `consume()` on success to keep the cleanup list empty
/// (the stream is self-contained; the anchor snapshot is no longer needed).
pub(crate) struct SnapGuard(Vec<PathBuf>);

impl SnapGuard {
    pub fn new() -> Self {
        Self(Vec::new())
    }
    pub fn add(&mut self, p: PathBuf) {
        self.0.push(p.clone());
        // #13: also register in the global registry so the SIGINT handler
        // (engine::cleanup) can delete it even though Drop never runs on a
        // signal-style death.
        super::cleanup::track(p);
    }
    /// Drop all tracked snapshots (idempotent).
    pub(crate) fn consume(&mut self) {
        for s in self.0.drain(..) {
            let _ = Command::new("btrfs").args(["subvolume", "delete"]).arg(&s).output();
            super::cleanup::untrack(&s);
        }
    }
}

impl Drop for SnapGuard {
    fn drop(&mut self) {
        self.consume();
    }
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
    //
    // STABLE name per source — no timestamp. borg's files cache is keyed by
    // the ABSOLUTE PATH of every file (`path_hash = key.id_hash(cwd + path)`,
    // borg 1.4.5 archive.py), so a fresh `.keel-<name>-<ts>` path each run
    // meant a 100 % cache miss: borg re-read, re-chunked and re-hashed the
    // whole tree on every run (field-tested 2026-12-17: same-path warm create
    // = 0.01 s borg-duration, fresh-path warm create = 0.26 s on 200 MB —
    // the "borg is slow / caching doesn't work" field bug). Runs are
    // serialized by /run/keel-run.lock, the startup sweep
    // (engine::cleanup) deletes leftover `.keel-*` snapshots before the run,
    // and the defensive delete below covers anything the sweep missed — so
    // the stable path is always free at snapshot time.
    let snap = snapshot_dest(source, &name);
    if snap.exists() {
        let _ = Command::new("btrfs")
            .args(["subvolume", "delete"])
            .arg(&snap)
            .output();
    }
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
/// parent directory, with a STABLE name (no timestamp — see [`snapshot`]:
/// borg's files cache is keyed by absolute file path). The kernel rejects
/// cross-device snapshots (EXDEV), so the destination MUST share the source's
/// filesystem — a sibling always does. `/home` → `/.keel-home`;
/// `/mnt/data/x` → `/mnt/data/.keel-x`; `/` (no usable parent) → `/.keel-…`
/// at the root, as before.
fn snapshot_dest(source: &Path, name: &str) -> PathBuf {
    let parent = source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("/"));
    parent.join(format!(".keel-{name}"))
}

pub(crate) struct SendStreamConfig<'a> {
    /// Snapshot to send (created with [`snapshot`]).
    pub snapshot: &'a Path,
    pub out: &'a Path,
    pub zstd_level: u8,
    /// `None` → `-T0` (auto).
    pub zstd_threads: Option<usize>,
    /// raw_bytes, compressed_so_far
    pub(crate) on_progress: &'a dyn Fn(u64, u64),
}

/// `btrfs send <snapshot> | zstd` → stream file. No snapshot management:
/// the caller keeps the anchor snapshot alive for as long as it wants (e.g.
/// while a borg archive of the same snapshot runs) and deletes it afterwards.
pub(crate) fn send_stream(cfg: &SendStreamConfig) -> Result<SentStream> {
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
    super::cleanup::register_child(zstd.id());

    // 3) Sender: btrfs send <snapshot> → stdout.
    let mut sender = Command::new("btrfs")
        .args(["send"])
        .arg(&snap)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn `btrfs send`")?;
    super::cleanup::register_child(sender.id());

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
        snapshot: snap,
        raw_bytes: raw_total,
        size_bytes: size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_dest_is_sibling_on_source_filesystem() {
        // Regression: snapshots were hardcoded at `/.keel-*` on the ROOT fs.
        // A source on another btrfs filesystem (e.g. /mnt/data on a separate
        // disk) then failed with EXDEV "Invalid cross-device link" — btrfs
        // requires snapshot destination and source on the SAME filesystem.
        // Sibling placement keeps that invariant for any mount point.
        use std::path::{Path, PathBuf};
        let d = snapshot_dest(Path::new("/mnt/data/keel-smoke/src"), "src");
        assert_eq!(d, PathBuf::from("/mnt/data/keel-smoke/.keel-src"));
        // Root-fs sources keep the historical location.
        let d = snapshot_dest(Path::new("/home"), "home");
        assert_eq!(d, PathBuf::from("/.keel-home"));
        // Nested subvolume: parent sits inside the source — still same fs,
        // and the send loop snapshots each target just before its own send
        // (ancestors first), so it never pollutes the parent's stream.
        let d = snapshot_dest(Path::new("/mnt/data/x/nested"), "nested");
        assert_eq!(d, PathBuf::from("/mnt/data/x/.keel-nested"));
        // `/` has no usable parent → fall back to root, as before.
        let d = snapshot_dest(Path::new("/"), "root");
        assert_eq!(d, PathBuf::from("/.keel-root"));
        // Stable names (no timestamp suffix): borg's files cache is keyed by
        // absolute file path — a fresh path per run would miss the cache
        // every run (field bug, 2026-12-17). The names above carry no `-<ts>`
        // part: exactly `.keel-<name>`, nothing appended.
        let s = d.to_string_lossy().to_string();
        assert!(s.rsplit('-').next().map(|tail| tail.parse::<u64>().is_err()).unwrap_or(false));
    }
}
