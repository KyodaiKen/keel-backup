//! Provision LAYOUT: subvolume-layout preparation on the target disk
//! (ensure_subvol_layout, layout_check, placeholder deletion, default-subvol
//! detection) and the redefault fixups (redefault_after / redefault_root_subvol).
//! Split out of the monolithic provision_content.rs (refactor phase 1,
//! 2026-12-25).


use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use super::content::fresh_mount_point;
use crate::restore::native::provision;
use crate::restore::native::NativeDay;

/// Delete a stage-(c) pre-created subvolume before a btrfs-send step runs:
/// the receive lands under a generated name and `run_btrfs` renames it ONTO
/// the manifest subvol name, which fails against the existing placeholder
/// (the (c)/(d) collision — option A). The placeholder must be PURE stage-(c)
/// layout (`layout_check`) — empty, or holding only the nested-subvol tree
/// the layout stage itself created — so real data still aborts the run
/// instead of being silently destroyed. A missing path (stage (c) never ran,
/// or an earlier attempt already cleared it) is not an error.
///
/// E.0c field bug 2026-12-19: stage (c) ALSO sets `@` as the DEFAULT
/// subvolume, and btrfs refuses to delete the default subvolume of a
/// mounted fs — "WARNING: not deleting default subvolume", exit 1, and no
/// deletion happens. Re-point the default at the FS top (subvolid 5) first;
/// the root's `redefault_after` re-points it at the received `@` once the
/// stream lands.
pub(crate) fn delete_placeholder_subvol(path: &Path, name: &str, expected: &BTreeSet<String>) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    // Layout-aware guard BEFORE the delete. A stage-(c) placeholder is no
    // longer necessarily EMPTY: when the manifest carries subvols nested
    // under it (root `@` above `@/var/lib/portables` & co — Kyo field
    // report 2026-12-20, the guard bailed on exactly that), the placeholder
    // legitimately holds the layout's ancestor directories + empty nested
    // subvols. `layout_check` tolerates precisely that structure and
    // refuses anything else — files, unexpected dirs, populated subvols —
    // so real data is still never destroyed.
    layout_check(path, name, expected)?;
    // Default-subvol guard (E.0c field bug): btrfs will not delete the
    // default subvolume of a mounted fs. `path` is `<top>/<sv>` (the call
    // site joins the FS-top mount with the manifest subvol), so `top` is
    // the parent — re-point the default at the FS tree before deleting.
    let top = path
        .parent()
        .with_context(|| format!("placeholder {} has no parent directory", path.display()))?;
    if is_default_subvol(top, path)? {
        // Kyo 2026-12-23: every command that runs gets a log line.
        crate::runlog::cmd(&[
            "btrfs",
            "subvolume",
            "set-default",
            "5",
            &top.display().to_string(),
        ]);
        let st = Command::new("btrfs")
            .args(["subvolume", "set-default", "5"])
            .arg(top)
            .stderr(std::process::Stdio::piped())
            .status()
            .context("spawning `btrfs subvolume set-default 5`")?;
        if !st.success() {
            bail!(
                "`btrfs subvolume set-default 5 {}` failed — the placeholder for '{name}' \
                 is the default subvolume and could not be re-pointed (refusing to delete it)",
                top.display()
            );
        }
        println!("  ok re-pointed default subvol to the FS top — placeholder '{name}' is deletable");
    }
    // Kyo 2026-12-23: every command that runs gets a log line.
    crate::runlog::cmd(&["btrfs", "subvolume", "delete", &path.display().to_string()]);
    let out = Command::new("btrfs")
        .args(["subvolume", "delete"])
        .arg(path)
        .output()
        .context("spawning `btrfs subvolume delete`")?;
    if !out.status.success() {
        // Surface btrfs's OWN words — the pre-fix message guessed "not
        // empty" and swallowed the real reason (the default-subvol refusal).
        bail!(
            "`btrfs subvolume delete {}` failed — btrfs says: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    println!("  ok cleared placeholder subvolume {} (btrfs-send lands on the name)", path.display());
    Ok(())
}

/// Walk a placeholder subvolume's tree and verify it is PURE stage-(c)
/// layout: every entry is either an expected subvol (`expected` holds the
/// fs-top-relative manifest subvol paths, e.g. `@`, `@/var/lib/portables`)
/// or an ancestor directory of one. Expected subvols must themselves be
/// empty (the receive lands on the name — never delete real data); dirs
/// recurse under the same rule. Anything else (a file, a stray dir, a
/// populated subvol) is a refusal. Pure + recursive — unit-tested without
/// btrfs. `base` is the placeholder's own fs-top-relative path.
fn layout_check(dir: &Path, base: &str, expected: &BTreeSet<String>) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("reading placeholder subvolume {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading placeholder subvolume {}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = format!("{base}/{name}");
        let ft = entry
            .file_type()
            .with_context(|| format!("stat {}", entry.path().display()))?;
        let is_expected_subvol = expected.contains(&rel);
        let is_layout_dir = ft.is_dir() && expected.iter().any(|p| p.starts_with(&format!("{rel}/")));
        if is_expected_subvol || is_layout_dir {
            // Recurse: an expected subvol must be empty (or pure layout
            // itself), a layout dir must contain nothing unexpected.
            layout_check(&entry.path(), &rel, expected)?;
            continue;
        }
        bail!(
            "placeholder subvolume {} is NOT pure stage-(c) layout — it contains '{}'; refusing to delete it (something else lives there)",
            dir.display(),
            name
        );
    }
    Ok(())
}

