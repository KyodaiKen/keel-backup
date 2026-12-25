//! Per-source editing (#18 Inc 4c): source fields, kind-specific
//! labels/values, and the apply + parse logic for one source.

use std::path::PathBuf;
use anyhow::Result;
use keel_core::profile;

// ---- #18 Inc 4c: structured per-source editing ---------------------------

/// One editable field of a source. The leading fields are kind-specific
/// (see [`src_fields`]); Name/Category/Methods exist for every kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SrcFieldId {
    // tree
    Path,
    Excludes,
    Subvolumes,
    // pg_dump
    Database,
    User,
    Host,
    Port,
    RunAs,
    // podman_save
    Images,
    Commit,
    // gpt
    Device,
    // creds
    Include,
    // shared by every kind
    Name,
    Category,
    Methods,
}

pub(crate) struct SrcFieldDef {
    pub(crate) id: SrcFieldId,
    pub(crate) label: &'static str,
    pub(crate) optional: bool,
    pub(crate) hint: &'static str,
}

/// Every source field def (a `static` so the drill-down can hand out
/// stable references); [`src_def`] looks one up by id.
pub(crate) static SRC_ALL: [SrcFieldDef; 15] = [
    SrcFieldDef { id: SrcFieldId::Path,       label: "path",       optional: false, hint: "absolute path (starts with /) — the tree to back up" },
    SrcFieldDef { id: SrcFieldId::Excludes,   label: "excludes",   optional: true,  hint: "Enter opens the builder — bare names are promoted to `**/name` (any depth, all engines); empty clears" },
    SrcFieldDef { id: SrcFieldId::Subvolumes, label: "subvolumes", optional: true,  hint: "checkbox picker — `all` (default), specific names, or `none` = base tree only; btrfs trees only (field hidden elsewhere)" },
    SrcFieldDef { id: SrcFieldId::Database,   label: "database",   optional: false, hint: "non-empty — the database to dump" },
    SrcFieldDef { id: SrcFieldId::User,       label: "user",       optional: true,  hint: "DB user (pg_dump -U) — empty unsets" },
    SrcFieldDef { id: SrcFieldId::Host,       label: "host",       optional: true,  hint: "server host (pg_dump -h) — empty = local socket" },
    SrcFieldDef { id: SrcFieldId::Port,       label: "port",       optional: true,  hint: "number 1..=65535 (pg_dump -p) — empty unsets" },
    SrcFieldDef { id: SrcFieldId::RunAs,      label: "run_as",     optional: true,  hint: "OS user to run the tool as — empty unsets" },
    SrcFieldDef { id: SrcFieldId::Images,     label: "images",     optional: true,  hint: "comma-separated image refs — empty clears" },
    SrcFieldDef { id: SrcFieldId::Commit,     label: "commit",     optional: true,  hint: "container:tag committed before the save — empty unsets" },
    SrcFieldDef { id: SrcFieldId::Device,     label: "device",     optional: true,  hint: "whole disk — `nvme0n1` is saved as `/dev/nvme0n1`; empty = auto (disk of /)" },
    SrcFieldDef { id: SrcFieldId::Include,    label: "include",    optional: true,  hint: "comma-separated absolute paths — empty clears (baseline stays)" },
    SrcFieldDef { id: SrcFieldId::Name,       label: "name",       optional: true,  hint: "free label for logs and the manifest — empty unsets" },
    SrcFieldDef { id: SrcFieldId::Category,   label: "category",   optional: false, hint: "dropdown — os, home, extra, boot, or custom…" },
    SrcFieldDef { id: SrcFieldId::Methods,    label: "methods",    optional: true,  hint: "checkbox picker — none checked = kind default" },
];

pub(crate) fn src_def(id: SrcFieldId) -> &'static SrcFieldDef {
    SRC_ALL.iter().find(|f| f.id == id).expect("every SrcFieldId has a def")
}

/// The valid method names for `methods` lists (same set the engines use).
pub(crate) const SRC_METHODS: [&str; 4] = ["btrfs", "borg", "tar", "squashfs"];

