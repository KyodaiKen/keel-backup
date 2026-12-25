//! Profile document schema: destinations, engines, methods, retention —
//! the YAML shape of a profile (SourceSpec lives in `sources`).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use super::sources::SourceSpec;

/// A complete backup profile for one host (or one purpose).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    /// Stable, human-friendly name (used in logs, not in paths).
    pub name: String,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional file with `KEY=VALUE` secret lines (e.g. `BORG_PASSPHRASE=...`).
    /// Loaded into the process environment before any engine starts.
    /// Values are never printed, logged, or written into the manifest.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env_file: Option<PathBuf>,
    pub destination: Destination,
    /// What to back up. Empty means "nothing to do" — the profile must say.
    #[serde(default)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<SourceSpec>,
    #[serde(default)]
    pub engines: Engines,
    /// Method registry: settings shared by all sources that use a method.
    #[serde(default)]
    pub methods: Methods,
    #[serde(default)]
    pub retention: Retention,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Destination {
    /// Candidates are tried in order until one is mounted (or usable, for
    /// `path`) and passes the write test. At least one is required to run.
    #[serde(default)]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<DestinationCandidate>,
    /// Mount point used for the run (created if missing).
    pub mount_point: PathBuf,
    /// Subdirectory under the mount point that holds the day directories.
    #[serde(default = "default_backups_dir")]
    pub backups_dir: String,
    /// Optional lower bound on free space, e.g. `"50G"`. Checked before run.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_free: Option<String>,
}

fn default_backups_dir() -> String {
    "backups".into()
}

/// One way to find the backup drive. Tried in profile order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum DestinationCandidate {
    /// Mount by filesystem UUID.
    Uuid { uuid: String },
    /// An already-mounted directory, used directly (not mounted/unmounted by keel).
    Path { path: PathBuf },
    /// Mount the block device directly (whole-disk drives).
    Device { device: PathBuf },
    /// Mount by filesystem label.
    Label { label: String },
}

pub(crate) fn default_category() -> String {
    "extra".into()
}

/// `podman commit <container> <tag>` before the save (live quadlet state).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PodmanCommit {
    pub container: String,
    pub tag: String,
}

pub(crate) fn default_boot_category() -> String {
    "boot".into()
}

/// One entry under `sources:` — what to back up and, for trees, how.
///
/// Kinds:
/// - `tree` (the default when `path:` is given — legacy profiles without
///   `kind:` still parse): a subvolume or directory, read by its methods.
/// - `pg_dump`: a PostgreSQL database, `pg_dump -Fc` custom-format dump.
/// - `podman_save`: container images to a tar; optionally `commit` a live
///   container first (the quadlet case: commit takes a consistent CoW state).
/// - `systemd_state`: `systemctl list-unit-files` snapshot for bare-metal
///   restore (re-enable the same units on a fresh install).
/// - `gpt` (phase 5): the whole-disk partition table (`sfdisk -d`) plus a
///   machine-readable partition-info file (roles, UUIDs, fstypes) — the
///   layout blueprint the generated restore script works from.
/// - `efi` (phase 5): NVRAM boot variables (`efibootmgr -v`). Back up the
///   *contents* of the EFI partition with a plain `tree` source (the NVRAM
///   lives in firmware, not on disk).
/// - `creds` (phase 5): credentials snapshot — shadow/gshadow, sudoers.d,
///   machine-id (plus optional `include:` extras) — the identity files a
///   fresh install must regain to stay you.

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Engines {
    /// zstd compression level for stream compression.
    #[serde(default = "default_zstd_level")]
    pub zstd_level: u8,
    /// zstd thread count; `null` = auto (`-T0`).
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zstd_threads: Option<usize>,
}

fn default_zstd_level() -> u8 {
    6
}

impl Default for Engines {
    fn default() -> Self {
        Self {
            zstd_level: default_zstd_level(),
            zstd_threads: None,
        }
    }
}

/// Shared method settings. A source's `methods:` list names the methods; the
/// per-method settings live here (repo location, passphrase file, …).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Methods {
    /// Borg: deduplicated, incremental archives in one repo (shared across
    /// hosts, like the legacy `start-backup` layout: `<mount>/borg-backups`).
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub borg: Option<BorgMethod>,
}

