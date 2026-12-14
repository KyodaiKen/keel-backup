//! Profile model: everything about *where* and *what* to back up lives here.
//!
//! Design rule: the binary contains no machine-specific facts. Paths, UUIDs,
//! users, and service names come exclusively from the profile (and runtime
//! detection). The profile is the single source of truth per host.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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

fn default_category() -> String {
    "extra".into()
}

/// `podman commit <container> <tag>` before the save (live quadlet state).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PodmanCommit {
    pub container: String,
    pub tag: String,
}

fn default_boot_category() -> String {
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

/// Which subvolumes of a btrfs device a btrfs source backs up.
///
/// `all` (the default) = every subvolume on the device — safest for a backup
/// tool, nothing is silently skipped. An explicit list = only the named
/// subvolumes; names are relative to the device's top-level
/// (e.g. `home`, `var/lib/machines`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SubvolumeSelection {
    /// Every subvolume on the device (default).
    #[default]
    All,
    /// Only the named subvolumes.
    List(Vec<String>),
}

impl Serialize for SubvolumeSelection {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => s.serialize_str("all"),
            Self::List(names) => names.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for SubvolumeSelection {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Form {
            Value(String),
            Names(Vec<String>),
        }
        match Form::deserialize(d)? {
            Form::Value(v) if v == "all" => Ok(Self::All),
            Form::Value(v) => Err(D::Error::custom(format!(
                "`subvolumes` must be `all` or a list of subvolume names (got {v:?})"
            ))),
            Form::Names(names) => {
                if names.iter().any(|n| n.trim().is_empty()) {
                    return Err(D::Error::custom(
                        "`subvolumes` list entries must be non-empty subvolume names",
                    ));
                }
                Ok(Self::List(names))
            }
        }
    }
}

/// Per-subvolume override for a btrfs source — applies to one subvolume's
/// stream within the same source (e.g. a heavier zstd level for `home`).
/// btrfs send is whole-subvolume, so only stream-level settings can be
/// overridden here; file-level exclusion stays with `excludes` (tar/borg/squashfs).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubvolumeOverride {
    /// Subvolume name the override applies to (same name space as `subvolumes` list entries).
    pub subvolume: String,
    /// zstd level for this subvolume's stream (1–22); omitted = profile default.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zstd_level: Option<u8>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum SourceSpec {
    Tree {
        /// false = inactive: kept in the profile but skipped by the plan and
        /// every run — the TUI plan tab's checkbox toggles this. Default true.
        #[serde(default = "default_active")]
        #[serde(skip_serializing_if = "is_active")]
        active: bool,
        /// Absolute path of the subvolume (btrfs) or directory to back up.
        path: PathBuf,
        /// Category used for the day-dir subdirectory: `os`, `home`, or `extra`.
        #[serde(default = "default_category")]
        category: String,
        /// Human-readable label for the manifest (defaults to the path).
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Which methods back up this source, in order.
        /// Valid names: `btrfs` (snapshot stream + zstd), `borg` (deduplicated
        /// archive into the configured repo), `tar` (whole-tree tar+zstd
        /// archive; works on any filesystem), `squashfs` (read-only
        /// `.squashfs` image of the tree).
        ///
        /// Omitted (or `null`) → subvolumes use `btrfs`, other trees use `tar`.
        /// A source can use any number of methods — e.g. `[btrfs, borg]`
        /// produces both a fast stream and an incremental, deduplicated copy
        /// from the *same* consistent snapshot.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        methods: Option<Vec<String>>,
        /// Exclusion patterns — one portable list, applied by tar, borg and
        /// squashfs (keel adapts each engine's pattern language; the portable
        /// form is `**/name`, verified against GNU tar, borg 1.4.5 and
        /// squashfs-tools 4.7.4). btrfs streams carry the whole subvolume —
        /// excludes do not apply to them.
        #[serde(default)]
        #[serde(skip_serializing_if = "Vec::is_empty")]
        excludes: Vec<String>,
        /// Which subvolumes of a btrfs device to send (btrfs sources only).
        /// Omitted or `all` → every subvolume on the device (default —
        /// nothing silently skipped). A list → only the named subvolumes
        /// (names relative to the device top-level, e.g. `home`).
        #[serde(default)]
        subvolumes: SubvolumeSelection,
        /// Per-subvolume overrides (e.g. `{subvolume: home, zstd_level: 9}`).
        /// btrfs sources only.
        #[serde(default)]
        #[serde(skip_serializing_if = "Vec::is_empty")]
        per: Vec<SubvolumeOverride>,
    },
    PgDump {
        /// false = inactive: skipped by the plan and every run. Default true.
        #[serde(default = "default_active")]
        #[serde(skip_serializing_if = "is_active")]
        active: bool,
        /// Database name to dump.
        database: String,
        /// DB user (`pg_dump -U`).
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        /// Server host (`pg_dump -h`); omitted = local socket.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        /// Server port (`pg_dump -p`).
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        /// OS user to run `pg_dump` as (e.g. `postgres`) via `runuser`;
        /// keel itself runs as root.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        run_as: Option<String>,
        /// How to package the dump: any subset of `btrfs`, `borg`, `tar`,
        /// `squashfs` (same names as tree sources). The dump runs once;
        /// each method packages it. Omitted → `tar`.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        methods: Option<Vec<String>>,
        #[serde(default = "default_category")]
        category: String,
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    PodmanSave {
        /// false = inactive: skipped by the plan and every run. Default true.
        #[serde(default = "default_active")]
        #[serde(skip_serializing_if = "is_active")]
        active: bool,
        /// Image refs to `podman save` (e.g. `localhost/devenv:44`).
        /// Required unless `commit` is the only source of an image.
        #[serde(default)]
        #[serde(skip_serializing_if = "Vec::is_empty")]
        images: Vec<String>,
        /// First `podman commit <container> <tag>` (consistent CoW state of a
        /// live container, like the legacy script's quadlet save), then save
        /// that tag too.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        commit: Option<PodmanCommit>,
        /// OS user to run podman as (e.g. `dns`) via `runuser`.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        run_as: Option<String>,
        /// How to package the saved image(s): any subset of `btrfs`, `borg`,
        /// `tar`, `squashfs`. The save runs once; each method packages it.
        /// Omitted → `tar`.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        methods: Option<Vec<String>>,
        #[serde(default = "default_category")]
        category: String,
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    SystemdState {
        /// false = inactive: skipped by the plan and every run. Default true.
        #[serde(default = "default_active")]
        #[serde(skip_serializing_if = "is_active")]
        active: bool,
        /// How to package the unit-state snapshot: any subset of `btrfs`,
        /// `borg`, `tar`, `squashfs`. Omitted → `tar`.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        methods: Option<Vec<String>>,
        #[serde(default = "default_category")]
        category: String,
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Gpt {
        /// false = inactive: skipped by the plan and every run. Default true.
        #[serde(default = "default_active")]
        #[serde(skip_serializing_if = "is_active")]
        active: bool,
        /// Whole disk to dump (e.g. `/dev/nvme0n1` or `nvme0n1`).
        /// Omitted = auto: the disk holding `/`.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        device: Option<PathBuf>,
        /// How to package the layout dump: any subset of `btrfs`, `borg`,
        /// `tar`, `squashfs`. Omitted → `tar`.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        methods: Option<Vec<String>>,
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default = "default_boot_category")]
        category: String,
    },
    Efi {
        /// false = inactive: skipped by the plan and every run. Default true.
        #[serde(default = "default_active")]
        #[serde(skip_serializing_if = "is_active")]
        active: bool,
        /// How to package the NVRAM snapshot: any subset of `btrfs`, `borg`,
        /// `tar`, `squashfs`. Omitted → `tar`.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        methods: Option<Vec<String>>,
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default = "default_boot_category")]
        category: String,
    },
    Creds {
        /// false = inactive: skipped by the plan and every run. Default true.
        #[serde(default = "default_active")]
        #[serde(skip_serializing_if = "is_active")]
        active: bool,
        /// Extra files/directories (absolute) to snapshot beyond the
        /// baseline set (`shadow`, `gshadow`, `sudoers.d`, `machine-id`).
        /// Explicitly listed paths that do not exist are an error (typo guard);
        /// baseline files that are absent are recorded, not fatal.
        #[serde(default)]
        #[serde(skip_serializing_if = "Vec::is_empty")]
        include: Vec<PathBuf>,
        /// How to package the credential snapshot: any subset of `btrfs`,
        /// `borg`, `tar`, `squashfs`. Omitted → `tar`.
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        methods: Option<Vec<String>>,
        #[serde(default)]
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default)]
        category: String,
    },
}