/// The editable fields of one source: the kind-specific ones first, then
/// the shared tail (name, category, methods).
pub(crate) fn src_fields(spec: &profile::SourceSpec) -> Vec<&'static SrcFieldDef> {
    let mut ids: Vec<SrcFieldId> = Vec::new();
    match spec {
        profile::SourceSpec::Tree { path, .. } => {
            ids.extend([SrcFieldId::Path, SrcFieldId::Excludes]);
            // #06 (field test): subvolumes only exist on btrfs — on any
            // other filesystem the field is hidden, not refused on open.
            if keel_core::detect::fs_type(path).as_deref() == Some("btrfs") {
                ids.push(SrcFieldId::Subvolumes);
            }
        }
        profile::SourceSpec::PgDump { .. } => {
            ids.extend([
                SrcFieldId::Database,
                SrcFieldId::User,
                SrcFieldId::Host,
                SrcFieldId::Port,
                SrcFieldId::RunAs,
            ]);
        }
        profile::SourceSpec::PodmanSave { .. } => {
            ids.extend([SrcFieldId::Images, SrcFieldId::Commit, SrcFieldId::RunAs]);
        }
        profile::SourceSpec::Gpt { .. } => ids.push(SrcFieldId::Device),
        profile::SourceSpec::Creds { .. } => ids.push(SrcFieldId::Include),
        profile::SourceSpec::SystemdState { .. } | profile::SourceSpec::Efi { .. } => {}
    }
    ids.extend([SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]);
    ids.iter().map(|id| src_def(*id)).collect()
}

/// `kind:` name of a source (for labels and the drill-down title).
pub(crate) fn source_kind(spec: &profile::SourceSpec) -> &'static str {
    match spec {
        profile::SourceSpec::Tree { .. } => "tree",
        profile::SourceSpec::PgDump { .. } => "pg_dump",
        profile::SourceSpec::PodmanSave { .. } => "podman_save",
        profile::SourceSpec::SystemdState { .. } => "systemd_state",
        profile::SourceSpec::Gpt { .. } => "gpt",
        profile::SourceSpec::Efi { .. } => "efi",
        profile::SourceSpec::Creds { .. } => "creds",
    }
}

/// Ellipsize to at most `max` chars (the last one being `…`).
pub(crate) fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// One-line identity for the sources section: `[kind] ident · category
/// (name)` — `ident` is the thing that makes this source recognisable
/// (path, database, images, …), ellipsized to 48 chars.
pub(crate) fn source_label(spec: &profile::SourceSpec) -> String {
    let ident = match spec {
        profile::SourceSpec::Tree { path, .. } => path.display().to_string(),
        profile::SourceSpec::PgDump { database, .. } => database.clone(),
        profile::SourceSpec::PodmanSave { images, commit, .. } => {
            let mut parts: Vec<String> = Vec::new();
            if !images.is_empty() {
                parts.push(images.join(", "));
            }
            if let Some(c) = commit {
                parts.push(format!("{}:{}", c.container, c.tag));
            }
            if parts.is_empty() {
                "—".to_string()
            } else {
                parts.join(" + ")
            }
        }
        profile::SourceSpec::SystemdState { .. } | profile::SourceSpec::Efi { .. } => "—".to_string(),
        profile::SourceSpec::Gpt { device, .. } => device
            .as_ref()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "(auto disk)".to_string()),
        profile::SourceSpec::Creds { include, .. } => {
            if include.is_empty() {
                "baseline".to_string()
            } else {
                format!("{} extra", include.len())
            }
        }
    };
    let ident = ellipsize(&ident, 48);
    let mut out = format!("[{}] {ident}", source_kind(spec));
    let cat = spec.category();
    if !cat.is_empty() {
        out.push_str(&format!(" · {cat}"));
    }
    if let Some(n) = spec.name() {
        out.push_str(&format!(" ({n})"));
    }
    out
}