/// Borg method settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BorgMethod {
    /// Repo directory (local path; ssh:// URLs work too — borg handles them).
    /// Created automatically on first run with `repokey`
    /// encryption (the safest unattended mode: the repo alone is useless
    /// without the passphrase).
    pub repo: PathBuf,
    /// Legacy passphrase file (raw single line, ideally `chmod 600`/`0400`).
    ///
    /// #11c (Kyo 2026-12-15): the PRIMARY passphrase source is the profile's
    /// `env_file` — put `BORG_PASSPHRASE=*** in it and keel loads it
    /// literally (`$`-safe, no shell). This field stays as (a) the fallback
    /// for pre-existing RAW passphrase files (e.g. `/home/kyo/bp.txt`) and
    /// (b) the storage for keel-generated bootstrap passphrases (first run,
    /// no repo yet: generated, written `0400`, loud notice). An env-shaped
    /// file here is REFUSED — keel never sends a whole file as a passphrase
    /// (field-test bug #11). If the repo already exists, keel never invents
    /// a passphrase for a live repo. Empty = unset (the env_file alone is a
    /// complete setup — Kyo 2026-12-17 #4): the key may be omitted in YAML.
    #[serde(default)]
    #[serde(skip_serializing_if = "is_empty_path")]
    pub passphrase_file: PathBuf,
    /// Borg compression spec, default `zstd,6`.
    #[serde(default = "default_borg_compression")]
    pub compression: String,
    /// Prune policy applied to the repo after a successful run (whole repo,
    /// all hosts — it is a shared, deduplicated store).
    #[serde(default = "default_keep_daily")]
    pub keep_daily: u32,
    #[serde(default = "default_keep_weekly")]
    pub keep_weekly: u32,
    #[serde(default = "default_keep_monthly")]
    pub keep_monthly: u32,
}

pub(crate) fn is_empty_path(p: &std::path::PathBuf) -> bool {
    p.as_os_str().is_empty()
}

pub(crate) fn default_borg_compression() -> String {
    "zstd,6".into()
}

pub(crate) fn default_keep_daily() -> u32 {
    2
}

pub(crate) fn default_keep_weekly() -> u32 {
    4
}

pub(crate) fn default_keep_monthly() -> u32 {
    12
}

/// Sources are active unless the profile says otherwise (`active: false`).
pub(crate) fn default_active() -> bool {
    true
}

/// skip_serializing_if target: an ACTIVE source is the default — the flag
/// stays out of the YAML; only `active: false` is written.
pub(crate) fn is_active(b: &bool) -> bool {
    *b
}

impl BorgMethod {
    /// Placeholder for the TUI's borg staging (Kyo, 2026-12-14: selecting
    /// `borg` with no `methods.borg` block must be configurable in the
    /// editor): both required paths empty, every optional setting at its
    /// YAML default. The editor materialises the real block once repo and
    /// passphrase_file are both set.
    #[cfg(feature = "tui")]
    pub fn placeholder() -> Self {
        Self {
            repo: PathBuf::new(),
            passphrase_file: PathBuf::new(),
            compression: default_borg_compression(),
            keep_daily: default_keep_daily(),
            keep_weekly: default_keep_weekly(),
            keep_monthly: default_keep_monthly(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retention {
    /// Keep at most this many day directories per host (oldest pruned).
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep: Option<u32>,
}

impl Default for Retention {
    fn default() -> Self {
        Self { keep: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_profile_still_parses() {
        let yaml = r#"
name: legacy
destination:
  mount_point: /mnt/x
sources:
  - path: /
    category: os
    name: rootfs
engines:
  zstd_level: 6
retention:
  keep: 4
"#;
        let p: Profile = serde_yaml::from_str(yaml).unwrap();
        assert!(p.methods.borg.is_none());
        match &p.sources[0] {
            crate::profile::SourceSpec::Tree { methods, .. } => assert!(methods.is_none()),
            _ => panic!("legacy `path:` source must parse as a tree"),
        }
        assert_eq!(p.engines.zstd_level, 6);
    }

    #[test]
    fn multi_method_profile_parses() {
        let yaml = r#"
name: multi
destination:
  mount_point: /mnt/x
sources:
  - path: /home
    category: home
    name: home
    methods: [btrfs, borg]
    excludes:
      - re:(?i).*/[^/]*cache[^/]*(/|$)
methods:
  borg:
    repo: /mnt/x/borg-backups
    passphrase_file: /root/bp
retention:
  keep: 2
"#;
        let p: Profile = serde_yaml::from_str(yaml).unwrap();
        let (m, ex) = match &p.sources[0] {
            crate::profile::SourceSpec::Tree { methods, excludes, .. } => (methods.clone(), excludes.clone()),
            _ => panic!("multi-method source must parse as a tree"),
        };
        assert_eq!(m, Some(vec!["btrfs".to_string(), "borg".to_string()]));
        let bc = p.methods.borg.as_ref().unwrap();
        assert_eq!(bc.compression, "zstd,6");
        assert_eq!(bc.keep_daily, 2);
        assert_eq!(bc.keep_weekly, 4);
        assert_eq!(bc.keep_monthly, 12);
        assert_eq!(ex.len(), 1);
    }
}