/// Is `path` the default subvolume of the btrfs mounted at `top`?
/// Runs `btrfs subvolume get-default <top>` and compares the reported
/// FS-top-relative path with the placeholder's file name. A failing
/// get-default (no default recorded, unreadable fs) means "not the
/// default" — there is nothing to re-point.
fn is_default_subvol(top: &Path, path: &Path) -> Result<bool> {
    let out = Command::new("btrfs")
        .args(["subvolume", "get-default"])
        .arg(top)
        .output()
        .context("spawning `btrfs subvolume get-default`")?;
    if !out.status.success() {
        return Ok(false);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let rel = default_subvol_path(&stdout);
    Ok(rel == Some(path.file_name().and_then(|s| s.to_str()).unwrap_or("")))
}

/// Pure parse of `btrfs subvolume get-default <top>` stdout: the subvol
/// path RELATIVE to the FS top (`@`), or `None` when the default is the FS
/// tree itself ("ID 5 (FS_TREE)" — no path field) or the output is
/// unparseable. Field-tested 2026-12-19 (lab-pc E.0c).
fn default_subvol_path(stdout: &str) -> Option<&str> {
    stdout.split(" path ").nth(1).map(str::trim)
}

/// Re-point the default subvolume at the received root subvol after the
/// pipeline: the receive created a NEW subvol (the stage-(c) `@` was
/// deleted before it), so the default must move to the received one — a
/// btrfs root without a valid default does NOT boot. Best-effort with loud
/// WARNs: the content IS on disk; the default-subvol fix is a boot concern
/// the user can finish by hand (`btrfs subvolume set-default <oid> <top>`).
fn redefault_root_subvol(top: &Path, root_sv: &str) {
    let out = Command::new("btrfs")
        .args(["subvolume", "list"])
        .arg(top)
        .stderr(std::process::Stdio::piped())
        .output();
    let Ok(out) = out else {
        eprintln!("  WARN: `btrfs subvolume list` failed on {} — cannot re-point the default subvolume", top.display());
        return;
    };
    if !out.status.success() {
        eprintln!("  WARN: `btrfs subvolume list` on {} failed — cannot re-point the default subvolume", top.display());
        return;
    }
    let oids = provision::parse_subvol_oids(&String::from_utf8_lossy(&out.stdout));
    let Some(oid) = oids.get(root_sv) else {
        eprintln!(
            "  WARN: received subvol '{root_sv}' not found in `btrfs subvolume list {}` — \
             the default subvolume still points at the deleted placeholder; \
             a btrfs root WITHOUT a valid default does NOT boot",
            top.display()
        );
        return;
    };
    let st = Command::new("btrfs")
        .args(["subvolume", "set-default", &oid.to_string()])
        .arg(top)
        .stderr(std::process::Stdio::piped())
        .status();
    match st {
        Ok(s) if s.success() => println!("  ok default subvolume re-pointed at '{root_sv}' (ID {oid})"),
        _ => eprintln!(
            "  WARN: `btrfs subvolume set-default {oid}` on {} failed — \
             a btrfs root WITHOUT a valid default does NOT boot",
            top.display()
        ),
    }
}

/// The default-subvol fixup for a btrfs-send root restore: resolve the
/// root source's partition + subvol name, then re-point. No-op for every
/// other shape (tar/squashfs root restores need no default-subvol move —
/// the top already IS the default).
pub(crate) fn redefault_after(
    day: &NativeDay,
    part_of: &BTreeMap<String, u32>,
    mounts: &BTreeMap<u32, PathBuf>,
    selection: Option<&[crate::restore::native::dryrun::SelectedSource]>,
) {
    // Root source: captured `/` (the only path whose trimmed form is
    // empty — comparing against "/" after trimming never matches).
    let Some(root) = day.sources.iter().find(|s| s.captured.trim_end_matches('/').is_empty()) else {
        return;
    };
    // Stage g: a selection without the root means nothing was received
    // into `@` — re-pointing is impossible AND the "not found" WARN
    // below would be a false alarm. Skip silently.
    if let Some(sel) = selection {
        if !sel.iter().any(|s| s.name == root.name) {
            return;
        }
    }
    let Some(m) = root.preferred_method() else { return };
    if m.engine != "btrfs-send" {
        return;
    }
    let Some(sv) = root.subvol.as_deref().filter(|s| !s.is_empty()) else { return };
    let Some(part) = part_of.get(&root.name).copied() else { return };
    let Some(top) = mounts.get(&part) else { return };
    redefault_root_subvol(top, sv);
}

/// Stage (c), made re-runnable for stage (d): create only the subvols the
/// disk does not carry yet. `--content` alone (fresh disk) needs the full
/// layout; `--content` after `--disk` (same invocation or an earlier run)
/// must not bail on "subvolume already exists". Per partition: mount the
/// top, list the existing subvols, create the missing ones, set-default `@`
/// when it is among them (and only then — an existing layout may already
/// have the default pointed at the received root).
pub(crate) fn ensure_subvol_layout(disk: &Path, spec: &provision::ProvisionSpec) -> Result<()> {
    if spec.subvols.is_empty() {
        return Ok(());
    }
    let mut by_part: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
    for s in &spec.subvols {
        by_part.entry(s.part).or_default().push(&s.name);
    }
    for (num, names) in by_part {
        let dev = provision::resolve_part_disk(disk, num)?;
        let mnt = fresh_mount_point()?;
        // Kyo 2026-12-23: every command that runs gets a log line.
        crate::runlog::cmd(&[
            "mount",
            "-o",
            "subvolid=5",
            &dev.display().to_string(),
            &mnt.display().to_string(),
        ]);
        let m = Command::new("mount")
            .args(["-o", "subvolid=5"])
            .arg(&dev)
            .arg(&mnt)
            .stderr(std::process::Stdio::piped())
            .output()
            .context("failed to spawn mount")?;
        if !m.status.success() {
            let _ = std::fs::remove_dir(&mnt);
            bail!(
                "mount of {} (subvolid=5) failed: {}",
                dev.display(),
                String::from_utf8_lossy(&m.stderr).trim()
            );
        }
        let guard = crate::mounts::MountGuard::new(mnt.clone(), true);
        let existing: Vec<String> = Command::new("btrfs")
            .args(["subvolume", "list"])
            .arg(&mnt)
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.split_whitespace().last().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        // Same nested-subvol handling as stage (c)'s run_subvol_layout:
        // parents first, parent directory created before the create call
        // (Kyo field report 2026-12-19: `@/var/lib/portables` died with
        // ENOENT on a fresh FS top — no parent dir existed).
        let mut ordered: Vec<&str> = names.clone();
        ordered.sort_by_key(|n| n.matches('/').count());
        for name in ordered {
            if existing.iter().any(|e| e == name) {
                continue;
            }
            let target = mnt.join(name);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("creating the parent directory of subvol {name}"))?;
            }
            provision::run_must(
                &["btrfs", "subvolume", "create", &target.display().to_string()],
                &format!("btrfs subvolume create {name}"),
            )?;
            println!("  ok subvol {name} (on {})", dev.display());
        }
        drop(guard);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // default_subvol_path: pure parse of `btrfs subvolume get-default`
    // stdout (E.0c field bug — real outputs from lab-pc 2026-12-19).
    #[test]
    fn default_subvol_path_parses_named_subvol() {
        assert_eq!(
            default_subvol_path("ID 256 gen 9 top level 5 path @\n"),
            Some("@")
        );
        assert_eq!(
            default_subvol_path("ID 260 gen 9 top level 5 path @home"),
            Some("@home")
        );
    }

    #[test]
    fn default_subvol_path_fs_tree_is_none() {
        // After `set-default 5`, get-default prints "ID 5 (FS_TREE)" —
        // no path field → None → "not a placeholder's name" → no re-point.
        assert_eq!(default_subvol_path("ID 5 (FS_TREE)"), None);
        assert_eq!(default_subvol_path(""), None);
        // Deliberately free of the " path " delimiter (an earlier version
        // of this test said "...path field" and matched the delimiter).
        assert_eq!(default_subvol_path("command failed: no such subvolume"), None);
    }

    #[test]
    fn parse_subvol_oids_reused_for_redefault() {
        // the redefault fixup leans on stage (c)'s parser — pin the shape
        let oids = provision::parse_subvol_oids("ID 256 gen 45 top level 5 path @\nID 257 gen 46 top level 5 path @home");
        assert_eq!(oids.get("@"), Some(&256));
        assert_eq!(oids.get("@home"), Some(&257));
    }

}

