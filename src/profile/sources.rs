//! SourceSpec: the per-source backup specification — every source kind
//! (btrfs subvolume, tree, borg, pg, podman, phase-5 capture kinds).

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use super::schema::{PodmanCommit, default_active, default_boot_category, default_category, is_active};
use super::subvolumes::{SubvolumeOverride, SubvolumeSelection};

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
        /// squashfs. The portable form is `**/name`: it matches `name` (file
        /// or dir) at any depth in GNU tar 1.35 and borg 1.4.5 (verified
        /// empirically 2026-12-14), and keel expands it to a depth ladder
        /// for squashfs-tools 4.7.4. Mind the asymmetry: a bare `name`
        /// happens to work in GNU tar (matches at any depth) but matches
        /// NOTHING in borg (borg matches patterns against the full path) —
        /// always use `**/name`. btrfs streams carry the whole subvolume —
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
    #[cfg(feature = "tui")]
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::schema::Profile;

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

        // set_active flips back and hides again (the TUI source toggle —
        // set_active only exists in tui builds).
        #[cfg(feature = "tui")]
        {
            let mut p: Profile = serde_yaml::from_str(pg).unwrap();
            p.sources[0].set_active(true);
            let s = serde_yaml::to_string(&p).unwrap();
            assert!(!s.contains("active"), "flipped-back true must hide again, got:\n{s}");
        }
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
}
