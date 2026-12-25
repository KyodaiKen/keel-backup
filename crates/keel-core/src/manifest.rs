//! Run manifest: the on-disk receipt of one backup day.
//!
//! The manifest is generic by design — no machine-specific facts except what
//! the profile and runtime detection produced. It is what restore tooling
//! and human readers rely on.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::detect::hostname;
use crate::engine;
use crate::plan::Plan;
use crate::profile::Profile;

/// Normalize a borg repo path: strip trailing slashes.
///
/// Kyo field-test 2026-12-18: a profile written as `repo: /mnt/backup/borg-test/`
/// (trailing slash) baked into RESTORE.sh a `BORG_REPO` whose basename
/// derivation `${BORG_REPO##*/}` came out EMPTY — the mount-search then
/// matched `[ -d "$m/" ]` on the FIRST mount (`/`) and "found" `//`, so the
/// pre-wipe check passed and `borg extract` died with `Invalid location
/// format: "//::archive"` — after the disk was already wiped. Every consumer
/// of a repo path (capture manifest, script generator, native restore) runs
/// it through this. Never returns empty: `/` stays `/`.
pub(crate) fn clean_repo(s: &str) -> String {
    let t = s.trim().trim_end_matches('/');
    if t.is_empty() {
        s.trim().to_string()
    } else {
        t.to_string()
    }
}

/// One method result for a source (btrfs stream or borg archive).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct MethodEntry {
    /// Engine used: `btrfs-send` or `borg`.
    pub engine: String,
    /// Whether this method succeeded.
    pub ok: bool,
    /// Error text when `ok` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Snapshot the method read from (shared across the source's methods).
    pub snapshot: String,
    // --- btrfs-send ------------------------------------------------------
    /// Stream file, relative to the day dir (e.g. `os/rootfs.zst`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_rel: Option<String>,
    /// Raw bytes streamed by the engine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_bytes: Option<u64>,
    /// Compressed file size in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    // --- borg ------------------------------------------------------------
    /// Archive name (e.g. `feline-home-2026-11-23-21-58-00`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive: Option<String>,
    /// Repo the archive lives in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    // --- engine-specific -------------------------------------------------
    /// Engine-specific extras, stable string keys only (e.g. gpt: `info_rel`,
    /// `device`; creds: `present`, `missing`; podman-save: `run_as`, `images`;
    /// pg-dump: `database`). Empty when the engine has none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, String>,
}

/// One member device of a filesystem (a btrfs/zfs array lists all of its
/// members; a single-disk filesystem lists its one device).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct FsMember {
    /// Block device path, e.g. `/dev/nvme0n1`.
    pub device: String,
    /// Vendor serial, for provenance (None when unavailable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) serial: Option<String>,
}

/// Stable, filesystem-agnostic identity of the filesystem holding a source.
///
/// Device *names* (`nvme0n1`) are not stable across reboots; the filesystem
/// **UUID** is. This is the key restore tooling uses to map a backed-up
/// source onto a user-chosen target disk — including a blank one (restore from
/// scratch). It works for any Linux/BSD filesystem `findmnt` reports (ext4,
/// xfs, btrfs, f2fs, zfs, ufs, …); the btrfs-only fields (`members`,
/// `data_raid`, `meta_raid`) carry the array topology needed to rebuild a
/// scratch restore (e.g. a two-disk RAID0).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct FsIdentity {
    /// Filesystem type (`btrfs`, `ext4`, `xfs`, …).
    pub fstype: String,
    /// Filesystem UUID — the stable identity.
    pub uuid: String,
    /// Label, when set and discoverable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Member devices: all members for a btrfs/zfs array, the single device
    /// for a single-disk filesystem.
    pub(crate) members: Vec<FsMember>,
    /// btrfs data RAID level (`raid0`, `raid1`, `single`, `dup`, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) data_raid: Option<String>,
    /// btrfs metadata RAID level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) meta_raid: Option<String>,
}

/// One backed-up source.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SourceEntry {
    /// Stream name (e.g. `rootfs`, `home`).
    pub name: String,
    /// Source subvolume/directory on the live system.
    pub source: String,
    /// Category: `os` | `home` | `extra` (day-dir subdirectory).
    pub category: String,
    /// Source kind: `tree` | `pg_dump` | `podman_save` | `systemd_state`
    /// | `gpt` | `efi` | `creds`. (The *methods* are the packagers —
    /// btrfs-send / borg / tar / squashfs — and can be any subset of those
    /// for any kind.)
    pub kind: String,
    /// Stable filesystem identity of the source (UUID + members + btrfs
    /// topology). None for non-filesystem sources, or when resolution failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs: Option<FsIdentity>,
    /// Subvolume the source lives in, relative to the filesystem top (e.g.
    /// `root`, `home`). None = top-level or non-btrfs. Restore tooling uses
    /// this to place received streams under the name fstab's `subvol=`
    /// expects — a stream received under the wrong name silently breaks the
    /// first boot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subvol: Option<String>,
    /// Per-method results, in run order.
    pub methods: Vec<MethodEntry>,
}

