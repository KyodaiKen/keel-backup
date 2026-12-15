//! Subvolume selection (`all` or an explicit list) and per-subvolume
//! overrides (e.g. zstd level).

use serde::{Deserialize, Serialize};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::schema::Profile;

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

    /// #06: zero selection = an explicit empty list — it parses, serializes
    /// back as `subvolumes: []`, and round-trips (the TUI's `none` writes it).
    #[test]
    fn subvolumes_empty_list_round_trips() {
        let yaml = r#"
name: s
destination:
  mount_point: /mnt/x
sources:
  - path: /
    name: rootfs
    subvolumes: []
"#;
        let p: Profile = serde_yaml::from_str(yaml).unwrap();
        match &p.sources[0] {
            crate::profile::SourceSpec::Tree { subvolumes, .. } => {
                assert_eq!(*subvolumes, SubvolumeSelection::List(vec![]));
            }
            _ => panic!("expected tree"),
        }
        let out = serde_yaml::to_string(&p).unwrap();
        assert!(out.contains("subvolumes: []"), "empty list serializes as []: {out}");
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
}
