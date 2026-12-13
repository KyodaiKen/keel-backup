//! Multi-subvolume btrfs send planning — the pure core of the engine.
//!
//! Given the subvolumes that actually exist on a btrfs device (discovered by
//! `detect::find_nested_subvolumes`) and a profile's `subvolumes:` selection
//! plus `per:` overrides, this produces the ordered set of subvolumes to send
//! and each one's zstd level.
//!
//! Why the ordering matters: `btrfs receive` of a subvolume requires its
//! parent subvolume to already exist at the receive location. So we always
//! emit **ancestors before descendants**, and we **auto-include ancestors** of
//! any selected subvolume (a child can't be restored without its parent), even
//! when the profile only names the child.
//!
//! This is filesystem-agnostic in the sense that it operates purely on
//! subvolume *names* (relative to the device top-level) — it does not assume
//! anything about the block layer, and the same ordering/zstd logic applies
//! whether the device is a single disk or a btrfs RAID0/RAID1 array.

use crate::profile::{SubvolumeOverride, SubvolumeSelection};

/// One subvolume to send, in send order, with its resolved zstd level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendTarget {
    /// Name relative to the device top-level (e.g. `home`, `var/lib/machines`).
    /// The top-level (fs root) subvolume is the empty string.
    pub name: String,
    /// zstd level for this subvolume's stream (its `per:` override, else the
    /// profile default).
    pub zstd_level: u8,
}

/// Proper ancestors of a subvolume name, shallowest first.
///
/// `var/lib/machines` → `["var", "var/lib"]`; `home` → `[]`; `` (root) → `[]`.
pub fn ancestors(name: &str) -> Vec<String> {
    let parts: Vec<&str> = name.split('/').collect();
    (1..parts.len()).map(|i| parts[..i].join("/")).collect()
}

/// Order subvolume names so ancestors always precede descendants.
///
/// Sorts by (depth, name): shallower (shallower = fewer `/`) first, which is
/// exactly the "parent before child" order `btrfs receive` needs. Within the
/// same depth, names sort lexicographically for determinism.
pub fn order_ancestors_first(names: &[String]) -> Vec<String> {
    let mut v = names.to_vec();
    v.sort_by(|a, b| {
        a.matches('/').count()
            .cmp(&b.matches('/').count())
            .then_with(|| a.cmp(b))
    });
    v
}

/// Resolve the ordered, zstd-resolved set of subvolumes to send for a btrfs
/// source.
///
/// - `discovered`   = subvolume names actually on the device (relative to the
///                    top-level; the top-level root itself is the empty string).
/// - `selection`    = `All` or an explicit list of names.
/// - `per`          = per-subvolume zstd overrides.
/// - `default_zstd` = fallback level when a subvolume has no override.
///
/// Guarantees:
/// - Ancestors precede descendants (receive-safe order).
/// - Ancestors of a selected subvolume that are themselves discovered
///   subvolumes are auto-included (a child can't be restored without its
///   parent subvolume chain). Ancestors that are plain directories (not in
///   `discovered`) are NOT send targets — snapshotting them fails with
///   "Not a Btrfs subvolume" (bedroom-PC: `/mnt` is a directory, `/mnt/data`
///   a subvolume); the child's own send stream carries its full path.
/// - Names in `selection` that aren't in `discovered` are dropped (a name
///   that doesn't exist can't be sent); empty names are ignored.
/// - Each subvolume's zstd level = its `per:` override, else `default_zstd`.
pub fn send_plan(
    discovered: &[String],
    selection: &SubvolumeSelection,
    per: &[SubvolumeOverride],
    default_zstd: u8,
) -> Vec<SendTarget> {
    // 1) Which names to back up (drop empties and names that don't exist).
    let mut chosen: Vec<String> = match selection {
        SubvolumeSelection::All => discovered.to_vec(),
        SubvolumeSelection::List(names) => names
            .iter()
            .filter(|n| !n.trim().is_empty() && discovered.contains(n))
            .cloned()
            .collect(),
    };
    chosen.retain(|n| !n.trim().is_empty());

    // 2) Auto-include ancestors of every chosen subvolume — but only those
    // that are themselves real subvolumes (present in `discovered`). An
    // ancestor that is just a directory inside its parent subvolume is not
    // sendable; snapshotting it fails ("Not a Btrfs subvolume", EINVAL).
    let mut with_ancestors: Vec<String> = chosen.clone();
    for n in &chosen {
        for a in ancestors(n) {
            if discovered.contains(&a) && !with_ancestors.contains(&a) {
                with_ancestors.push(a);
            }
        }
    }

    // 3) Order ancestors-first (sort groups duplicates adjacently, then dedup).
    let mut names = order_ancestors_first(&with_ancestors);
    names.dedup();

    // 4) Resolve each subvolume's zstd level.
    names
        .into_iter()
        .map(|n| SendTarget {
            name: n.clone(),
            zstd_level: per
                .iter()
                .find(|o| o.subvolume == n)
                .and_then(|o| o.zstd_level)
                .unwrap_or(default_zstd),
        })
        .collect()
}