impl SourceSpec {
    pub fn category(&self) -> String {
        match self {
            SourceSpec::Tree { category, .. } => category.clone(),
            SourceSpec::PgDump { category, .. } => category.clone(),
            SourceSpec::PodmanSave { category, .. } => category.clone(),
            SourceSpec::SystemdState { category, .. } => category.clone(),
            SourceSpec::Gpt { category, .. } => category.clone(),
            SourceSpec::Efi { category, .. } => category.clone(),
            SourceSpec::Creds { category, .. } => category.clone(),
        }
    }
    /// false = inactive: kept in the profile but skipped by the plan and
    /// every run (the TUI plan tab's checkbox toggles this).
    pub fn active(&self) -> bool {
        match self {
            SourceSpec::Tree { active, .. } => *active,
            SourceSpec::PgDump { active, .. } => *active,
            SourceSpec::PodmanSave { active, .. } => *active,
            SourceSpec::SystemdState { active, .. } => *active,
            SourceSpec::Gpt { active, .. } => *active,
            SourceSpec::Efi { active, .. } => *active,
            SourceSpec::Creds { active, .. } => *active,
        }
    }
    /// Set the active flag (TUI plan-tab checkbox).
    pub fn set_active(&mut self, v: bool) {
        match self {
            SourceSpec::Tree { active, .. } => *active = v,
            SourceSpec::PgDump { active, .. } => *active = v,
            SourceSpec::PodmanSave { active, .. } => *active = v,
            SourceSpec::SystemdState { active, .. } => *active = v,
            SourceSpec::Gpt { active, .. } => *active = v,
            SourceSpec::Efi { active, .. } => *active = v,
            SourceSpec::Creds { active, .. } => *active = v,
        }
    }
    pub fn name(&self) -> Option<String> {
        match self {
            SourceSpec::Tree { name, .. } => name.clone(),
            SourceSpec::PgDump { name, .. } => name.clone(),
            SourceSpec::PodmanSave { name, .. } => name.clone(),
            SourceSpec::SystemdState { name, .. } => name.clone(),
            SourceSpec::Gpt { name, .. } => name.clone(),
            SourceSpec::Efi { name, .. } => name.clone(),
            SourceSpec::Creds { name, .. } => name.clone(),
        }
    }
}

