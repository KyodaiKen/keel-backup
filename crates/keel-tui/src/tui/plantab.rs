//! The plan+options view's TOGGLE ENGINE (TUI rework ③, concept
//! 2026-12-21): the source `active`-flag and method-list mutations, the
//! canonical-name folding, and the scroll math — the flat row model and
//! the renderer live in [`crate::tui::planview`], which calls into here.
//!
//! A SOURCE toggle flips the source's `active` flag (inactive sources stay
//! in the profile, land in `plan.skipped` — display-only — and lose their
//! method rows). A METHOD toggle rewrites the source's `methods:` list:
//! the first toggle materializes it (unset = kind default), unchecking the
//! last method is refused (an empty list would back the source up with
//! nothing), and a failed rebuild (e.g. `borg` without a `[methods.borg]`
//! block) restores the previous list. Everything is in-memory: `s` saves,
//! `r` reloads discards.

use keel_core::plan::{self, MethodKind};
use keel_core::profile;
use crate::tui::srcfields::{methods_of, set_methods};
use crate::tui::srcpickers::method_options;
use crate::tui::state::State;

/// Canonical method name (what the pickers write) for a stored name that
/// may be an alias (`btrfs-send`, `tar-zstd`, `squash`). None = unknown.
pub(crate) fn canonical_write_name(n: &str) -> Option<&'static str> {
    match n.trim() {
        "btrfs" | "btrfs-send" => Some("btrfs"),
        "borg" => Some("borg"),
        "tar" | "tar-zstd" => Some("tar"),
        "squashfs" | "squash" => Some("squashfs"),
        "plain" => Some("plain"),
        _ => None,
    }
}

/// Canonical name for a resolved plan method — materializing the kind
/// default into an explicit `methods:` list writes canonical names.
pub(crate) fn kind_canonical_name(k: MethodKind) -> &'static str {
    match k {
        MethodKind::Btrfs => "btrfs",
        MethodKind::Borg => "borg",
        MethodKind::Tar => "tar",
        MethodKind::Squashfs => "squashfs",
        MethodKind::Plain => "plain",
    }
}

/// The kind a (canonical or aliased) method name resolves to.
pub(crate) fn canonical_kind(name: &str) -> Option<MethodKind> {
    match canonical_write_name(name)? {
        "btrfs" => Some(MethodKind::Btrfs),
        "borg" => Some(MethodKind::Borg),
        "tar" => Some(MethodKind::Tar),
        "squashfs" => Some(MethodKind::Squashfs),
        _ => Some(MethodKind::Plain),
    }
}

/// Short method label for the plan tab's method column.
pub(crate) fn method_tag(k: MethodKind) -> &'static str {
    match k {
        MethodKind::Btrfs => "btrfs-send",
        MethodKind::Tar => "tar+zstd",
        MethodKind::Borg => "borg",
        MethodKind::Squashfs => "squashfs",
        MethodKind::Plain => "plain",
    }
}

/// Clamp the cursor into the current row list (the row model lives in
/// [`crate::tui::planview`]).
fn clamp_sel(st: &mut State) {
    let n = crate::tui::planview::pv_row_count(st);
    if st.plan_sel >= n {
        st.plan_sel = n.saturating_sub(1);
    }
}

/// Plan-tab source checkbox: toggle the `active` flag of source `idx`.
/// Inactive sources STAY in the profile but leave the plan
/// (`plan.skipped` carries them — display-only, no method rows) and every
/// run skips them. In-memory like everything else — `s` writes the flag,
/// `r` reloads discards. Never leaves the profile half-edited: a failed
/// rebuild (e.g. activating a broken source) restores the old flag.
pub(crate) fn toggle_active_source(st: &mut State, idx: usize) {
    if st.running {
        return;
    }
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded — nothing to edit".into();
        return;
    };
    if idx >= prof.sources.len() {
        st.msg = "source index out of range — reload (r)".into();
        return;
    }
    // Owned label first so the plan borrow ends before the profile edit.
    let label = st
        .plan
        .as_ref()
        .and_then(|p| {
            p.items
                .iter()
                .chain(p.skipped.iter())
                .find(|it| it.idx == idx)
                .map(|it| it.source.clone())
        })
        .unwrap_or_default();
    let was = prof.sources[idx].active();
    prof.sources[idx].set_active(!was);
    match plan::build_plan(pp, prof) {
        Ok(p) => {
            st.plan = Some(p);
            st.plan_err = None;
            st.profile_dirty = true;
            st.profile_edited = true;
            st.touched.insert("sources");
            // The method rows under `idx` just appeared/disappeared — keep
            // the cursor inside the (possibly shorter) row list.
            clamp_sel(st);
            st.msg = if was {
                format!("deactivated '{label}' — skipped by the plan + run; [s] saves the flag, [r] reloads discards")
            } else {
                format!("activated '{label}' — back in the plan + run; [s] saves the flag, [r] reloads discards")
            };
        }
        Err(e) => {
            prof.sources[idx].set_active(was);
            st.plan_err = Some(format!("{e:#}"));
            st.msg = format!("could not rebuild plan after toggling '{label}': {e:#}");
        }
    }
}