/// A nested subvolume resolved to everything the engine needs to send it:
/// its relative name, its absolute on-disk path, the zstd level for its
/// stream, and the artifact path (relative to the day dir).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendTargetResolved {
    /// Name relative to the source root (e.g. `home`, `var/lib/machines`).
    pub name: String,
    /// Absolute path of the subvolume on disk (what we snapshot + send).
    pub abs_path: String,
    /// zstd level for this subvolume's stream (override, else default).
    pub zstd_level: u8,
    /// Artifact path relative to the day dir (e.g. `os/rootfs--home.zst`).
    pub artifact: String,
}

/// Convert an absolute subvolume path to a name relative to `root`.
///
/// `root` "/" + abs "/home" → `Some("home")`; "/var/lib/machines" →
/// `Some("var/lib/machines")`. Returns `None` when `abs` *is* `root` (the
/// root itself is not a nested subvolume) or is not under it.
pub fn relativize(root: &str, abs: &str) -> Option<String> {
    let abs_norm = abs.trim_end_matches('/');
    let root_norm = root.trim_end_matches('/');
    // The root itself is not a nested subvolume.
    if abs_norm == root_norm || (root_norm.is_empty() && abs_norm.is_empty()) {
        return None;
    }
    let prefix = if root_norm.is_empty() { "/".to_string() } else { format!("{root_norm}/") };
    abs_norm.strip_prefix(&prefix).map(|s| s.to_string())
}

/// Artifact path (relative to the day dir) for one subvolume's stream.
/// Flat, collision-free against the base `{category}/{name}.zst`: the
/// subvolume name is appended after a `--` separator, `/` → `_`.
pub fn subvol_artifact(category: &str, source_name: &str, subvol: &str) -> String {
    let slug = subvol.replace('/', "_");
    format!("{category}/{source_name}--{slug}.zst")
}

/// Resolve discovered absolute subvolume paths into the full send plan:
/// relativize each against `source`, run [`send_plan`] (selection + ancestor
/// auto-include + ordering + zstd), and attach each target's absolute path
/// and artifact name.
pub fn send_targets_for(
    source: &str,
    discovered_abs: &[String],
    selection: &SubvolumeSelection,
    per: &[SubvolumeOverride],
    default_zstd: u8,
    category: &str,
    source_name: &str,
) -> Vec<SendTargetResolved> {
    // Map each discovered absolute path to its relative name.
    let mut rel_to_abs: Vec<(String, String)> = Vec::new();
    for abs in discovered_abs {
        if let Some(rel) = relativize(source, abs) {
            rel_to_abs.push((rel, abs.clone()));
        }
    }
    let discovered_relatives: Vec<String> =
        rel_to_abs.iter().map(|(r, _)| r.clone()).collect();

    let plan = send_plan(&discovered_relatives, selection, per, default_zstd);
    plan.into_iter()
        .map(|t| {
            let abs_path = rel_to_abs
                .iter()
                .find(|(r, _)| *r == t.name)
                .map(|(_, a)| a.clone())
                .unwrap_or_else(|| {
                    format!("{}/{}", source.trim_end_matches('/'), t.name)
                });
            let artifact = subvol_artifact(category, source_name, &t.name);
            SendTargetResolved {
                name: t.name,
                abs_path,
                zstd_level: t.zstd_level,
                artifact,
            }
        })
        .collect()
}

/// True when `abs` (a discovered nested subvolume path) is covered by
/// another source path `other` in the same profile: either the same path, or
/// inside it (segment boundary — `/mnt/hdd` is covered by `/mnt`, but not by
/// `/mnt2`).
pub fn covered_by_source(abs: &str, other: &str) -> bool {
    if other == "/" {
        return true; // the filesystem root covers every tree below it
    }
    let other = other.trim_end_matches('/');
    if other.is_empty() {
        return false;
    }
    let abs = abs.trim_end_matches('/');
    abs == other || abs.starts_with(&format!("{other}/"))
}