impl<'de> Deserialize<'de> for SourceSpec {
    /// Accepts the legacy form (a tree source with no `kind:` key) plus the
    /// four explicit kinds. Unknown kinds and unknown fields are rejected.
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            #[serde(default)]
            kind: Option<String>,
            // shared: the active flag (plan-tab checkbox)
            #[serde(default = "default_active")]
            active: bool,
            // tree
            #[serde(default)]
            path: Option<PathBuf>,
            #[serde(default)]
            methods: Option<Vec<String>>,
            #[serde(default)]
            excludes: Option<Vec<String>>,
            // tree (btrfs granularity)
            #[serde(default)]
            subvolumes: Option<SubvolumeSelection>,
            #[serde(default)]
            per: Option<Vec<SubvolumeOverride>>,
            // shared
            #[serde(default)]
            category: Option<String>,
            #[serde(default)]
            name: Option<String>,
            // pg_dump
            #[serde(default)]
            database: Option<String>,
            // gpt
            #[serde(default)]
            device: Option<PathBuf>,
            // creds
            #[serde(default)]
            include: Option<Vec<PathBuf>>,
            #[serde(default)]
            user: Option<String>,
            #[serde(default)]
            host: Option<String>,
            #[serde(default)]
            port: Option<u16>,
            #[serde(default)]
            run_as: Option<String>,
            // podman_save
            #[serde(default)]
            images: Option<Vec<String>>,
            #[serde(default)]
            commit: Option<PodmanCommit>,
        }
        let r: Raw = Raw::deserialize(d)?;
        let cat = r.category.clone().unwrap_or_else(default_category);
        let inf = |what: &str| {
            D::Error::custom(format!(
                "source has a {what} field but no matching kind — set kind: {} explicitly",
                what
            ))
        };
        let kind = match r.kind {
            Some(k) => k,
            // No explicit kind: infer from the identifying fields (legacy
            // profiles use `path:` with no kind at all).
            None => {
                if r.path.is_some() && (r.database.is_some() || r.images.is_some() || r.commit.is_some()) {
                    return Err(inf("conflicting"));
                }
                if r.path.is_some() {
                    "tree".into()
                } else if r.database.is_some() {
                    "pg_dump".into()
                } else if r.images.is_some() || r.commit.is_some() {
                    "podman_save".into()
                } else {
                    "systemd_state".into()
                }
            }
        };
        match kind.as_str() {
            "tree" => {
                let path = r.path.ok_or_else(|| D::Error::custom("kind: tree needs `path`"))?;
                let subvolumes = r.subvolumes.unwrap_or_default();
                let per = r.per.unwrap_or_default();
                let granular = subvolumes != SubvolumeSelection::All || !per.is_empty();
                // Granularity fields are btrfs-only. If the source pins a
                // method list without btrfs they cannot apply — fail now
                // instead of silently ignoring them.
                if granular {
                    if let Some(methods) = &r.methods {
                        if !methods.iter().any(|m| m == "btrfs") {
                            return Err(D::Error::custom(
                                "kind: tree `subvolumes`/`per` are btrfs-only — this source's `methods` list has no `btrfs`",
                            ));
                        }
                    }
                    for o in &per {
                        if o.subvolume.trim().is_empty() {
                            return Err(D::Error::custom(
                                "per-subvolume override needs a non-empty `subvolume` name",
                            ));
                        }
                        if let Some(level) = o.zstd_level {
                            if !(1..=22).contains(&level) {
                                let name = o.subvolume.clone();
                                return Err(D::Error::custom(format!(
                                    "per-subvolume zstd_level for {name:?} must be 1–22 (got {level})"
                                )));
                            }
                        }
                    }
                }
                Ok(SourceSpec::Tree {
                    active: r.active,
                    path,
                    category: cat,
                    name: r.name,
                    methods: r.methods,
                    excludes: r.excludes.unwrap_or_default(),
                    subvolumes,
                    per,
                })
            }
            "pg_dump" => {
                let database = r
                    .database
                    .ok_or_else(|| D::Error::custom("kind: pg_dump needs `database`"))?;
                if r.path.is_some() {
                    return Err(inf("tree/`path`"));
                }
                Ok(SourceSpec::PgDump {
                    active: r.active,
                    database,
                    user: r.user,
                    host: r.host,
                    port: r.port,
                    run_as: r.run_as,
                    methods: r.methods,
                    category: cat,
                    name: r.name,
                })
            }
            "podman_save" => {
                if r.path.is_some() || r.database.is_some() {
                    return Err(inf("tree/`path` or pg_dump/`database`"));
                }
                Ok(SourceSpec::PodmanSave {
                    active: r.active,
                    images: r.images.unwrap_or_default(),
                    commit: r.commit,
                    run_as: r.run_as,
                    methods: r.methods,
                    category: cat,
                    name: r.name,
                })
            }
            "systemd_state" => {
                if r.path.is_some() || r.database.is_some() || r.images.is_some() || r.commit.is_some() {
                    return Err(inf("tree/pg_dump/podman_save"));
                }
                Ok(SourceSpec::SystemdState {
                    active: r.active,
                    category: cat,
                    name: r.name,
                    methods: r.methods,
                })
            }
            "gpt" => {
                if r.path.is_some() || r.database.is_some() || r.images.is_some() || r.commit.is_some() {
                    return Err(inf("tree/pg_dump/podman_save"));
                }
                let device = r.device.clone();
                if let Some(d) = &device {
                    if !d.is_absolute() {
                        return Err(D::Error::custom(format!(
                            "kind: gpt `device` must be an absolute path (got {d:?})"
                        )));
                    }
                }
                Ok(SourceSpec::Gpt {
                    active: r.active,
                    device,
                    category: r.category.unwrap_or_else(default_boot_category),
                    name: r.name,
                    methods: r.methods,
                })
            }
            "efi" => {
                if r.path.is_some() || r.database.is_some() || r.images.is_some() || r.commit.is_some() || r.device.is_some() {
                    return Err(inf("tree/pg_dump/podman_save/gpt"));
                }
                Ok(SourceSpec::Efi {
                    active: r.active,
                    category: r.category.unwrap_or_else(default_boot_category),
                    name: r.name,
                    methods: r.methods,
                })
            }
            "creds" => {
                if r.path.is_some() || r.database.is_some() || r.images.is_some() || r.commit.is_some() || r.device.is_some() {
                    return Err(inf("tree/pg_dump/podman_save/gpt"));
                }
                for p in r.include.iter().flatten() {
                    if !p.is_absolute() {
                        return Err(D::Error::custom(format!(
                            "kind: creds `include` paths must be absolute (got {p:?})"
                        )));
                    }
                }
                Ok(SourceSpec::Creds {
                    active: r.active,
                    include: r.include.unwrap_or_default(),
                    category: cat,
                    name: r.name,
                    methods: r.methods,
                })
            }
            other => Err(D::Error::custom(format!(
                "unknown source kind {other:?} (valid: tree, pg_dump, podman_save, systemd_state, gpt, efi, creds)"
            ))),
        }
    }
}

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
    /// File holding the repo passphrase (one line, ideally `chmod 600`/`0400`,
    /// readable by the user keel runs as). Reuse the existing passphrase file
    /// (e.g. `/home/kyo/bp.txt`) to open pre-existing repos.
    ///
    /// Safety behavior: if the repo already exists this file MUST exist
    /// (keel never invents a passphrase for a live repo). If the repo does
    /// not exist yet and the file is missing, keel generates a strong random
    /// passphrase, stores it there with `0400`, and prints a loud notice.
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
fn is_active(b: &bool) -> bool {
    *b
}

impl BorgMethod {
    /// Placeholder for the TUI's borg staging (Kyo, 2026-12-14: selecting
    /// `borg` with no `methods.borg` block must be configurable in the
    /// editor): both required paths empty, every optional setting at its
    /// YAML default. The editor materialises the real block once repo and
    /// passphrase_file are both set.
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

/// Home dirs to search for profiles: `$HOME` first, then — when running
/// under sudo (HOME is the target user's, usually /root) — the invoking
/// user's home, so `sudo keel run` still finds the operator's profiles.
fn profile_homes() -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = Vec::new();
    if let Some(h) = std::env::var_os("HOME") {
        homes.push(PathBuf::from(h));
    }
    if let Some(user) = std::env::var("SUDO_USER")
        .ok()
        .filter(|u| !u.is_empty() && u != "root")
    {
        if let Ok(out) = std::process::Command::new("getent").args(["passwd", &user]).output() {
            if let Some(line) = String::from_utf8_lossy(&out.stdout).lines().next() {
                if let Some(home) = line.split(':').nth(5) {
                    let hb = PathBuf::from(home);
                    if !homes.contains(&hb) {
                        homes.push(hb);
                    }
                }
            }
        }
    }
    homes
}