/// The full receipt for one run.
#[derive(Debug, Serialize)]
pub(crate) struct RunManifest {
    /// Manifest format id.
    pub format: String,
    /// Hostname (short).
    pub host: String,
    /// UTC timestamp of completion.
    pub completed_utc: String,
    /// Profile file used.
    pub profile: String,
    /// Profile name.
    pub profile_name: String,
    /// Destination description.
    pub destination: String,
    /// Day directory (absolute).
    pub day_dir: String,
    /// True when every method of every source succeeded.
    pub complete: bool,
    /// Backed-up sources.
    pub entries: Vec<SourceEntry>,
    /// Restore hints (one per engine family present).
    pub(crate) restore_hint: String,
}

impl RunManifest {
    pub fn new(plan: &Plan, _profile: &Profile) -> Self {
        let mut hints: Vec<String> = Vec::new();
        if plan.items.iter().any(|i| i.methods.iter().any(|m| m.kind == crate::plan::MethodKind::Btrfs)) {
            hints.push("btrfs streams: `zstd -dc < day/.../os/rootfs.zst | btrfs receive /target` (target on a btrfs fs; creates /target/<source>)".into());
        }
        if plan.items.iter().any(|i| i.methods.iter().any(|m| m.kind == crate::plan::MethodKind::Tar)) {
            hints.push("tar archives: `zstd -dc < day/.../boot/boot.tar.zst | tar -x -C /target --xattrs` (--xattrs restores the stored SELinux labels; entries are stored tree-root-relative, e.g. ./efi/...)".into());
        }
        if plan.items.iter().any(|i| i.methods.iter().any(|m| m.kind == crate::plan::MethodKind::Borg)) {
            hints.push("borg archives: `cd /target && borg extract <repo>::<archive>` (extracts into the current directory; paths stored root-relative, e.g. home/kyo/...) or `borg mount <repo> /mnt/point` (read-only, all archives)".into());
        }
        if plan.items.iter().any(|i| matches!(i.spec, crate::profile::SourceSpec::Gpt { .. } | crate::profile::SourceSpec::Efi { .. } | crate::profile::SourceSpec::Creds { .. })) {
            hints.push("bare-metal set: run the generated RESTORE.sh in the day dir (wipe+layout+restore, or selective state recovery)".into());
        }
        Self {
            format: "keel/3".into(),
            host: hostname(),
            completed_utc: engine::ts_utc(),
            profile: plan.profile_path.display().to_string(),
            profile_name: plan.profile_name.clone(),
            destination: plan.destination.clone(),
            day_dir: plan.day_dir.display().to_string(),
            complete: false,
            entries: Vec::new(),
            restore_hint: hints.join("; "),
        }
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        let text = serde_yaml::to_string(self)
            .context("serializing manifest to YAML")?;
        std::fs::write(path, text)
            .with_context(|| format!("writing manifest {}", path.display()))?;
        Ok(())
    }
}

/// Decision 1 (2026-12-13): a run is `complete` iff every planned source has
/// ≥1 ok method. Method-level failures on an otherwise-covered source (e.g.
/// one nested subvolume stream failing while the source's base stream is ok)
/// do NOT make the run incomplete — they are recorded per-method here and
/// surfaced as SourceFail events. A source with zero ok methods makes the run
/// incomplete (partial).
pub(crate) fn all_sources_covered(entries: &[SourceEntry]) -> bool {
    !entries.is_empty() && entries.iter().all(|e| e.methods.iter().any(|m| m.ok))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn me(ok: bool) -> MethodEntry {
        MethodEntry {
            engine: "btrfs-send".into(),
            ok,
            error: None,
            snapshot: String::new(),
            stream_rel: None,
            raw_bytes: None,
            size_bytes: None,
            archive: None,
            repo: None,
            extra: BTreeMap::new(),
        }
    }

    fn se(methods: Vec<MethodEntry>) -> SourceEntry {
        SourceEntry {
            name: "x".into(),
            source: "/x".into(),
            category: "extra".into(),
            kind: "tree".into(),
            fs: None,
            subvol: None,
            methods,
        }
    }

    #[test]
    fn clean_repo_strips_trailing_slashes_but_never_empties() {
        // Kyo field-test 2026-12-18: a trailing-slash repo path broke the
        // RESTORE.sh basename derivation (`${BORG_REPO##*/}` → empty) and the
        // mount-search false-positived on `/`.
        assert_eq!(clean_repo("/mnt/backup/borg-test/"), "/mnt/backup/borg-test");
        assert_eq!(clean_repo("/mnt/backup/borg-test//"), "/mnt/backup/borg-test");
        assert_eq!(clean_repo("/mnt/backup/borg-test"), "/mnt/backup/borg-test");
        assert_eq!(clean_repo("  /mnt/backup/borg-test/  "), "/mnt/backup/borg-test");
        // a bare root can never be emptied into something worse than itself
        assert_eq!(clean_repo("/"), "/");
        assert_eq!(clean_repo(""), "");
    }

    #[test]
    fn covered_means_every_source_has_one_ok_method() {
        assert!(!all_sources_covered(&[])); // no sources → nothing was backed up
        assert!(all_sources_covered(&[se(vec![me(true)])]));
        // bedroom-PC shape: os source with an ok base stream + failed nested
        // streams → still complete (the source HAS a successful method).
        assert!(all_sources_covered(&[se(vec![me(true), me(false)])]));
        // a source with zero ok methods → incomplete (partial run).
        assert!(!all_sources_covered(&[se(vec![me(true)]), se(vec![me(false)])]));
    }
}