/// #12 dedup: drop discovered subvolume paths that another source in the
/// profile already backs up as its own tree source. Without this, a source
/// like `/mnt` (standalone) plus `/` (nested prober) sends the same trees
/// twice — bedroom-PC lost ~33 GB to exactly that. A source entry means the
/// path has its own base stream; the nested plan must not repeat it.
pub fn dedup_covered(discovered: &[String], covered_by: &[String]) -> Vec<String> {
    discovered
        .iter()
        .filter(|abs| !covered_by.iter().any(|o| covered_by_source(abs, o)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn relativize_strips_root_prefix() {
        assert_eq!(relativize("/", "/home").as_deref(), Some("home"));
        assert_eq!(relativize("/", "/var/lib/machines").as_deref(), Some("var/lib/machines"));
        assert_eq!(relativize("/mnt/data", "/mnt/data/foo").as_deref(), Some("foo"));
    }

    #[test]
    fn relativize_rejects_root_and_foreign() {
        assert_eq!(relativize("/", "/"), None); // the root itself is not nested
        // A path on a different filesystem (not under the root) is rejected:
        assert_eq!(relativize("/mnt/data", "/home"), None);
        assert_eq!(relativize("/mnt/data", "/mnt/data"), None); // the root itself
    }

    #[test]
    fn subvol_artifact_is_flat_and_collision_free() {
        assert_eq!(subvol_artifact("os", "rootfs", "home"), "os/rootfs--home.zst");
        assert_eq!(
            subvol_artifact("os", "rootfs", "var/lib/machines"),
            "os/rootfs--var_lib_machines.zst"
        );
    }

    #[test]
    fn send_targets_for_maps_names_paths_and_zstd() {
        let discovered = names(&["/home", "/var", "/var/lib", "/var/lib/machines"]);
        let per = vec![SubvolumeOverride {
            subvolume: "home".into(),
            zstd_level: Some(9),
        }];
        let targets = send_targets_for(
            "/", &discovered, &SubvolumeSelection::All, &per, 3, "os", "rootfs",
        );
        let got: Vec<(&str, &str, u8, &str)> = targets
            .iter()
            .map(|t| (t.name.as_str(), t.abs_path.as_str(), t.zstd_level, t.artifact.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("home", "/home", 9, "os/rootfs--home.zst"),
                ("var", "/var", 3, "os/rootfs--var.zst"),
                ("var/lib", "/var/lib", 3, "os/rootfs--var_lib.zst"),
                (
                    "var/lib/machines",
                    "/var/lib/machines",
                    3,
                    "os/rootfs--var_lib_machines.zst"
                ),
            ]
        );
    }

    #[test]
    fn send_targets_for_list_respects_selection_and_ancestors() {
        let discovered = names(&["/home", "/var", "/var/lib", "/var/lib/machines"]);
        let targets = send_targets_for(
            "/",
            &discovered,
            &SubvolumeSelection::List(names(&["var/lib/machines"])),
            &[],
            3,
            "os",
            "rootfs",
        );
        let got: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
        // Ancestors auto-included, ancestors-first order.
        assert_eq!(got, vec!["var", "var/lib", "var/lib/machines"]);
    }

    #[test]
    fn ancestors_shallowest_first() {
        assert_eq!(
            ancestors("var/lib/machines"),
            vec!["var", "var/lib"]
        );
        assert_eq!(ancestors("home"), Vec::<String>::new());
        assert_eq!(ancestors(""), Vec::<String>::new());
    }

    #[test]
    fn order_is_ancestors_first_then_lex() {
        let got = order_ancestors_first(&names(&[
            "var/lib/machines", "home", "var", "root", "var/lib",
        ]));
        assert_eq!(got, names(&["home", "root", "var", "var/lib", "var/lib/machines"]));
    }

    #[test]
    fn all_includes_everything_ordered() {
        let disc = names(&["home", "root", "var", "var/lib", "var/lib/machines"]);
        let plan = send_plan(&disc, &SubvolumeSelection::All, &[], 3);
        assert_eq!(
            plan.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            names(&["home", "root", "var", "var/lib", "var/lib/machines"])
        );
        assert!(plan.iter().all(|t| t.zstd_level == 3));
    }

    #[test]
    fn list_auto_includes_ancestors() {
        // Selecting only the deep child pulls in var + var/lib so the child
        // can actually be received.
        let disc = names(&["home", "var", "var/lib", "var/lib/machines"]);
        let plan = send_plan(
            &disc,
            &SubvolumeSelection::List(names(&["var/lib/machines"])),
            &[],
            3,
        );
        assert_eq!(
            plan.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            names(&["var", "var/lib", "var/lib/machines"])
        );
    }

    #[test]
    fn plain_directory_ancestors_are_not_send_targets() {
        // bedroom-PC regression: `mnt` is a plain directory, `mnt/data` a
        // real subvolume. The old code auto-included `mnt` as an ancestor and
        // the snapshot failed with EINVAL, killing the whole run. Only
        // ancestors that are themselves discovered subvolumes are included.
        let disc = names(&["home", "mnt/data"]);
        let plan = send_plan(
            &disc,
            &SubvolumeSelection::List(names(&["mnt/data"])),
            &[],
            3,
        );
        assert_eq!(
            plan.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            names(&["mnt/data"])
        );
        // Same via All: `mnt` must never appear.
        let plan_all = send_plan(&disc, &SubvolumeSelection::All, &[], 3);
        assert_eq!(
            plan_all.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            names(&["home", "mnt/data"])
        );
    }

    #[test]
    fn mixed_chain_real_and_plain_ancestors() {
        // `var` and `var/lib` are real subvolumes; `var/lib/machines` is a
        // subvolume whose parent chain is entirely real → all included.
        // `srv/x` is a subvolume under a plain directory `srv` → only `srv/x`.
        let disc = names(&["var", "var/lib", "var/lib/machines", "srv/x"]);
        let plan = send_plan(
            &disc,
            &SubvolumeSelection::List(names(&["var/lib/machines", "srv/x"])),
            &[],
            3,
        );
        // depth-then-lex order: var(0) · srv/x, var/lib(1) · var/lib/machines(2);
        // every ancestor still precedes its descendants.
        assert_eq!(
            plan.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            names(&["var", "srv/x", "var/lib", "var/lib/machines"])
        );
    }

    #[test]
    fn list_drops_nonexistent_names() {
        let disc = names(&["home", "root"]);
        let plan = send_plan(
            &disc,
            &SubvolumeSelection::List(names(&["home", "no/such/subvol"])),
            &[],
            3,
        );
        assert_eq!(
            plan.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            names(&["home"])
        );
    }

    #[test]
    fn per_subvolume_zstd_override_wins() {
        let disc = names(&["home", "root", "var"]);
        let per = vec![SubvolumeOverride {
            subvolume: "home".into(),
            zstd_level: Some(9),
        }];
        let plan = send_plan(&disc, &SubvolumeSelection::All, &per, 3);
        let level = |n: &str| plan.iter().find(|t| t.name == n).unwrap().zstd_level;
        assert_eq!(level("home"), 9);
        assert_eq!(level("root"), 3);
        assert_eq!(level("var"), 3);
    }

    #[test]
    fn empty_discovered_yields_empty_plan() {
        let plan = send_plan(&[], &SubvolumeSelection::All, &[], 3);
        assert!(plan.is_empty());
    }

    #[test]
    fn duplicate_selection_entries_dedup() {
        let disc = names(&["home", "var", "var/lib"]);
        let plan = send_plan(
            &disc,
            &SubvolumeSelection::List(names(&["var/lib", "var/lib", "home"])),
            &[],
            3,
        );
        assert_eq!(
            plan.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            names(&["home", "var", "var/lib"])
        );
    }

    #[test]
    fn covered_by_source_matches_equal_or_under_only() {
        // bedroom-PC shape: /mnt/hdd is covered by standalone source /mnt.
        assert!(covered_by_source("/mnt/hdd", "/mnt"));
        assert!(covered_by_source("/mnt", "/mnt"));
        // segment boundary: /mnt2 is NOT under /mnt.
        assert!(!covered_by_source("/mnt2", "/mnt"));
        // parents are not covered by children: /mnt is not under /mnt/hdd.
        assert!(!covered_by_source("/mnt", "/mnt/hdd"));
        // trailing slashes on either side don't change anything.
        assert!(covered_by_source("/mnt/hdd/", "/mnt/"));
        // root covers everything below it; empty other covers nothing.
        assert!(covered_by_source("/mnt", "/"));
        assert!(!covered_by_source("/mnt", ""));
    }

    #[test]
    fn dedup_covered_drops_subvols_of_standalone_sources() {
        let disc = names(&["/", "/mnt", "/mnt/hdd", "/home"]);
        let covered_by = names(&["/mnt"]);
        assert_eq!(
            dedup_covered(&disc, &covered_by),
            names(&["/", "/home"])
        );
        // no covering sources → nothing dropped; empty discovery stays empty.
        assert_eq!(dedup_covered(&disc, &[]), disc);
        assert!(dedup_covered(&[], &["/mnt".into()]).is_empty());
    }
}
