//! Shared pipeline types: the event stream (RunEvent + sink), method
//! kinds, and the plan document the run consumes.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::profile::SourceSpec;

/// Events emitted by the pipeline (CLI prints + bars, TUI renders).
/// Serde: the TUI's elevated run (#11) consumes `keel run --json-events`
/// as a child process and parses these back off stdout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RunEvent {
    /// Free-form info line.
    Note(String),
    /// Destination verdict.
    Destination(String),
    /// Day directory in use.
    DayDir(String),
    /// Upfront sizing pass (field-test 2026-12-17 Bug#1): BEFORE the first
    /// capture, every source × method gets size-estimated so the RUN TOTAL
    /// bar shows the WHOLE run's estimate from the start. One event per
    /// source as its estimate lands (`done`/`total` = sources sized so
    /// far). UI feedback so the sizing pass does not look frozen.
    Sizing {
        done: usize,
        total: usize,
    },
    /// One source/method is starting.
    SourceStart {
        idx: usize,
        label: String,
        engine: String,
        out_rel: String,
    },
    /// Progress for a stream method: raw bytes streamed, compressed written.
    /// `raw` is CUMULATIVE across a source's streams (base + nested): each
    /// stream reports from 0, the pipeline adds the offset before emitting.
    Progress { idx: usize, raw: u64, written: u64 },
    /// Estimated total raw bytes for ALL streams of this source (base tree +
    /// nested subvolume streams + every packaging method). `None` → the bar
    /// stays count-up. Feeds both the per-source bar and the run-total bar
    /// (keel #9): the run total weights each source by this estimate, so
    /// bigger tasks claim more of the bar. Since the upfront sizing pass
    /// (Bug#1, 2026-12-17) EVERY source's SourceTotal is emitted before the
    /// first capture — the run-total denominator is the whole run's estimate
    /// from the start, not a per-source accumulation.
    SourceTotal { idx: usize, total: Option<u64> },
    /// One method finished OK. Fires once PER stream — multi-subvolume
    /// sources emit it several times; the bar completes on SourceDone.
    SourceOk { idx: usize, engine: String, note: String },
    /// One source/method failed.
    SourceFail { idx: usize, err: String },
    /// Every stream of this source finished (ok or failed) — the progress
    /// bar for `idx` can complete now. `raw`/`written` are the bytes the
    /// source's OK streams actually moved (failed streams contribute 0):
    /// the run-total bar counts them toward its numerator (keel #9).
    SourceDone { idx: usize, raw: u64, written: u64 },
    /// Manifest file written.
    Manifest(String),
    /// Retention applied.
    Retained(String),
    /// Pipeline finished (success).
    Done,
}

/// Shared, thread-safe event sink (CLI handler / TUI state updater).
pub type EventArc = Arc<Mutex<dyn FnMut(&RunEvent) + Send>>;

/// Emit to the sink; a locked/hung UI must never wedge the backup.
pub fn emit(ev: &EventArc, e: &RunEvent) {
    if let Ok(mut f) = ev.lock() {
        f(e);
    }
}

/// One method for one source — a *packager*. Every source kind (trees,
/// pg_dump, podman_save, systemd_state, gpt, efi, creds) can use any subset
/// of these: the capture runs once, each method packages it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MethodKind {
    Btrfs,
    Borg,
    Tar,
    Squashfs,
    /// No packaging at all: the capture dir (plain files) IS the backup.
    /// Only meaningful for kind sources (gpt/efi/creds/…) whose capture is
    /// already a small, self-contained set of files.
    Plain,
}

#[derive(Debug, Clone)]
pub struct Method {
    pub kind: MethodKind,
    /// btrfs:    stream path relative to the day dir (`os/rootfs.zst`);
    /// tar:      archive relative to the day dir (`boot/boot.tar.zst`);
    /// squashfs: image relative to the day dir (`home/home.squashfs`);
    /// borg:     the archive name (no `::`).
    pub artifact: String,
}

#[derive(Debug, Clone)]
pub struct PlanItem {
    pub idx: usize,
    pub name: String,
    /// Display string (`/path`, `pg_dump database x`, `podman: img1, img2`, …).
    pub source: String,
    /// The tree path when the source is a tree (snapshot + tree engines read it);
    /// None for pg_dump / podman_save / systemd_state.
    pub tree: Option<PathBuf>,
    /// Exclude patterns (tree sources only).
    pub excludes: Vec<String>,
    /// The profile source spec (pg/podman params at run time).
    pub spec: SourceSpec,
    pub category: String,
    pub methods: Vec<Method>,
    /// B1 (Kyo 2026-12-22 offline field test): manifest `source:` override.
    /// The OFFLINE flow captures from a read-only mount, so `source`/`tree`
    /// carry the MOUNT path — but the manifest identity RESTORE.sh and the
    /// restore side key on is the LIVE path ("/" for the OS). Set by the
    /// offline mount+remap step; `None` = use `source` (the normal case).
    pub manifest_source: Option<String>,
    /// Manifest `subvol:` override — the filesystem-top-relative subvolume
    /// name for offline sources (resolved from the mount layout, where the
    /// live-path resolution in `run` would find the LIVE USB's subvolumes).
    /// `None` = resolve from `source` at run time (the normal case).
    pub manifest_subvol: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub profile_path: PathBuf,
    pub profile_name: String,
    pub destination: String,
    pub day_dir: PathBuf,
    pub items: Vec<PlanItem>,
    /// Inactive sources (`active: false`, Kyo 2026-12-14): display-only
    /// entries for the TUI plan-tab checkbox. NOT validated, no methods,
    /// never run — `items` is exactly what a run backs up.
    pub skipped: Vec<PlanItem>,
}