/// True when ANY profile exists for this user — the default
/// `~/.config/keel/profile.yaml` or any named `~/.config/keel/profiles/*.yaml`.
/// The TUI onboarding (#14) auto-seeds only when this is false: a machine
/// that already has profiles (even named ones the default lookup doesn't
/// load) is not "fresh", and seeding a generic profile there would be noise
/// next to the operator's real ones.
pub fn has_any() -> bool {
    if resolve_path(None).is_ok() {
        return true;
    }
    for home in profile_homes() {
        let dir = home.join(".config/keel/profiles");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.ends_with(".yaml") || n.ends_with(".yml") {
                    return true;
                }
            }
        }
    }
    false
}

/// One profile the TUI profile switcher (#18) can switch between. `name` is
/// the display label and the `--profile` argument that selects it (the file
/// stem for named profiles, `default` for `profile.yaml`). `is_default` marks
/// the `profile.yaml` the bare `keel` loads when given no `--profile`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_default: bool,
}

/// Enumerate the profiles under one `.config/keel` directory: the default
/// `profile.yaml` (when present) first, then every named `profiles/*.{yaml,yml}`
/// sorted by name. The seam the switcher tests use — [`list_available`] is the
/// HOME-driven wrapper.
pub fn list_available_in(keel_dir: &Path) -> Vec<ProfileEntry> {
    let mut out: Vec<ProfileEntry> = Vec::new();
    let dflt = keel_dir.join("profile.yaml");
    if dflt.is_file() {
        out.push(ProfileEntry {
            name: "default".into(),
            path: dflt,
            is_default: true,
        });
    }
    let dir = keel_dir.join("profiles");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut named: Vec<ProfileEntry> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
                if (ext == "yaml" || ext == "yml") && p.is_file() {
                    let name = p.file_stem()?.to_string_lossy().into_owned();
                    Some(ProfileEntry {
                        name,
                        path: p,
                        is_default: false,
                    })
                } else {
                    None
                }
            })
            .collect();
        named.sort_by(|a, b| a.name.cmp(&b.name));
        out.extend(named);
    }
    out
}

/// Every profile available to switch between for this user: the default
/// `profile.yaml` plus the named `profiles/*.yaml`, across [`profile_homes`]
/// (deduplicated by path). Used by the TUI profile switcher (#18).
pub fn list_available() -> Vec<ProfileEntry> {
    let mut out: Vec<ProfileEntry> = Vec::new();
    for home in profile_homes() {
        for e in list_available_in(&home.join(".config/keel")) {
            if !out.iter().any(|x| x.path == e.path) {
                out.push(e);
            }
        }
    }
    out
}

/// The default profile path for this user: `$HOME/.config/keel/profile.yaml`
/// (first home from [`profile_homes`]). Where a seeded onboarding profile
/// (keel #14) saves when no profile file existed yet — and where
/// [`resolve_path`] falls back to when nothing else is given.
pub fn default_path() -> PathBuf {
    profile_homes()
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config/keel/profile.yaml")
}

/// The path a named profile (#18) saves to: `<first home>/.config/keel/
/// profiles/<name>.yaml`. Mirrors [`default_path`]'s home selection, so a
/// created profile lands where [`resolve_path`] / [`list_available`] look.
pub fn named_path(name: &str) -> PathBuf {
    profile_homes()
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config/keel/profiles")
        .join(format!("{name}.yaml"))
}

/// Resolve a profile reference to a file path.
///
/// Order: explicit `--profile` (file path or name) → `$KEEL_PROFILE` (same)
/// → `~/.config/keel/profile.yaml`.
pub fn resolve_path(explicit: Option<&str>) -> Result<PathBuf> {
    let candidates: Vec<PathBuf> = {
        let mut v = Vec::new();
        let homes = profile_homes();
        for ref_ in [explicit, std::env::var("KEEL_PROFILE").ok().as_deref()].into_iter().flatten()
        {
            let p = PathBuf::from(ref_);
            if p.is_file() {
                v.push(p);
            } else {
                for home in &homes {
                    for ext in ["yaml", "yml"] {
                        let named = home.join(".config/keel/profiles").join(format!("{ref_}.{ext}"));
                        if named.is_file() {
                            v.push(named);
                        }
                    }
                }
            }
        }
        if v.is_empty() {
            for home in &homes {
                let dflt = home.join(".config/keel/profile.yaml");
                if dflt.is_file() {
                    v.push(dflt);
                }
            }
        }
        v
    };
    candidates
        .into_iter()
        .next()
        .context("no profile found — pass --profile <path-or-name>, or create one with `keel suggest > profile.yaml`")
}

/// Load and parse the profile.
pub fn load(explicit: Option<&str>) -> Result<(PathBuf, Profile)> {
    let path = resolve_path(explicit)?;
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading profile {}", path.display()))?;
    let profile: Profile =
        serde_yaml::from_str(&text).with_context(|| format!("parsing profile {}", path.display()))?;
    Ok((path, profile))
}

/// True when the profile backs up `/` (a tree source at the root) but has no
/// `kind: gpt` companion source (TODO #6). A root backup without the GPT dump
/// cannot recreate the partition table on a fresh disk — doctor warns on this.
pub fn root_source_without_gpt(prof: &Profile) -> bool {
    let has_root = prof
        .sources
        .iter()
        .any(|s| matches!(s, SourceSpec::Tree { path, .. } if path == std::path::Path::new("/")));
    let has_gpt = prof.sources.iter().any(|s| matches!(s, SourceSpec::Gpt { .. }));
    has_root && !has_gpt
}

/// Load an `env_file` (KEY=VALUE lines) into the process environment.
/// Returns the key names (never the values) for logging.
pub fn load_env_file(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading env file {}", path.display()))?;
    let mut keys = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .with_context(|| format!("bad line in env file {}: {line:?}", path.display()))?;
        let k = k.trim();
        if !k.is_empty() {
            let mut v = v.trim();
            if (v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')) {
                v = &v[1..v.len() - 1];
            }
            std::env::set_var(k, v);
            keys.push(k.to_string());
        }
    }
    Ok(keys)
}