/// Toggle one method on source `idx` (a method row's space/x). The first
/// toggle materializes an explicit `methods:` list (unset = kind default);
/// unchecking the last method is refused — `parse_methods` bails on an
/// empty list, and "backs up nothing" is never what the user meant. A
/// failed rebuild (e.g. a missing engine binary) restores the previous
/// list, leaving profile + plan consistent.
///
/// dca19fa:2 — checking `borg` with no `[methods.borg]` block must ENABLE
/// borg, not dead-end on a config error: a default block is materialised
/// under the destination (the repo auto-creates on first run, the
/// passphrase_file becomes the storage for keel's generated passphrase).
/// Adjust both in the editor (`e`) or the profile YAML.
pub(crate) fn toggle_method_at(st: &mut State, idx: usize, name: &str) {
    if st.running {
        return;
    }
    // ---- Phase 1: owned snapshot — no borrow into `st` survives this. ----
    let Some((_, prof)) = st.profile.as_ref() else {
        st.msg = "no profile loaded — nothing to edit".into();
        return;
    };
    let Some(spec) = prof.sources.get(idx) else {
        st.msg = "source index out of range — reload (r)".into();
        return;
    };
    let fs_btrfs = match spec {
        profile::SourceSpec::Tree { path, .. } => {
            keel_core::detect::fs_type(path).as_deref() == Some("btrfs")
        }
        _ => false,
    };
    let applicable: Vec<String> = method_options(spec, fs_btrfs)
        .into_iter()
        .map(|o| o.value)
        .collect();
    if !applicable.iter().any(|a| a == name) {
        // The row went stale (shouldn't happen — rows rebuild per key).
        st.msg = "method is not applicable to this source — reload (r)".into();
        return;
    }
    let label = st
        .plan
        .as_ref()
        .and_then(|p| {
            p.items
                .iter()
                .chain(p.skipped.iter())
                .find(|it| it.idx == idx)
                .map(|it| it.source.clone())
        })
        .unwrap_or_default();
    // The previous list EXACTLY as stored (None = kind default) — the
    // restore-on-failure value.
    let stored = methods_of(spec).cloned();
    // Effective list, canonicalized: stored names (aliases folded), or the
    // kind default the plan resolved when nothing is stored.
    let base: Vec<String> = match &stored {
        Some(names) => names
            .iter()
            .filter_map(|n| canonical_write_name(n).map(str::to_string))
            .collect(),
        None => st
            .plan
            .as_ref()
            .and_then(|p| p.items.iter().find(|it| it.idx == idx))
            .map(|it| {
                it.methods
                    .iter()
                    .map(|m| kind_canonical_name(m.kind).to_string())
                    .collect()
            })
            .unwrap_or_default(),
    };
    // ---- Phase 2: the new list. ----
    let was_checked = base.iter().any(|n| n == name);
    let mut new_list = base;
    if was_checked {
        if new_list.len() == 1 {
            st.msg = format!(
                "'{label}': a source needs at least one method — refusing to uncheck the last one"
            );
            return;
        }
        new_list.retain(|n| n != name);
    } else {
        new_list.push(name.to_string());
    }
    // ---- Phase 3: apply + rebuild; restore on failure. ----
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded — nothing to edit".into();
        return;
    };
    // dca19fa:2 — borg without a block: materialise the default block so
    // the rebuild can proceed. Rolled back together with the method list
    // if the rebuild still fails (e.g. no borg binary on this host).
    let had_borg_block = prof.methods.borg.is_some();
    let mut borg_note = String::new();
    if name == "borg" && !was_checked && !had_borg_block {
        materialise_default_borg_block(prof);
        st.touched.insert("methods");
        borg_note = format!(" (created methods.borg: repo {} — adjust in the editor [e])", prof.destination.mount_point.display());
    }
    set_methods(&mut prof.sources[idx], Some(new_list.clone()));
    let verb = if was_checked { "unchecked" } else { "checked" };
    match plan::build_plan(pp, prof) {
        Ok(p) => {
            st.plan = Some(p);
            st.plan_err = None;
            st.profile_dirty = true;
            st.profile_edited = true;
            st.touched.insert("sources");
            st.msg =
                format!("{verb} '{name}' on '{label}'{borg_note} — [s] saves, [r] reloads discards");
        }
        Err(e) => {
            set_methods(&mut prof.sources[idx], stored);
            if !had_borg_block {
                prof.methods.borg = None;
            }
            st.plan_err = Some(format!("{e:#}"));
            st.msg =
                format!("could not rebuild plan after {verb} '{name}' on '{label}': {e:#}");
        }
    }
}