/// The current value of a source field as editable text (empty = unset).
pub(crate) fn src_field_value(id: SrcFieldId, spec: &profile::SourceSpec) -> String {
    match id {
        SrcFieldId::Path => match spec {
            profile::SourceSpec::Tree { path, .. } => path.display().to_string(),
            _ => String::new(),
        },
        SrcFieldId::Excludes => match spec {
            profile::SourceSpec::Tree { excludes, .. } => excludes.join(", "),
            _ => String::new(),
        },
        SrcFieldId::Subvolumes => match spec {
            profile::SourceSpec::Tree { subvolumes, .. } => match subvolumes {
                profile::SubvolumeSelection::All => "all".to_string(),
                // #06: an explicit empty list = zero selection.
                profile::SubvolumeSelection::List(v) if v.is_empty() => "none".to_string(),
                profile::SubvolumeSelection::List(v) => v.join(", "),
            },
            _ => String::new(),
        },
        SrcFieldId::Database => match spec {
            profile::SourceSpec::PgDump { database, .. } => database.clone(),
            _ => String::new(),
        },
        SrcFieldId::User => match spec {
            profile::SourceSpec::PgDump { user, .. } => user.clone().unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Host => match spec {
            profile::SourceSpec::PgDump { host, .. } => host.clone().unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Port => match spec {
            profile::SourceSpec::PgDump { port, .. } => port.map(|p| p.to_string()).unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::RunAs => match spec {
            profile::SourceSpec::PgDump { run_as, .. } => run_as.clone().unwrap_or_default(),
            profile::SourceSpec::PodmanSave { run_as, .. } => run_as.clone().unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Images => match spec {
            profile::SourceSpec::PodmanSave { images, .. } => images.join(", "),
            _ => String::new(),
        },
        SrcFieldId::Commit => match spec {
            profile::SourceSpec::PodmanSave { commit, .. } => commit
                .as_ref()
                .map(|c| format!("{}:{}", c.container, c.tag))
                .unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Device => match spec {
            profile::SourceSpec::Gpt { device, .. } => device
                .as_ref()
                .map(|d| d.display().to_string())
                .unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Include => match spec {
            profile::SourceSpec::Creds { include, .. } => include
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            _ => String::new(),
        },
        SrcFieldId::Name => spec.name().unwrap_or_default(),
        SrcFieldId::Category => spec.category(),
        SrcFieldId::Methods => methods_of(spec).map(|m| m.join(", ")).unwrap_or_default(),
    }
}

/// The `methods` list of any kind (None = the kind default applies).
pub(crate) fn methods_of(spec: &profile::SourceSpec) -> Option<&Vec<String>> {
    match spec {
        profile::SourceSpec::Tree { methods, .. } => methods.as_ref(),
        profile::SourceSpec::PgDump { methods, .. } => methods.as_ref(),
        profile::SourceSpec::PodmanSave { methods, .. } => methods.as_ref(),
        profile::SourceSpec::SystemdState { methods, .. } => methods.as_ref(),
        profile::SourceSpec::Gpt { methods, .. } => methods.as_ref(),
        profile::SourceSpec::Efi { methods, .. } => methods.as_ref(),
        profile::SourceSpec::Creds { methods, .. } => methods.as_ref(),
    }
}

pub(crate) fn set_name(spec: &mut profile::SourceSpec, v: Option<String>) {
    match spec {
        profile::SourceSpec::Tree { name, .. } => *name = v,
        profile::SourceSpec::PgDump { name, .. } => *name = v,
        profile::SourceSpec::PodmanSave { name, .. } => *name = v,
        profile::SourceSpec::SystemdState { name, .. } => *name = v,
        profile::SourceSpec::Gpt { name, .. } => *name = v,
        profile::SourceSpec::Efi { name, .. } => *name = v,
        profile::SourceSpec::Creds { name, .. } => *name = v,
    }
}

pub(crate) fn set_category(spec: &mut profile::SourceSpec, v: String) {
    match spec {
        profile::SourceSpec::Tree { category, .. } => *category = v,
        profile::SourceSpec::PgDump { category, .. } => *category = v,
        profile::SourceSpec::PodmanSave { category, .. } => *category = v,
        profile::SourceSpec::SystemdState { category, .. } => *category = v,
        profile::SourceSpec::Gpt { category, .. } => *category = v,
        profile::SourceSpec::Efi { category, .. } => *category = v,
        profile::SourceSpec::Creds { category, .. } => *category = v,
    }
}

pub(crate) fn set_methods(spec: &mut profile::SourceSpec, v: Option<Vec<String>>) {
    match spec {
        profile::SourceSpec::Tree { methods, .. } => *methods = v,
        profile::SourceSpec::PgDump { methods, .. } => *methods = v,
        profile::SourceSpec::PodmanSave { methods, .. } => *methods = v,
        profile::SourceSpec::SystemdState { methods, .. } => *methods = v,
        profile::SourceSpec::Gpt { methods, .. } => *methods = v,
        profile::SourceSpec::Efi { methods, .. } => *methods = v,
        profile::SourceSpec::Creds { methods, .. } => *methods = v,
    }
}

/// Comma-split a list field: trim every entry, reject empty ones (a stray
/// comma is a typo, not a silent drop). Empty input = empty list.
pub(crate) fn parse_items(raw: &str) -> Result<Vec<String>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in t.split(',') {
        let p = part.trim();
        if p.is_empty() {
            return Err("list entries must not be empty (stray comma?)".into());
        }
        out.push(p.to_string());
    }
    Ok(out)
}

/// Same as [`parse_items`] but every entry must be a known method name;
/// empty input = None (the kind default applies). `allow_plain` is false
/// for trees — `plain` only makes sense for kind sources (plan.rs refuses
/// it on trees too).
pub(crate) fn parse_method_list(raw: &str, allow_plain: bool) -> Result<Option<Vec<String>>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let items = parse_items(t)?;
    let mut valid = SRC_METHODS.to_vec();
    if allow_plain {
        valid.push("plain");
    }
    for it in &items {
        if it == "plain" && !allow_plain {
            return Err(
                "method `plain` only makes sense for kind sources (gpt/efi/creds/…) — a tree's backup must be packaged (btrfs, borg, tar, squashfs)"
                    .into(),
            );
        }
        if !valid.contains(&it.as_str()) {
            return Err(format!("unknown method {it:?} — valid: {}", valid.join(", ")));
        }
    }
    Ok(Some(items))
}

/// Validate + apply typed text to one source field. Err = user-facing
/// message (the input stays open on refusal). Empty input unsets the
/// optional fields; everything else is strict.
pub(crate) fn src_field_apply(id: SrcFieldId, spec: &mut profile::SourceSpec, raw: &str) -> Result<(), String> {
    let t = raw.trim();
    match id {
        SrcFieldId::Path => {
            if t.is_empty() {
                return Err("path must not be empty".into());
            }
            if !t.starts_with('/') {
                return Err(format!("path must be absolute — start with / (got {t:?})"));
            }
            if let profile::SourceSpec::Tree { path, .. } = spec {
                *path = PathBuf::from(t);
            }
        }
        SrcFieldId::Excludes => {
            let items = parse_items(t)?;
            if let profile::SourceSpec::Tree { excludes, .. } = spec {
                *excludes = items;
            }
        }
        SrcFieldId::Subvolumes => {
            let sel = if t.is_empty() || t == "all" {
                profile::SubvolumeSelection::All
            } else if t == "none" {
                // #06: zero selection — base tree capture only, no nested
                // btrfs-send streams. (`none` as a literal subvolume name
                // is not expressible; the sentinel is reserved.)
                profile::SubvolumeSelection::List(Vec::new())
            } else {
                profile::SubvolumeSelection::List(parse_items(t)?)
            };
            // Granularity is btrfs-only (the file validator refuses a tree
            // that pins `subvolumes`/`per` on a methods list without btrfs —
            // Kyo's TUI trap, 2026-12-18). Refuse to CREATE that state here;
            // `all` stays allowed (it is the non-granular default).
            if sel != profile::SubvolumeSelection::All {
                if let profile::SourceSpec::Tree { methods, .. } = spec {
                    let pinned_without_btrfs = methods
                        .as_ref()
                        .is_some_and(|m| !m.iter().any(|x| x == "btrfs"));
                    if pinned_without_btrfs {
                        return Err(
                            "subvolumes are btrfs-only — this source's methods list has no \
                             `btrfs` (add btrfs to the methods, or set subvolumes = all)"
                                .into(),
                        );
                    }
                }
            }
            if let profile::SourceSpec::Tree { subvolumes, .. } = spec {
                *subvolumes = sel;
            }
        }
        SrcFieldId::Database => {
            if t.is_empty() {
                return Err("database must not be empty".into());
            }
            if let profile::SourceSpec::PgDump { database, .. } = spec {
                *database = t.to_string();
            }
        }
        SrcFieldId::User => {
            if let profile::SourceSpec::PgDump { user, .. } = spec {
                *user = if t.is_empty() { None } else { Some(t.to_string()) };
            }
        }
        SrcFieldId::Host => {
            if let profile::SourceSpec::PgDump { host, .. } = spec {
                *host = if t.is_empty() { None } else { Some(t.to_string()) };
            }
        }
        SrcFieldId::Port => {
            if let profile::SourceSpec::PgDump { port, .. } = spec {
                if t.is_empty() {
                    *port = None;
                } else {
                    let v: u16 = t.parse().map_err(|_| {
                        format!("port must be a number 1..=65535 or empty to unset (got {t:?})")
                    })?;
                    if v == 0 {
                        return Err(format!("port must be 1..=65535 or empty to unset (got {v})"));
                    }
                    *port = Some(v);
                }
            }
        }
        SrcFieldId::RunAs => match spec {
            profile::SourceSpec::PgDump { run_as, .. } => {
                *run_as = if t.is_empty() { None } else { Some(t.to_string()) };
            }
            profile::SourceSpec::PodmanSave { run_as, .. } => {
                *run_as = if t.is_empty() { None } else { Some(t.to_string()) };
            }
            _ => {}
        },
        SrcFieldId::Images => {
            let items = parse_items(t)?;
            if let profile::SourceSpec::PodmanSave { images, .. } = spec {
                *images = items;
            }
        }
        SrcFieldId::Commit => {
            if let profile::SourceSpec::PodmanSave { commit, .. } = spec {
                if t.is_empty() {
                    *commit = None;
                } else {
                    let (c, tag) = t
                        .split_once(':')
                        .ok_or_else(|| format!("commit must be container:tag (got {t:?})"))?;
                    let (c, tag) = (c.trim(), tag.trim());
                    if c.is_empty() || tag.is_empty() {
                        return Err(format!(
                            "commit must be container:tag with both sides non-empty (got {t:?})"
                        ));
                    }
                    *commit = Some(profile::PodmanCommit {
                        container: c.to_string(),
                        tag: tag.to_string(),
                    });
                }
            }
        }
        SrcFieldId::Device => {
            if let profile::SourceSpec::Gpt { device, .. } = spec {
                // The YAML form must be absolute — a bare disk name is
                // saved as /dev/<name> so a reload still parses.
                *device = if t.is_empty() {
                    None
                } else if t.starts_with('/') {
                    Some(PathBuf::from(t))
                } else {
                    Some(PathBuf::from(format!("/dev/{t}")))
                };
            }
        }
        SrcFieldId::Include => {
            let items = parse_items(t)?;
            for it in &items {
                if !it.starts_with('/') {
                    return Err(format!("include entries must be absolute paths (got {it:?})"));
                }
            }
            if let profile::SourceSpec::Creds { include, .. } = spec {
                *include = items.into_iter().map(PathBuf::from).collect();
            }
        }
        SrcFieldId::Name => set_name(spec, if t.is_empty() { None } else { Some(t.to_string()) }),
        SrcFieldId::Category => {
            if t.is_empty() {
                return Err("category must not be empty".into());
            }
            set_category(spec, t.to_string());
        }
        SrcFieldId::Methods => {
            // `plain` is a kind-source method; trees must be packaged.
            let allow_plain = !matches!(spec, profile::SourceSpec::Tree { .. });
            set_methods(spec, parse_method_list(t, allow_plain)?);
            // Kyo's TUI trap (2026-12-18): the file validator refuses a tree
            // source whose pinned methods lack `btrfs` while it still carries
            // `subvolumes`/`per` (btrfs-only fields). The in-memory Profile
            // has no validation, so without this the editor could produce a
            // state that saves to an unloadable file. Clear the granularity
            // fields when btrfs leaves a pinned methods list — they cannot
            // apply without it. (The save-time round-trip check in
            // profile_save.rs is the backstop for any other path.)
            if let profile::SourceSpec::Tree { methods, subvolumes, per, .. } = spec {
                let pinned_without_btrfs = methods
                    .as_ref()
                    .is_some_and(|m| !m.iter().any(|x| x == "btrfs"));
                if pinned_without_btrfs
                    && (*subvolumes != profile::SubvolumeSelection::All || !per.is_empty())
                {
                    *subvolumes = profile::SubvolumeSelection::All;
                    per.clear();
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One source per kind (YAML-built, so the custom deserializer paths are
    /// covered too) — the shared field-tail + label tests work off this.
    fn all_kinds_sources() -> Vec<profile::SourceSpec> {
        serde_yaml::from_str(
            r#"
- path: /
  name: rootfs
- database: mydb
- images: ["localhost/devenv:44"]
  commit:
    container: web
    tag: snap1
- kind: gpt
- kind: creds
  include: [/etc/ssh]
- kind: efi
- kind: systemd_state
"#,
        )
        .expect("all-kind sources must parse")
    }

    /// The drill-down field list is kind-specific: the kind's own fields
    /// first, then the shared tail (name, category, methods) for EVERY kind
    /// — efi/systemd_state have no kind-specific fields at all (#18 Inc 4c).
    #[test]
    fn src_fields_are_kind_specific_plus_shared_tail() {
        let specs = all_kinds_sources();
        assert_eq!(specs.len(), 7, "one per kind");
        let ids = |spec: &profile::SourceSpec| -> Vec<SrcFieldId> {
            src_fields(spec).iter().map(|f| f.id).collect()
        };

        // #06: the subvolumes row only exists on btrfs hosts.
        let host_btrfs =
            keel_core::detect::fs_type(std::path::Path::new("/")).as_deref() == Some("btrfs");
        let mut tree_ids = vec![SrcFieldId::Path, SrcFieldId::Excludes];
        if host_btrfs {
            tree_ids.push(SrcFieldId::Subvolumes);
        }
        tree_ids.extend([SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]);
        assert_eq!(ids(&specs[0]), tree_ids);
        assert_eq!(
            ids(&specs[1]),
            vec![
                SrcFieldId::Database, SrcFieldId::User, SrcFieldId::Host, SrcFieldId::Port,
                SrcFieldId::RunAs, SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods
            ]
        );
        assert_eq!(
            ids(&specs[2]),
            vec![
                SrcFieldId::Images, SrcFieldId::Commit, SrcFieldId::RunAs,
                SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods
            ]
        );
        assert_eq!(
            ids(&specs[3]),
            vec![SrcFieldId::Device, SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]
        );
        assert_eq!(
            ids(&specs[4]),
            vec![SrcFieldId::Include, SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]
        );
        // efi + systemd_state: the shared tail IS the whole list.
        assert_eq!(
            ids(&specs[5]),
            vec![SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]
        );
        assert_eq!(
            ids(&specs[6]),
            vec![SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]
        );
    }

    /// Field values round-trip (value → text → apply → value) and every
    /// validation rule refuses + leaves the spec untouched (#18 Inc 4c).
    #[test]
    fn src_field_values_roundtrip_and_refusals() {
        // ---- tree ---------------------------------------------------------
        let tree: profile::SourceSpec =
            serde_yaml::from_str("path: /srv\nname: rootfs\nexcludes: [cache, tmp]").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Path, &tree), "/srv");
        assert_eq!(src_field_value(SrcFieldId::Excludes, &tree), "cache, tmp");
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &tree), "all");
        assert_eq!(src_field_value(SrcFieldId::Name, &tree), "rootfs");
        assert_eq!(src_field_value(SrcFieldId::Category, &tree), "extra");
        assert_eq!(src_field_value(SrcFieldId::Methods, &tree), "");

        let mut t = tree.clone();
        assert!(src_field_apply(SrcFieldId::Path, &mut t, "nope").is_err());
        assert!(
            src_field_apply(SrcFieldId::Path, &mut t, "").unwrap_err().contains("empty"),
            "empty path refusal must say so"
        );
        assert_eq!(src_field_value(SrcFieldId::Path, &t), "/srv", "a refused edit changes nothing");
        src_field_apply(SrcFieldId::Path, &mut t, "  /etc  ").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Path, &t), "/etc", "input is trimmed");

        assert!(src_field_apply(SrcFieldId::Excludes, &mut t, "a, , b").is_err(), "stray comma refused");
        assert!(src_field_apply(SrcFieldId::Excludes, &mut t, "a,").is_err(), "trailing comma refused");
        src_field_apply(SrcFieldId::Excludes, &mut t, "a, b").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Excludes, &t), "a, b");
        src_field_apply(SrcFieldId::Excludes, &mut t, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Excludes, &t), "", "empty clears the list");

        src_field_apply(SrcFieldId::Subvolumes, &mut t, "@, home").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t), "@, home");
        src_field_apply(SrcFieldId::Subvolumes, &mut t, "all").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t), "all");
        // #06: the `none` sentinel = zero selection (empty list); empty
        // text still means `all` (unchanged legacy mapping).
        src_field_apply(SrcFieldId::Subvolumes, &mut t, "none").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t), "none");
        match &t {
            profile::SourceSpec::Tree { subvolumes, .. } => {
                assert_eq!(*subvolumes, profile::SubvolumeSelection::List(vec![]));
            }
            _ => panic!("expected tree"),
        }
        src_field_apply(SrcFieldId::Subvolumes, &mut t, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t), "all", "empty text = all (unchanged)");

        // ---- pg_dump -------------------------------------------------------
        let mut pg: profile::SourceSpec = serde_yaml::from_str("database: mydb").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Database, &pg), "mydb");
        assert_eq!(src_field_value(SrcFieldId::User, &pg), "");
        assert_eq!(src_field_value(SrcFieldId::Port, &pg), "");
        assert!(src_field_apply(SrcFieldId::Database, &mut pg, "").is_err(), "database must not be empty");
        src_field_apply(SrcFieldId::User, &mut pg, "kyo").unwrap();
        assert_eq!(src_field_value(SrcFieldId::User, &pg), "kyo");
        src_field_apply(SrcFieldId::User, &mut pg, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::User, &pg), "", "empty unsets the optional field");
        assert!(src_field_apply(SrcFieldId::Port, &mut pg, "abc").is_err());
        assert!(src_field_apply(SrcFieldId::Port, &mut pg, "0").is_err());
        assert!(src_field_apply(SrcFieldId::Port, &mut pg, "65536").is_err());
        src_field_apply(SrcFieldId::Port, &mut pg, "5432").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Port, &pg), "5432");
        src_field_apply(SrcFieldId::Port, &mut pg, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Port, &pg), "");

        // ---- podman_save ----------------------------------------------------
        let mut ps: profile::SourceSpec =
            serde_yaml::from_str("images: [\"localhost/devenv:44\"]").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Images, &ps), "localhost/devenv:44");
        assert_eq!(src_field_value(SrcFieldId::Commit, &ps), "");
        assert!(src_field_apply(SrcFieldId::Commit, &mut ps, "nocolon").is_err());
        assert!(src_field_apply(SrcFieldId::Commit, &mut ps, ":tag").is_err());
        assert!(src_field_apply(SrcFieldId::Commit, &mut ps, "con:").is_err());
        src_field_apply(SrcFieldId::Commit, &mut ps, "web: snap1").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Commit, &ps), "web:snap1", "container:tag is normalized");
        src_field_apply(SrcFieldId::Commit, &mut ps, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Commit, &ps), "");
        src_field_apply(SrcFieldId::Images, &mut ps, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Images, &ps), "");

        // ---- gpt: bare disk names are saved as /dev/<name> ------------------
        let mut gpt: profile::SourceSpec = serde_yaml::from_str("kind: gpt").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Device, &gpt), "");
        src_field_apply(SrcFieldId::Device, &mut gpt, "nvme0n1").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Device, &gpt), "/dev/nvme0n1", "bare name normalized");
        src_field_apply(SrcFieldId::Device, &mut gpt, "/dev/sda").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Device, &gpt), "/dev/sda", "absolute kept");
        src_field_apply(SrcFieldId::Device, &mut gpt, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Device, &gpt), "", "empty unsets (auto disk)");

        // ---- creds: include entries must be absolute -------------------------
        let mut cr: profile::SourceSpec = serde_yaml::from_str("kind: creds").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Include, &cr), "");
        assert!(src_field_apply(SrcFieldId::Include, &mut cr, "etc/ssh").is_err());
        src_field_apply(SrcFieldId::Include, &mut cr, "/etc/ssh, /root/.gnupg").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Include, &cr), "/etc/ssh, /root/.gnupg");
        src_field_apply(SrcFieldId::Include, &mut cr, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Include, &cr), "");

        // ---- shared tail: category required, name free, methods validated ----
        let mut efi: profile::SourceSpec = serde_yaml::from_str("kind: efi").unwrap();
        assert!(src_field_apply(SrcFieldId::Category, &mut efi, "").is_err(), "category must not be empty");
        src_field_apply(SrcFieldId::Category, &mut efi, " boot ").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Category, &efi), "boot");
        src_field_apply(SrcFieldId::Name, &mut efi, "esp").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Name, &efi), "esp");
        src_field_apply(SrcFieldId::Name, &mut efi, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Name, &efi), "", "empty name unsets");
        assert!(src_field_apply(SrcFieldId::Methods, &mut efi, "tar, rsync").is_err(), "unknown method refused");
        src_field_apply(SrcFieldId::Methods, &mut efi, "btrfs, tar").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Methods, &efi), "btrfs, tar");
        src_field_apply(SrcFieldId::Methods, &mut efi, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Methods, &efi), "", "empty = kind default");
    }

    /// The sources-section row: `[kind] ident · category (name)` — the ident
    /// is the recognisable part (path/database/images/device), ellipsized to
    /// 48 chars (#18 Inc 4c, Kyo's glance-at-a-glance ask).
    #[test]
    fn source_label_shows_kind_ident_category_name() {
        let specs: Vec<profile::SourceSpec> = serde_yaml::from_str(
            r#"
- path: /
  name: rootfs
- images: ["localhost/devenv:44"]
  commit:
    container: web
    tag: snap1
- kind: creds
- kind: gpt
- kind: efi
- path: /very/long/path/that/goes/on/and/on/and/on/past/the/ellipsize/limit/for/sure/yes
"#,
        )
        .unwrap();
        assert_eq!(source_label(&specs[0]), "[tree] / · extra (rootfs)");
        assert_eq!(
            source_label(&specs[1]),
            "[podman_save] localhost/devenv:44 + web:snap1 · extra"
        );
        assert_eq!(source_label(&specs[2]), "[creds] baseline · extra");
        assert_eq!(source_label(&specs[3]), "[gpt] (auto disk) · boot");
        assert_eq!(source_label(&specs[4]), "[efi] — · boot");
        let l = source_label(&specs[5]);
        assert!(l.contains('…'), "long idents ellipsize, got: {l}");
        assert!(l.starts_with("[tree] /very"), "got: {l}");
        assert!(l.ends_with(" · extra"), "got: {l}");
    }

    /// `plain` is valid for kind sources and refused for trees — the Inc
    /// 4c text validation wrongly rejected it everywhere; the pickers only
    /// offer it where it works.
    #[test]
    fn plain_method_kind_vs_tree() {
        let mut efi: profile::SourceSpec = serde_yaml::from_str("kind: efi").unwrap();
        src_field_apply(SrcFieldId::Methods, &mut efi, "plain").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Methods, &efi), "plain");
        let mut tree: profile::SourceSpec = serde_yaml::from_str("path: /").unwrap();
        let err = src_field_apply(SrcFieldId::Methods, &mut tree, "plain").unwrap_err();
        assert!(err.contains("plain"), "got: {err}");
        assert!(src_field_apply(SrcFieldId::Methods, &mut tree, "tar").is_ok());
    }

    /// Kyo's TUI trap (2026-12-18): the file validator refuses a tree whose
    /// PINNED methods lack `btrfs` while it carries `subvolumes`/`per`
    /// (btrfs-only) — but the in-memory Profile has no validation, so the
    /// editor could produce a state that saved to an unloadable file and
    /// bricked the TUI. The Methods edit clears the granularity fields;
    /// the Subvolumes edit refuses to create them.
    #[test]
    fn btrfs_only_granularity_guards() {
        // 1. btrfs leaves a pinned methods list → granular fields cleared.
        let mut t: profile::SourceSpec =
            serde_yaml::from_str("path: /\nsubvolumes: [root, home]\n").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t), "root, home");
        src_field_apply(SrcFieldId::Methods, &mut t, "borg").unwrap();
        assert_eq!(
            src_field_value(SrcFieldId::Subvolumes, &t),
            "all",
            "granularity must be cleared when btrfs leaves the pinned methods"
        );
        // The result must survive the real file validator.
        let y = serde_yaml::to_string(&t).unwrap();
        serde_yaml::from_str::<profile::SourceSpec>(&y)
            .unwrap_or_else(|e| panic!("cleared state must load back: {e}\n{y}"));

        // 2. Same for a `per` override (no field editor — check the YAML).
        let mut t: profile::SourceSpec =
            serde_yaml::from_str("path: /\nper:\n- subvolume: home\n  zstd_level: 9\n").unwrap();
        src_field_apply(SrcFieldId::Methods, &mut t, "tar").unwrap();
        let y = serde_yaml::to_string(&t).unwrap();
        assert!(!y.contains("per:"), "per must be cleared with btrfs, got: {y}");
        serde_yaml::from_str::<profile::SourceSpec>(&y)
            .unwrap_or_else(|e| panic!("cleared state must load back: {e}\n{y}"));

        // 3. UNPINNED methods (kind default) keep the granularity — the
        //    validator only refuses PINNED lists without btrfs.
        let mut t: profile::SourceSpec =
            serde_yaml::from_str("path: /\nsubvolumes: [root]\n").unwrap();
        src_field_apply(SrcFieldId::Methods, &mut t, "").unwrap(); // "" = kind default
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t), "root", "unpinned methods must not clear");

        // 4. The Subvolumes edit refuses to CREATE the invalid state…
        let mut t: profile::SourceSpec =
            serde_yaml::from_str("path: /\nmethods: [borg]\n").unwrap();
        let err = src_field_apply(SrcFieldId::Subvolumes, &mut t, "root, home").unwrap_err();
        assert!(err.contains("btrfs-only"), "got: {err}");
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t), "all", "a refused edit changes nothing");
        // …but `all` (the non-granular default) stays allowed.
        src_field_apply(SrcFieldId::Subvolumes, &mut t, "all").unwrap();
        // …and with btrfs IN the methods, granular edits work as before.
        let mut t2: profile::SourceSpec =
            serde_yaml::from_str("path: /\nmethods: [btrfs, borg]\n").unwrap();
        src_field_apply(SrcFieldId::Subvolumes, &mut t2, "root, home").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t2), "root, home");
    }
}