/// Replace the top-level `key:` node of a YAML document with a freshly
/// serialized value, leaving every other byte — comments, key order, blank
/// lines, empty fields — exactly as written.
///
/// This is what lets the TUI save a changed destination without eating the
/// `keel suggest` comments (Kyo, 2026-12-13: a whole-document re-serialize
/// also filled every omitted field back in as `null` / `[]`). Only the node
/// being edited loses its own inner comments — everything around it
/// survives byte-for-byte.
///
/// Returns `None` when `key:` is not found at top level (the caller then
/// falls back to whole-document serialization).
pub fn replace_top_level_node(text: &str, key: &str, value: &(impl Serialize + ?Sized)) -> Option<String> {
    let prefix = format!("{key}:");
    let lines: Vec<&str> = text.split('\n').collect();
    // The key line: column 0, exactly `key:` or `key: <inline value>`.
    let i = lines.iter().position(|l| {
        let t = l.trim_end();
        t == prefix.as_str()
            || t
                .strip_prefix(prefix.as_str())
                .map_or(false, |rest| rest.starts_with(' ') || rest.starts_with('\t'))
    })?;
    // The block: the key line plus everything belonging to its value below.
    // Indented lines (or blanks) are always part of the node. A column-0
    // line normally ends it — the next top-level key or a section comment —
    // EXCEPT a block-sequence item (`- ...`): YAML allows a sequence at the
    // key's own indentation, and serde_yaml (thus every TUI save) writes it
    // that way. Missing that case corrupted a profile on 2026-12-14: the
    // scan stopped at the old column-0 `- kind:` line, the replacement
    // landed above it, and the file grew a duplicate `sources:` list. Only
    // a bare `key:` (no inline value) can own a column-0 sequence.
    let bare_key = lines[i].trim_end() == prefix.as_str();
    let mut j = i + 1;
    while j < lines.len() {
        let l = lines[j];
        if l.trim().is_empty() || l.starts_with([' ', '\t']) {
            j += 1;
        } else if bare_key && (l.starts_with("- ") || l.trim_end() == "-") {
            j += 1;
        } else {
            break;
        }
    }
    // Blank lines at the block end are spacing between nodes, not content —
    // back j up to the first of them so they stay in `lines[j..]` and the
    // gap between sections survives byte-for-byte.
    while j > i + 1 && lines[j - 1].trim().is_empty() {
        j -= 1;
    }
    let body = serde_yaml::to_string(value).ok()?;
    let body_lines: Vec<&str> = body.lines().collect();
    let mut out = Vec::new();
    if body_lines.len() == 1 && !body_lines[0].trim().is_empty() {
        // Scalar values stay inline (`key: value`) — block style
        // (`key:\n  value`) parses identically but reads worse, and the
        // name sync (Kyo, 2026-12-14) puts a scalar replacement in front
        // of every first-time user. Multi-line renderings (maps/seqs and
        // block scalars) keep the indented block form.
        out.push(format!("{prefix} {}", body_lines[0].trim_end()));
    } else {
        out.push(prefix);
        for l in body.lines() {
            out.push(if l.is_empty() { String::new() } else { format!("  {l}") });
        }
    }
    let mut result: Vec<&str> = lines[..i].to_vec();
    result.extend(out.iter().map(|s| s.as_str()));
    result.extend_from_slice(&lines[j..]);
    Some(result.join("\n"))
}

