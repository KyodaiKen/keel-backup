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
/// - Ancestors of a selected subvolume are auto-included (a child can't be
///   restored without its parent).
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

    // 2) Auto-include ancestors of every chosen subvolume.
    let mut with_ancestors: Vec<String> = chosen.clone();
    for n in &chosen {
        for a in ancestors(n) {
            if !with_ancestors.contains(&a) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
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
}