#[cfg(test)]
mod layout_check_tests {
    use super::layout_check;
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    fn exp(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn mk(p: &Path) {
        fs::create_dir_all(p).unwrap();
    }

    /// The Kyo 2026-12-20 field case: root `@` placeholder holding the
    /// stage-(c) nested-subvol layout (`var/lib/portables`, `var/lib/
    /// machines`, `.snapshots`) — pure layout, must PASS.
    #[test]
    fn nested_subvol_layout_passes() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-ok-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp.join("var/lib/portables"));
        mk(&tmp.join("var/lib/machines"));
        mk(&tmp.join(".snapshots"));
        let e = exp(&["@", "@/var/lib/portables", "@/var/lib/machines", "@/.snapshots", "@/home"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_ok(), "pure stage-(c) layout must pass: {r:?}");
    }

    #[test]
    fn empty_placeholder_passes() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp);
        let e = exp(&["@", "@/var/lib/portables"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_ok(), "empty placeholder must pass: {r:?}");
    }

    #[test]
    fn stray_file_refused() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-file-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp);
        fs::write(tmp.join("secret.txt"), b"x").unwrap();
        let e = exp(&["@", "@/var/lib/portables"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_err(), "a file inside the placeholder must refuse");
        assert!(r.unwrap_err().to_string().contains("secret.txt"));
    }

    #[test]
    fn stray_dir_refused() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp.join("etc"));
        let e = exp(&["@", "@/var/lib/portables"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_err(), "a dir that is not an ancestor of any expected subvol must refuse");
    }

    #[test]
    fn populated_expected_subvol_refused() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-pop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        mk(&tmp.join("var/lib/portables"));
        fs::write(tmp.join("var/lib/portables/data.img"), b"x").unwrap();
        let e = exp(&["@", "@/var/lib/portables"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_err(), "a populated expected subvol holds real data — must refuse");
    }

    #[test]
    fn populated_unexpected_subvol_refused() {
        let tmp = std::env::temp_dir().join(format!("keel-layout-popu-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        // `var/lib/portables` is NOT in expected → it is a stray dir, and
        // even empty it refuses; with content it must refuse doubly.
        mk(&tmp.join("var/lib/portables"));
        fs::write(tmp.join("var/lib/portables/x"), b"x").unwrap();
        let e = exp(&["@", "@/machines"]);
        let r = layout_check(&tmp, "@", &e);
        fs::remove_dir_all(&tmp).ok();
        assert!(r.is_err(), "unexpected subtree must refuse");
    }
}