/// Remove the top-level `key:` node (key line + indented block) from a YAML
/// document, leaving every other byte — comments, key order, blank lines —
/// exactly as written.
///
/// The "unset" half of the TUI's targeted edits (#18 Inc 4b): when the
/// in-memory profile omits a node the file still has (a cleared `Option`, an
/// emptied `sources` list — both `skip_serializing_if`), saving has to drop
/// the node, not leave the stale value behind. Same block scan as
/// [`replace_top_level_node`]; trailing blank lines stay as section spacing.
///
/// Returns `None` when `key:` is not found at top level.
pub fn remove_top_level_node(text: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}:");
    let lines: Vec<&str> = text.split('\n').collect();
    let i = lines.iter().position(|l| {
        let t = l.trim_end();
        t == prefix.as_str()
            || t
                .strip_prefix(prefix.as_str())
                .map_or(false, |rest| rest.starts_with(' ') || rest.starts_with('\t'))
    })?;
    // Same column-0-sequence rule as replace_top_level_node: a bare `key:`
    // owns unindented `- ` items (serde_yaml writes sequences that way).
    let bare_key = lines[i].trim_end() == prefix.as_str();
    let mut j = i + 1;
    while j < lines.len() {
        let l = lines[j];
        if l.trim().is_empty() || l.starts_with([' ', '\t']) {
            j += 1;
        } else if bare_key && (l.starts_with("- ") || l.trim_end() == "-") {
            j += 1;
        } else {
            break;
        }
    }
    // Same back-up as replace: blank lines at the block end are spacing
    // between nodes and stay in `lines[j..]`.
    while j > i + 1 && lines[j - 1].trim().is_empty() {
        j -= 1;
    }
    let mut result: Vec<&str> = lines[..i].to_vec();
    result.extend_from_slice(&lines[j..]);
    Some(result.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Per-source `active` marker (Kyo, 2026-12-14): absent = true (serde
    /// default), `active: false` parses, true stays HIDDEN on serialization,
    /// false survives a roundtrip, and `set_active` flips it back. Tree and
    /// PgDump variants (the serde wiring is per-variant, so cover both).
    #[test]
    fn source_active_marker_default_hidden_roundtrip() {
        let base = "name: act\ndestination:\n  mount_point: /mnt/backup\nsources:\n";
        // Absent → default true; hidden when serialized.
        let p: Profile = serde_yaml::from_str(&format!("{base}  - path: /\n")).unwrap();
        assert!(p.sources[0].active(), "absent active must default to true");
        let s = serde_yaml::to_string(&p).unwrap();
        assert!(!s.contains("active"), "active: true must stay hidden, got:\n{s}");

        // Explicit false parses — Tree variant.
        let p: Profile =
            serde_yaml::from_str(&format!("{base}  - path: /\n    active: false\n")).unwrap();
        assert!(!p.sources[0].active());
        let s = serde_yaml::to_string(&p).unwrap();
        assert!(s.contains("active: false"), "false must serialize, got:\n{s}");
        let rt: Profile = serde_yaml::from_str(&s).unwrap();
        assert!(!rt.sources[0].active(), "roundtrip must preserve false");

        // PgDump variant — same wiring.
        let pg = "name: act\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - kind: pg_dump\n    database: app\n    active: false\n";
        let p: Profile = serde_yaml::from_str(pg).unwrap();
        assert!(!p.sources[0].active(), "pg_dump must honour active: false");

        // set_active flips back and hides again.
        let mut p: Profile = serde_yaml::from_str(pg).unwrap();
        p.sources[0].set_active(true);
        let s = serde_yaml::to_string(&p).unwrap();
        assert!(!s.contains("active"), "flipped-back true must hide again, got:\n{s}");
    }

    /// Kyo's profile came from `keel suggest` — full of comments. Replacing
    /// the destination node must leave every other byte untouched, and the
    /// result must still parse.
    #[test]
    fn replace_top_level_node_keeps_everything_else_byte_identical() {
        let orig = r#"# keel profile — generated by `keel suggest` on TEST (2026-12-13).
# Secrets go into the env_file, NEVER into this file.

name: TEST
description: daily system backup

# where backups go
destination:
  # inner note that goes WITH the replaced node
  candidates:
  - kind: uuid
    uuid: OLD-UUID
  mount_point: /mnt/backup

# the stuff we back up
sources: []
retention:
  keep: 4
"#;
        let mut prof: Profile = serde_yaml::from_str(orig).unwrap();
        prof.destination.candidates =
            vec![DestinationCandidate::Uuid { uuid: "NEW-UUID".into() }];
        let out = replace_top_level_node(orig, "destination", &prof.destination).unwrap();
        // Everything outside the node survives byte-for-byte…
        assert!(out.contains("# keel profile — generated by `keel suggest` on TEST"));
        assert!(out.contains("# Secrets go into the env_file"));
        assert!(out.contains("name: TEST"));
        assert!(out.contains("# where backups go"));
        assert!(out.contains("# the stuff we back up"));
        assert!(out.contains("sources: []"));
        assert!(out.contains("keep: 4"));
        // …the blank-line gap between sections included…
        assert!(out.contains("mount_point: /mnt/backup\n\n# the stuff we back up")
            || out.contains("backups_dir: backups\n\n# the stuff we back up"),
            "section gap lost:\n{out}");
        // …the old UUID is gone, the new one in…
        assert!(!out.contains("OLD-UUID"));
        assert!(out.contains("uuid: NEW-UUID"));
        // …and the replaced node's own inner comment went with it.
        assert!(!out.contains("inner note that goes WITH"));
        // The result still parses and carries the change.
        let re: Profile = serde_yaml::from_str(&out).unwrap();
        assert_eq!(re.name, "TEST");
        assert_eq!(re.description.as_deref(), Some("daily system backup"));
        assert_eq!(re.retention.keep, Some(4));
        assert_eq!(
            re.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-UUID".into() }]
        );
    }

    #[test]
    fn replace_top_level_node_edge_cases() {
        let dest = Destination {
            candidates: vec![DestinationCandidate::Uuid { uuid: "NEW".into() }],
            mount_point: "/mnt/b".into(),
            backups_dir: "backups".into(),
            min_free: None,
        };
        // Missing key → None (caller falls back to full serialization).
        assert!(replace_top_level_node("name: x\n", "destination", &dest).is_none());
        // A same-prefix-but-different key must not match.
        assert!(replace_top_level_node("destination_extra: 1\n", "destination", &dest).is_none());
        // Flow-style node → block form; node at EOF, no trailing newline.
        let orig = "name: x\ndestination: {candidates: [], mount_point: /mnt/b, backups_dir: backups}";
        let out = replace_top_level_node(orig, "destination", &dest).unwrap();
        assert!(out.starts_with("name: x\ndestination:\n"), "{out}");
        assert!(out.contains("  mount_point: /mnt/b"), "{out}");
        assert!(out.contains("  candidates:\n  - kind: uuid\n    uuid: NEW"), "{out}");
        // No `min_free: null` — empty optionals are skipped now.
        assert!(!out.contains("min_free"), "{out}");
        let re: Profile = serde_yaml::from_str(&out).unwrap();
        assert_eq!(re.destination.mount_point, std::path::Path::new("/mnt/b"));
        // Indented look-alikes deeper in the doc are not top-level keys.
        let orig = "name: x\nsources:\n  - path: /\n    destination: wrong\n";
        assert!(replace_top_level_node(orig, "destination", &dest).is_none());
    }

    /// Scalar replacements stay inline (`key: value`) while maps keep the
    /// indented block form — the name sync (Kyo, 2026-12-14) makes the
    /// scalar case the first thing a new user sees.
    #[test]
    fn replace_top_level_node_keeps_scalars_inline() {
        let orig = "name: OLD\ndescription: x\n";
        let out = replace_top_level_node(orig, "name", "NEW").unwrap();
        assert!(out.starts_with("name: NEW\n"), "scalar must stay inline: {out}");
        // A value needing quotes stays a valid single-line scalar
        // (quote style is serde_yaml's business — assert shape, not style).
        let out2 = replace_top_level_node(orig, "name", "a: b").unwrap();
        let name_line = out2.lines().next().unwrap();
        assert!(
            name_line.starts_with("name: ") && name_line.len() > "name: ".len(),
            "quoted scalar must stay inline: {out2}"
        );
        // Parse as a generic doc (Profile requires `destination`; this test
        // only concerns the scalar line shape).
        let re: serde_yaml::Value = serde_yaml::from_str(&out2).unwrap();
        assert_eq!(re["name"].as_str(), Some("a: b"), "round-trip lost the value: {out2}");
        // Maps keep the indented block form.
        let dest = Destination {
            candidates: vec![],
            mount_point: "/mnt/b".into(),
            backups_dir: "backups".into(),
            min_free: None,
        };
        let orig3 = "name: x\ndestination:\n  mount_point: /old\n  backups_dir: old\n";
        let out3 = replace_top_level_node(orig3, "destination", &dest).unwrap();
        assert!(out3.contains("destination:\n  mount_point: /mnt/b"), "map must stay block: {out3}");
        assert!(!out3.contains("/old"), "old destination must be gone: {out3}");
    }

    /// The 2026-12-14 corruption: serde_yaml writes block sequences at
    /// column 0 (the key's own indentation), so every file the TUI
    /// re-serialized carries `sources:` followed by UNINDENTED `- ` items.
    /// The block scan used to stop at the first column-0 line — the
    /// replacement landed above the old copy instead of replacing it, and
    /// the document grew a duplicate `sources:` list (unparseable).
    #[test]
    fn replace_top_level_node_owns_column0_sequences() {
        let orig = "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n- kind: tree\n  path: /\n  name: a\n- kind: tree\n  path: /etc\n  name: b\nengines:\n  zstd_level: 6\n";
        let new_prof: Profile = serde_yaml::from_str(
            "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n    name: a\n  - path: /etc\n    name: b\n    active: false\nengines:\n  zstd_level: 6\n",
        )
        .unwrap();
        let out = replace_top_level_node(orig, "sources", &new_prof.sources).unwrap();
        // No duplicate: the old column-0 copy is gone, exactly the new list.
        assert!(
            !out.lines().any(|l| l.starts_with("- ")), 
            "no column-0 sequence items may remain:\n{out}"
        );
        assert_eq!(out.matches("- kind: tree").count(), 2, "exactly one list:\n{out}");
        let re: Profile = serde_yaml::from_str(&out)
            .unwrap_or_else(|e| panic!("must parse, got:\n{out}\n{e}"));
        assert_eq!(re.sources.len(), 2);
        assert!(re.sources[0].active());
        assert!(!re.sources[1].active(), "the flag must survive the replace");
        // Neighbors untouched.
        assert!(out.contains("name: T"));
        assert!(out.contains("zstd_level: 6"));
    }

    /// Same scan bug on the removal side: a column-0 sequence used to
    /// survive `remove_top_level_node` as stale content.
    #[test]
    fn remove_top_level_node_drops_column0_sequences() {
        let text = "name: T\nsources:\n- kind: tree\n  path: /\n  name: a\n- kind: tree\n  path: /etc\n  name: b\nengines:\n  zstd_level: 6\n";
        let out = remove_top_level_node(text, "sources").unwrap();
        assert!(!out.contains("path:"), "the stale sequence must not survive:\n{out}");
        assert!(!out.contains("name: a") && !out.contains("name: b"));
        assert!(out.contains("name: T") && out.contains("zstd_level: 6"));
    }

    /// A cleared Option / emptied list means the node must go
    /// (#18 Inc 4b): remove_top_level_node drops the key line + indented
    /// block, keeps everything else byte-for-byte (section spacing
    /// included), and the result still parses.
    #[test]
    fn remove_top_level_node_drops_only_the_block() {
        let text = "name: TEST\ndescription: hello\n\n# section note\ndestination:\n  mount_point: /mnt/backup\n";
        let out = remove_top_level_node(text, "description").unwrap();
        assert_eq!(
            out,
            "name: TEST\n\n# section note\ndestination:\n  mount_point: /mnt/backup\n",
            "only the node (and its own indented lines) may go"
        );
        // Missing key → None; same-prefix-different-key must not match.
        assert!(remove_top_level_node(text, "retention").is_none());
        assert!(remove_top_level_node("destination_extra: 1\n", "destination").is_none());
        // Node at EOF, no trailing newline → everything before survives.
        assert_eq!(remove_top_level_node("name: x\nonly:\n  a: 1\n", "only").unwrap(), "name: x\n");
        // Last node → empty doc.
        assert_eq!(remove_top_level_node("only:\n  a: 1\n", "only").unwrap(), "");
        // Indented look-alikes deeper in the doc are not top-level keys.
        let orig = "name: x\nsources:\n  - path: /\n    description: wrong\n";
        assert!(remove_top_level_node(orig, "description").is_none());
    }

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
    fn subvolumes_default_is_all() {
        let yaml = r#"
name: s
destination:
  mount_point: /mnt/x
sources:
  - path: /
    name: rootfs
"#;
        let p: Profile = serde_yaml::from_str(yaml).unwrap();
        match &p.sources[0] {
            crate::profile::SourceSpec::Tree { subvolumes, per, .. } => {
                assert_eq!(*subvolumes, SubvolumeSelection::All);
                assert!(per.is_empty());
            }
            _ => panic!("expected tree"),
        }
    }

    #[test]
    fn subvolumes_explicit_list_parses() {
        let yaml = r#"
name: s
destination:
  mount_point: /mnt/x
sources:
  - path: /
    name: rootfs
    subvolumes: [root, home, var/lib/machines]
    per:
      - subvolume: home
        zstd_level: 9
"#;
        let p: Profile = serde_yaml::from_str(yaml).unwrap();
        match &p.sources[0] {
            crate::profile::SourceSpec::Tree { subvolumes, per, .. } => {
                assert_eq!(
                    *subvolumes,
                    SubvolumeSelection::List(vec![
                        "root".into(),
                        "home".into(),
                        "var/lib/machines".into()
                    ])
                );
                assert_eq!(per.len(), 1);
                assert_eq!(per[0].subvolume, "home");
                assert_eq!(per[0].zstd_level, Some(9));
            }
            _ => panic!("expected tree"),
        }
    }

    #[test]
    fn subvolumes_round_trips_through_yaml() {
        let yaml = r#"
name: s
destination:
  mount_point: /mnt/x
sources:
  - path: /
    name: rootfs
    subvolumes: all
"#;
        let p: Profile = serde_yaml::from_str(yaml).unwrap();
        let out = serde_yaml::to_string(&p).unwrap();
        let p2: Profile = serde_yaml::from_str(&out).unwrap();
        assert_eq!(p.sources, p2.sources);
    }

    #[test]
    fn subvolumes_rejects_unknown_keyword() {
        let yaml = r#"
name: s
destination:
  mount_point: /mnt/x
sources:
  - path: /
    subvolumes: everything
"#;
        let err = serde_yaml::from_str::<Profile>(yaml).unwrap_err().to_string();
        assert!(err.contains("subvolumes"), "error should name the field: {err}");
    }

    #[test]
    fn subvolumes_reject_empty_list_entries() {
        let yaml = r#"
name: s
destination:
  mount_point: /mnt/x
sources:
  - path: /
    subvolumes: [home, ""]
"#;
        let err = serde_yaml::from_str::<Profile>(yaml).unwrap_err().to_string();
        assert!(err.contains("non-empty"), "{err}");
    }

    #[test]
    fn subvolumes_on_non_btrfs_methods_rejected() {
        let yaml = r#"
name: s
destination:
  mount_point: /mnt/x
sources:
  - path: /boot
    methods: [tar]
    subvolumes: [home]
"#;
        let err = serde_yaml::from_str::<Profile>(yaml).unwrap_err().to_string();
        assert!(err.contains("btrfs-only"), "{err}");
    }

    #[test]
    fn per_override_rejects_bad_zstd_level() {
        let yaml = r#"
name: s
destination:
  mount_point: /mnt/x
sources:
  - path: /
    per:
      - subvolume: home
        zstd_level: 99
"#;
        let err = serde_yaml::from_str::<Profile>(yaml).unwrap_err().to_string();
        assert!(err.contains("1–22"), "{err}");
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

    #[test]
    fn new_source_kinds_parse() {
        let yaml = r#"
name: kinds
destination:
  mount_point: /mnt/x
sources:
  - kind: pg_dump
    database: weather
    run_as: postgres
    category: extra
  - kind: podman_save
    images: [localhost/devenv:44]
    commit:
      container: dns
      tag: localhost/pihole-kr:backup-1
    run_as: dns
  - kind: systemd_state
  - kind: tree
    path: /boot
    methods: [squashfs]
"#;
        let p: Profile = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(p.sources.len(), 4);
        match &p.sources[0] {
            crate::profile::SourceSpec::PgDump { database, run_as, .. } => {
                assert_eq!(database, "weather");
                assert_eq!(run_as.as_deref(), Some("postgres"));
            }
            _ => panic!("sources[0] must be pg_dump"),
        }
        match &p.sources[1] {
            crate::profile::SourceSpec::PodmanSave { images, commit, run_as, .. } => {
                assert_eq!(images, &vec!["localhost/devenv:44".to_string()]);
                let c = commit.as_ref().unwrap();
                assert_eq!(c.container, "dns");
                assert_eq!(run_as.as_deref(), Some("dns"));
            }
            _ => panic!("sources[1] must be podman_save"),
        }
        match &p.sources[2] {
            crate::profile::SourceSpec::SystemdState { .. } => {}
            _ => panic!("sources[2] must be systemd_state"),
        }
        match &p.sources[3] {
            crate::profile::SourceSpec::Tree { path, methods, .. } => {
                assert_eq!(path.to_str().unwrap(), "/boot");
                assert_eq!(methods.as_deref(), Some(["squashfs".to_string()].as_slice()));
            }
            _ => panic!("sources[3] must be tree"),
        }
    }

    #[test]
    fn phase5_source_kinds_parse() {
        let yaml = r#"
name: p5
destination:
  mount_point: /mnt/x
sources:
  - kind: gpt
    device: /dev/nvme0n1
  - kind: gpt
  - kind: efi
  - kind: creds
    include: [/root/.ssh]
"#;
        let p: Profile = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(p.sources.len(), 4);
        match &p.sources[0] {
            crate::profile::SourceSpec::Gpt { device, category, .. } => {
                assert_eq!(device.as_ref().unwrap().to_str().unwrap(), "/dev/nvme0n1");
                assert_eq!(category, "boot");
            }
            _ => panic!("sources[0] must be gpt"),
        }
        match &p.sources[1] {
            crate::profile::SourceSpec::Gpt { device, .. } => assert!(device.is_none()),
            _ => panic!("sources[1] must be gpt"),
        }
        match &p.sources[2] {
            crate::profile::SourceSpec::Efi { category, .. } => assert_eq!(category, "boot"),
            _ => panic!("sources[2] must be efi"),
        }
        match &p.sources[3] {
            crate::profile::SourceSpec::Creds { include, category, .. } => {
                assert_eq!(include, &vec![PathBuf::from("/root/.ssh")]);
                assert_eq!(category, "extra");
            }
            _ => panic!("sources[3] must be creds"),
        }
    }

    #[test]
    fn phase5_kinds_reject_bad_fields() {
        // relative device
        let bad = r#"
name: x
destination:
  mount_point: /m
sources:
  - kind: gpt
    device: nvme0n1
"#;
        assert!(serde_yaml::from_str::<Profile>(bad).is_err());
        // relative creds include
        let bad2 = r#"
name: x
destination:
  mount_point: /m
sources:
  - kind: creds
    include: [root/.ssh]
"#;
        assert!(serde_yaml::from_str::<Profile>(bad2).is_err());
        // efi with a tree field
        let bad3 = r#"
name: x
destination:
  mount_point: /m
sources:
  - kind: efi
    path: /boot/efi
"#;
        assert!(serde_yaml::from_str::<Profile>(bad3).is_err());
    }

    #[test]
    fn unknown_kind_and_fields_rejected() {
        let bad_kind = r#"
name: x
destination:
  mount_point: /m
sources:
  - kind: floppy
    path: /x
"#;
        assert!(serde_yaml::from_str::<Profile>(bad_kind).is_err());
        let bad_field = r#"
name: x
destination:
  mount_point: /m
sources:
  - path: /x
    btrfs_only: true
"#;
        assert!(serde_yaml::from_str::<Profile>(bad_field).is_err());
    }

    #[test]
    fn root_source_without_gpt_flags_missing_companion() {
        // root backed up, no gpt → warn
        let no_gpt = r#"
name: x
destination:
  mount_point: /m
sources:
  - path: /
    category: os
    name: rootfs
"#;
        let p: Profile = serde_yaml::from_str(no_gpt).unwrap();
        assert!(root_source_without_gpt(&p));

        // root + gpt companion → ok
        let with_gpt = r#"
name: x
destination:
  mount_point: /m
sources:
  - path: /
    category: os
    name: rootfs
  - kind: gpt
"#;
        let p: Profile = serde_yaml::from_str(with_gpt).unwrap();
        assert!(!root_source_without_gpt(&p));

        // gpt only (no root) → not our concern
        let gpt_only = r#"
name: x
destination:
  mount_point: /m
sources:
  - kind: gpt
"#;
        let p: Profile = serde_yaml::from_str(gpt_only).unwrap();
        assert!(!root_source_without_gpt(&p));

        // non-root tree only → not our concern
        let other = r#"
name: x
destination:
  mount_point: /m
sources:
  - path: /home
    category: home
"#;
        let p: Profile = serde_yaml::from_str(other).unwrap();
        assert!(!root_source_without_gpt(&p));
    }
}