/// Materialise a default `[methods.borg]` block under the destination when
/// the profile selects borg without one (dca19fa:2). The repo does not need
/// to exist yet: keel creates it on first run (repokey), and an absent
/// `passphrase_file` becomes the storage for keel's generated passphrase —
/// the novice path is "check borg, run, answer the notice". Returns true
/// when a block was created.
fn materialise_default_borg_block(prof: &mut profile::Profile) -> bool {
    if prof.methods.borg.is_some() {
        return false;
    }
    let mp = prof.destination.mount_point.clone();
    prof.methods.borg = Some(profile::BorgMethod {
        repo: mp.join("borg"),
        passphrase_file: mp.join("borg.passphrase"),
        compression: profile::default_borg_compression(),
        keep_daily: profile::default_keep_daily(),
        keep_weekly: profile::default_keep_weekly(),
        keep_monthly: profile::default_keep_monthly(),
    });
    true
}

/// View scroll math (#01; mirrors `render.rs::log_view_offset`): `scroll`
/// = desired top line (header lines included), `row_line` = the selected
/// row's line, `total` = all content lines, `inner_h` = viewport height.
/// Clamps so the selection stays visible and the scroll stays inside the
/// content (footer reachable). Pure for testability. Shared with
/// [`crate::tui::planview`]'s renderer.
pub(crate) fn plan_view_offset(scroll: usize, row_line: usize, total: usize, inner_h: usize) -> usize {
    let max_off = total.saturating_sub(inner_h);
    let mut offset = scroll.min(max_off);
    if row_line < offset {
        // A stale scroll past the selection pulls the view back to it.
        offset = row_line.min(max_off);
    }
    if row_line >= offset + inner_h {
        // Selection below the fold: scroll just enough to show it.
        offset = (row_line + 1 - inner_h).min(max_off);
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    /// dca19fa:2 — the default borg block materialised by the plan-tab
    /// toggle: lives under the destination, YAML defaults, idempotent.
    #[test]
    fn default_borg_block_materialises_under_destination() {
        let mut prof: profile::Profile = serde_yaml::from_str(
            "name: T\ndestination:\n  mount_point: /mnt/backup\n",
        )
        .unwrap();
        assert!(materialise_default_borg_block(&mut prof), "a missing block is created");
        let b = prof.methods.borg.as_ref().expect("block created");
        assert_eq!(b.repo, std::path::PathBuf::from("/mnt/backup/borg"));
        assert_eq!(b.passphrase_file, std::path::PathBuf::from("/mnt/backup/borg.passphrase"));
        assert_eq!(b.compression, profile::default_borg_compression());
        assert!(!materialise_default_borg_block(&mut prof), "an existing block is left alone");
    }

    #[test]
    fn canonical_names_fold_aliases() {
        assert_eq!(canonical_write_name("btrfs-send"), Some("btrfs"));
        assert_eq!(canonical_write_name("tar-zstd"), Some("tar"));
        assert_eq!(canonical_write_name("squash"), Some("squashfs"));
        assert_eq!(canonical_write_name("borg"), Some("borg"));
        assert_eq!(canonical_write_name("plain"), Some("plain"));
        assert_eq!(canonical_write_name("  tar  "), Some("tar"));
        assert_eq!(canonical_write_name("rsync"), None);
        assert_eq!(kind_canonical_name(MethodKind::Btrfs), "btrfs");
        assert_eq!(kind_canonical_name(MethodKind::Tar), "tar");
        assert_eq!(canonical_kind("btrfs-send"), Some(MethodKind::Btrfs));
        assert_eq!(canonical_kind("squash"), Some(MethodKind::Squashfs));
        assert_eq!(canonical_kind("nope"), None);
    }

    #[test]
    fn plan_view_offset_keeps_selection_visible() {
        // header 4 + 40 rows + footer 3 = 47 lines; viewport 20.
        // Selection at the top: no scroll needed.
        assert_eq!(plan_view_offset(0, 4, 47, 20), 0);
        // Selection below the fold: scroll just enough to show it
        // (row_line 30 → offset 30+1-20 = 11; row sits at viewport pos 19).
        assert_eq!(plan_view_offset(0, 30, 47, 20), 11);
        // Desired scroll past the bottom clamps to the last full page
        // (footer reachable); selection on the last row stays visible.
        assert_eq!(plan_view_offset(100, 46, 47, 20), 27);
        // A stale scroll past the selection pulls the view back to it.
        assert_eq!(plan_view_offset(100, 4, 47, 20), 4);
        // Content shorter than the viewport never scrolls.
        assert_eq!(plan_view_offset(5, 3, 10, 20), 0);
        // Degenerate tiny viewport: selection still wins over scroll.
        assert_eq!(plan_view_offset(0, 9, 20, 1), 9);
    }
}
