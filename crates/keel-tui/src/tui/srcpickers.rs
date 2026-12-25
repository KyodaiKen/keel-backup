//! List-mode pickers (#18 Inc 4d): the methods/subvolumes/category
//! option builders and opening the picker.

use anyhow::Result;
use keel_core::profile;
use crate::tui::srcdrill::back_from_source;
use crate::tui::srcfields::{SrcFieldId, methods_of};
use crate::tui::state::{ListEdit, ListOption, State};

// ---- #18 Inc 4d: list-mode pickers (methods / subvolumes / category) -----

/// Known category values for the dropdown (the day-dir subdirs keel uses;
/// anything else is a custom entry).
pub(crate) const KNOWN_CATEGORIES: [&str; 4] = ["os", "home", "extra", "boot"];

/// What "nothing checked" means for this kind's `methods` — mirrors the
/// `parse_methods` defaults in plan.rs (btrfs trees default to btrfs).
pub(crate) fn methods_default_hint(spec: &profile::SourceSpec) -> &'static str {
    match spec {
        profile::SourceSpec::Tree { .. } => {
            "none checked = kind default (tar; btrfs on btrfs filesystems)"
        }
        profile::SourceSpec::PgDump { .. }
        | profile::SourceSpec::PodmanSave { .. }
        | profile::SourceSpec::SystemdState { .. } => "none checked = kind default (tar)",
        _ => "none checked = kind default (plain)",
    }
}

/// True when a stored method name (possibly an alias like `btrfs-send` /
/// `tar-zstd` / `squash`) refers to the canonical picker name.
pub(crate) fn method_is(canonical: &str, stored: &str) -> bool {
    canonical == stored
        || (canonical == "btrfs" && stored == "btrfs-send")
        || (canonical == "tar" && stored == "tar-zstd")
        || (canonical == "squashfs" && stored == "squash")
}

/// Checkbox options for `methods`. Trees never offer `plain` (plan.rs
/// refuses it); `btrfs` only for trees actually on a btrfs filesystem (it
/// fails at run time elsewhere). Kind sources get `plain` + the three file
/// packagers — btrfs send/receive needs a subvolume, so it is not offered
/// for them.
pub(crate) fn method_options(spec: &profile::SourceSpec, fs_btrfs: bool) -> Vec<ListOption> {
    let mut names: Vec<&str> = Vec::new();
    match spec {
        profile::SourceSpec::Tree { .. } => {
            if fs_btrfs {
                names.push("btrfs");
            }
            names.extend(["borg", "tar", "squashfs"]);
        }
        _ => names.extend(["plain", "borg", "tar", "squashfs"]),
    }
    let current: Vec<String> = methods_of(spec).cloned().unwrap_or_default();
    names
        .into_iter()
        .map(|n| ListOption {
            label: n.to_string(),
            value: n.to_string(),
            checked: current.iter().any(|c| method_is(n, c)),
        })
        .collect()
}

/// Checkbox options for a tree's `subvolumes`: `all` first, then every
/// nested subvolume found on the filesystem, plus any name already stored
/// that discovery did not return (a configured subvolume is never silently
/// dropped). `discovered` = relativized names.
pub(crate) fn subvolume_options(spec: &profile::SourceSpec, discovered: &[String]) -> Vec<ListOption> {
    let (sel_all, stored): (bool, Vec<String>) = match spec {
        profile::SourceSpec::Tree { subvolumes, .. } => match subvolumes {
            profile::SubvolumeSelection::All => (true, Vec::new()),
            profile::SubvolumeSelection::List(v) => (false, v.clone()),
        },
        _ => (false, Vec::new()),
    };
    let mut names: Vec<String> = Vec::new();
    for d in discovered {
        if !names.contains(d) {
            names.push(d.clone());
        }
    }
    for s in &stored {
        if !names.contains(s) {
            names.push(s.clone()); // stored but not discovered — keep it
        }
    }
    names.sort();
    let mut opts = vec![ListOption {
        label: "all".to_string(),
        value: "all".to_string(),
        checked: sel_all,
    }];
    opts.extend(names.into_iter().map(|n| {
        let checked = stored.contains(&n);
        ListOption {
            label: n.clone(),
            value: n,
            checked,
        }
    }));
    opts
}

/// Dropdown options for `category`: the known day-dir subdirs, the current
/// value prepended when it is not one of them (a custom value stays
/// visible and selectable), and a `custom…` row that falls back to the
/// text box.
pub(crate) fn category_options(spec: &profile::SourceSpec) -> Vec<ListOption> {
    let cur = spec.category();
    let mut opts: Vec<ListOption> = Vec::new();
    if !cur.is_empty() && !KNOWN_CATEGORIES.contains(&cur.as_str()) {
        opts.push(ListOption {
            label: cur.clone(),
            value: cur.clone(),
            checked: true,
        });
    }
    for k in KNOWN_CATEGORIES {
        opts.push(ListOption {
            label: k.to_string(),
            value: k.to_string(),
            checked: !cur.is_empty() && cur == k,
        });
    }
    opts.push(ListOption {
        label: "custom…".to_string(),
        value: String::new(), // sentinel: empty = "open the text box"
        checked: false,
    });
    opts
}

/// The text form a checkbox-list apply writes: `all` wins over the
/// individual names; an empty methods set = the kind default (empty
/// string); an empty subvolume selection = `none` (#06: zero selection
/// is legal — base tree capture only).
pub(crate) fn list_apply_raw(field: SrcFieldId, checked: &[String]) -> Result<String, String> {
    match field {
        SrcFieldId::Subvolumes => {
            if checked.iter().any(|c| c == "all") {
                Ok("all".to_string())
            } else if checked.is_empty() {
                Ok("none".to_string())
            } else {
                Ok(checked.join(", "))
            }
        }
        _ => Ok(checked.join(", ")),
    }
}

/// Space in a checkbox list: toggle the row. The subvolume picker treats
/// `all` as mutually exclusive with the individual names (checking one
/// clears the others).
pub(crate) fn list_toggle(le: &mut ListEdit, i: usize) {
    let Some(o) = le.options.get_mut(i) else { return };
    let is_all = o.value == "all" && le.field == SrcFieldId::Subvolumes;
    let turning_on = !o.checked;
    o.checked = turning_on;
    if !turning_on {
        return;
    }
    for other in le.options.iter_mut() {
        let other_is_all = other.value == "all" && le.field == SrcFieldId::Subvolumes;
        if is_all && other_is_all {
            continue;
        }
        if (is_all && !other_is_all) || (other_is_all && !is_all) {
            other.checked = false;
        }
    }
}

/// Open the list-mode picker for a source field. Builder refusals (the
/// subvolume picker on a non-btrfs tree) become a `st.msg`; the picker
/// only opens when it has sensible options.
pub(crate) fn open_list_picker(st: &mut State, idx: usize, id: SrcFieldId) {
    let Some((_, prof)) = &st.profile else {
        st.msg = "no profile loaded".into();
        return;
    };
    let Some(spec) = prof.sources.get(idx) else {
        st.msg = "source vanished — back to the field list".into();
        back_from_source(st);
        return;
    };
    let le = match id {
        SrcFieldId::Methods => {
            let fs_btrfs = match spec {
                profile::SourceSpec::Tree { path, .. } => {
                    keel_core::detect::fs_type(path).as_deref() == Some("btrfs")
                }
                _ => false,
            };
            ListEdit {
                field: id,
                multi: true,
                options: method_options(spec, fs_btrfs),
                sel: 0,
                hint: methods_default_hint(spec).to_string(),
            }
        }
        SrcFieldId::Subvolumes => {
            // Subvolumes only exist on btrfs trees — say so instead of
            // showing an empty picker. Discovery is a `find` over the tree,
            // the same one plan-build/suggest run.
            let empty_path = std::path::PathBuf::new();
            let (path, fs) = match spec {
                profile::SourceSpec::Tree { path, .. } => (path, keel_core::detect::fs_type(path)),
                _ => (&empty_path, None),
            };
            if fs.as_deref() != Some("btrfs") {
                st.msg = format!(
                    "subvolumes only apply to btrfs trees — {} is on '{}'",
                    path.display(),
                    fs.as_deref().unwrap_or("?")
                );
                return;
            }
            let root = path.display().to_string();
            // #06: hide subvolumes another tree source in this profile
            // already backs up as its own source — the engine skips them
            // at run time (same covered_by_source predicate), so offering
            // them here would promise a stream that never runs. Stored
            // names stay visible (subvolume_options keeps them): they are
            // the user's own data, and the engine's skip is explained by
            // the other source's row, not by hiding.
            let covered_by: Vec<String> = prof
                .sources
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != idx)
                .filter_map(|(_, s)| match s {
                    profile::SourceSpec::Tree { path, .. } => Some(path.display().to_string()),
                    _ => None,
                })
                .collect();
            let mut discovered: Vec<String> = keel_core::detect::find_nested_subvolumes(&[&root])
                .iter()
                .filter(|abs| !covered_by.iter().any(|o| keel_core::subvol::covered_by_source(abs, o)))
                .filter_map(|abs| keel_core::subvol::relativize(&root, abs))
                .collect();
            discovered.sort();
            ListEdit {
                field: id,
                multi: true,
                options: subvolume_options(spec, &discovered),
                sel: 0,
                hint: "`all` = every subvolume (default); check names to narrow; nothing checked = `none` (base tree only)".to_string(),
            }
        }
        SrcFieldId::Category => {
            let options = category_options(spec);
            let sel = options.iter().position(|o| o.checked).unwrap_or(0);
            ListEdit {
                field: id,
                multi: false,
                options,
                sel,
                hint: "day-dir subdirectory — `custom…` opens a text box".to_string(),
            }
        }
        _ => return,
    };
    if let Some(fe) = st.field_editor.as_mut() {
        fe.list_edit = Some(le);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::field_editor::open_field_editor;
    use crate::tui::srcdrill::{apply_src_list_edit, begin_src_edit};
    use crate::tui::srcfields::{SrcFieldId, methods_of, src_field_value, src_fields};
    use crate::tui::state::{ListEdit, State};

    // ---- #18 Inc 4d: list-mode pickers (methods / subvolumes / category) --

    /// Method options per kind: trees never see `plain`, `btrfs` only on a
    /// btrfs filesystem; kind sources see `plain` but never `btrfs` (it
    /// fails at run time without a subvolume).
    #[test]
    fn method_options_per_kind() {
        let tree: profile::SourceSpec =
            serde_yaml::from_str("path: /\nmethods: [borg]").unwrap();
        let opts = method_options(&tree, true);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["btrfs", "borg", "tar", "squashfs"]);
        assert!(opts[1].checked, "the current method stays checked");
        assert!(!opts[0].checked);

        let opts = method_options(&tree, false);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["borg", "tar", "squashfs"], "no btrfs off btrfs");

        let efi: profile::SourceSpec = serde_yaml::from_str("kind: efi").unwrap();
        let opts = method_options(&efi, false);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["plain", "borg", "tar", "squashfs"]);
        assert!(opts.iter().all(|o| !o.checked), "nothing set = nothing checked");

        // Aliases in the stored list still mark their canonical row.
        let alias: profile::SourceSpec =
            serde_yaml::from_str("path: /\nmethods: [btrfs-send, tar-zstd]").unwrap();
        let opts = method_options(&alias, true);
        assert!(opts[0].checked && opts[2].checked, "aliases map to canonical rows");
    }

    /// The subvolume picker lists `all` + discovered names and keeps any
    /// stored name discovery did not return (never silently dropped).
    #[test]
    fn subvolume_options_merge_stored() {
        let tree: profile::SourceSpec =
            serde_yaml::from_str("path: /\nsubvolumes: [home, ghost]").unwrap();
        let opts = subvolume_options(&tree, &["var".to_string(), "home".to_string()]);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["all", "ghost", "home", "var"], "sorted, stored kept");
        assert!(!opts[0].checked);
        assert!(opts[1].checked && opts[2].checked, "stored names checked");
        assert!(!opts[3].checked);

        let tree_all: profile::SourceSpec = serde_yaml::from_str("path: /\n").unwrap();
        let opts = subvolume_options(&tree_all, &["home".to_string()]);
        assert!(opts[0].checked, "All selects the `all` row");
        assert!(!opts[1].checked);
    }

    /// The category dropdown knows the four day-dir subdirs and keeps a
    /// custom current value visible and checked.
    #[test]
    fn category_options_known_and_custom() {
        let tree: profile::SourceSpec = serde_yaml::from_str("path: /\ncategory: home").unwrap();
        let opts = category_options(&tree);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["os", "home", "extra", "boot", "custom…"]);
        assert_eq!(opts.iter().position(|o| o.checked), Some(1));

        let custom: profile::SourceSpec = serde_yaml::from_str("path: /\ncategory: data").unwrap();
        let opts = category_options(&custom);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["data", "os", "home", "extra", "boot", "custom…"]);
        assert!(opts[0].checked, "custom current value kept + checked");
        assert_eq!(opts[5].value, "", "custom… row is the empty sentinel");
    }

    /// The checkbox→text mapping: `all` wins over names, an empty methods
    /// set = the kind default, an empty subvolume selection = `none`
    /// (#06: zero selection is legal).
    #[test]
    fn list_apply_raw_rules() {
        assert_eq!(
            list_apply_raw(SrcFieldId::Methods, &["borg".to_string(), "tar".to_string()]).unwrap(),
            "borg, tar"
        );
        assert_eq!(
            list_apply_raw(SrcFieldId::Methods, &[]).unwrap(),
            "", "empty methods = kind default"
        );
        assert_eq!(
            list_apply_raw(SrcFieldId::Subvolumes, &["all".to_string(), "home".to_string()]).unwrap(),
            "all", "all wins"
        );
        assert_eq!(
            list_apply_raw(SrcFieldId::Subvolumes, &["home".to_string(), "var".to_string()]).unwrap(),
            "home, var"
        );
        assert_eq!(
            list_apply_raw(SrcFieldId::Subvolumes, &[]).unwrap(),
            "none",
            "#06: empty subvolume selection = `none` (base tree only)"
        );
    }

    /// Space toggling: `all` in the subvolume picker is mutually exclusive
    /// with the individual names.
    #[test]
    fn list_toggle_subvolume_exclusivity() {
        // Explicit stored list → `all` starts unchecked, the stored name
        // stays checked (sorted: all, ghost, home).
        let tree: profile::SourceSpec =
            serde_yaml::from_str("path: /\nsubvolumes: [ghost]\n").unwrap();
        let mut le = ListEdit {
            field: SrcFieldId::Subvolumes,
            multi: true,
            options: subvolume_options(&tree, &["home".to_string()]),
            sel: 0,
            hint: String::new(),
        };
        assert!(!le.options[0].checked, "an explicit list does not pre-check `all`");
        assert!(le.options[1].checked, "the stored name stays checked");
        assert!(!le.options[2].checked, "a discovered name starts unchecked");
        list_toggle(&mut le, 0); // all on → names cleared
        assert!(le.options[0].checked && !le.options[1].checked && !le.options[2].checked);
        list_toggle(&mut le, 2); // home on → all off
        assert!(!le.options[0].checked && le.options[2].checked);
        list_toggle(&mut le, 2); // home off
        assert!(!le.options[2].checked);
        // Methods lists have no exclusive rows — toggling is free.
        let mut le = ListEdit {
            field: SrcFieldId::Methods,
            multi: true,
            options: method_options(&tree, false),
            sel: 0,
            hint: String::new(),
        };
        list_toggle(&mut le, 0);
        list_toggle(&mut le, 1);
        assert!(le.options[0].checked && le.options[1].checked);
    }

    /// End-to-end picker flow (Inc 4d): methods write the checked set
    /// (empty = kind default), subvolumes apply `all`/names or refuse on a
    /// non-btrfs tree, category picks known values and `custom…` falls
    /// back to the text box. Each apply rebuilds the plan + marks touched.
    #[test]
    fn list_pick_apply_integration() {
        let dir = std::env::temp_dir().join(format!("keel-tui-4d-apply-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n",
        )
        .unwrap();
        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        open_field_editor(&mut st);
        st.field_editor.as_mut().unwrap().drill = Some(0);

        // Row indices derived from the field list — #06 hides the
        // subvolumes row on non-btrfs hosts, so hardcoded indices drift.
        let fields = src_fields(&st.profile.as_ref().unwrap().1.sources[0]);
        let methods_row = fields.iter().position(|f| f.id == SrcFieldId::Methods).unwrap();
        let category_row = fields.iter().position(|f| f.id == SrcFieldId::Category).unwrap();
        let subvol_row = fields.iter().position(|f| f.id == SrcFieldId::Subvolumes);
        let host_btrfs =
            keel_core::detect::fs_type(std::path::Path::new("/")).as_deref() == Some("btrfs");
        assert_eq!(
            subvol_row.is_some(),
            host_btrfs,
            "#06: the subvolumes row is visible exactly on btrfs"
        );

        // ---- methods: check every option → the checked set is written ----
        {
            let fe = st.field_editor.as_mut().unwrap();
            fe.sel = methods_row;
        }
        begin_src_edit(&mut st);
        assert!(
            st.field_editor.as_ref().unwrap().src_editing.is_none(),
            "methods opens the picker, not the text box"
        );
        let vals: Vec<String> = {
            let fe = st.field_editor.as_mut().unwrap();
            let le = fe.list_edit.as_mut().unwrap();
            assert_eq!(le.field, SrcFieldId::Methods);
            assert!(le.multi);
            for o in le.options.iter_mut() {
                o.checked = true;
            }
            le.options.iter().map(|o| o.value.clone()).collect()
        };
        apply_src_list_edit(&mut st);
        assert!(
            st.field_editor.as_ref().unwrap().list_edit.is_none(),
            "apply closes the picker"
        );
        {
            let prof = &st.profile.as_ref().unwrap().1;
            assert_eq!(methods_of(&prof.sources[0]).cloned(), Some(vals));
        }
        assert!(st.touched.contains("sources"));
        assert!(st.profile_dirty);

        // ---- methods: nothing checked → kind default (None) --------------
        {
            let fe = st.field_editor.as_mut().unwrap();
            fe.sel = methods_row;
        }
        begin_src_edit(&mut st);
        {
            let fe = st.field_editor.as_mut().unwrap();
            let le = fe.list_edit.as_mut().unwrap();
            for o in le.options.iter_mut() {
                o.checked = false;
            }
        }
        apply_src_list_edit(&mut st);
        {
            let prof = &st.profile.as_ref().unwrap().1;
            assert_eq!(
                methods_of(&prof.sources[0]).cloned(),
                None,
                "empty set = kind default"
            );
        }

        // ---- subvolumes: zero selection applies `none`, `all` re-checks --
        // (#06: the row is hidden off btrfs — covered by the assert above.
        // On btrfs the picker opens; nothing-checked → `none` → empty list,
        // the plan still rebuilds, and the value renders back as `none`.)
        if let Some(row) = subvol_row {
            {
                let fe = st.field_editor.as_mut().unwrap();
                fe.sel = row;
            }
            begin_src_edit(&mut st);
            assert!(
                st.field_editor.as_ref().unwrap().list_edit.is_some(),
                "btrfs host: the picker must open"
            );
            {
                let fe = st.field_editor.as_mut().unwrap();
                let le = fe.list_edit.as_mut().unwrap();
                for o in le.options.iter_mut() {
                    o.checked = false;
                }
            }
            apply_src_list_edit(&mut st);
            assert!(
                st.field_editor.as_ref().unwrap().list_edit.is_none(),
                "apply closes the picker"
            );
            assert!(
                st.plan_err.is_none(),
                "zero selection must not break the plan rebuild: {:?}",
                st.plan_err
            );
            {
                let prof = &st.profile.as_ref().unwrap().1;
                match &prof.sources[0] {
                    profile::SourceSpec::Tree { subvolumes, .. } => {
                        assert_eq!(
                            *subvolumes,
                            profile::SubvolumeSelection::List(vec![]),
                            "zero selection = empty list"
                        );
                    }
                    _ => panic!("expected tree"),
                }
                assert_eq!(
                    src_field_value(SrcFieldId::Subvolumes, &prof.sources[0]),
                    "none",
                    "an empty list renders as `none`"
                );
            }
            // `all` again → All (the sentinel round-trips both ways)
            {
                let fe = st.field_editor.as_mut().unwrap();
                fe.sel = row;
            }
            begin_src_edit(&mut st);
            {
                let fe = st.field_editor.as_mut().unwrap();
                let le = fe.list_edit.as_mut().unwrap();
                le.options[0].checked = true; // `all`
                for o in le.options.iter_mut().skip(1) {
                    o.checked = false;
                }
            }
            apply_src_list_edit(&mut st);
            let prof = &st.profile.as_ref().unwrap().1;
            match &prof.sources[0] {
                profile::SourceSpec::Tree { subvolumes, .. } => {
                    assert!(matches!(subvolumes, profile::SubvolumeSelection::All));
                }
                _ => panic!("expected tree"),
            }
        }

        // ---- category: `custom…` falls back to the text box --------------
        {
            let fe = st.field_editor.as_mut().unwrap();
            fe.sel = category_row;
        }
        begin_src_edit(&mut st);
        {
            let fe = st.field_editor.as_mut().unwrap();
            let le = fe.list_edit.as_mut().unwrap();
            assert!(!le.multi, "category is a dropdown");
            le.sel = le.options.len() - 1; // custom… row
        }
        apply_src_list_edit(&mut st);
        {
            let fe = st.field_editor.as_ref().unwrap();
            assert!(fe.list_edit.is_none());
            assert_eq!(
                fe.src_editing,
                Some(SrcFieldId::Category),
                "custom… opens the text box"
            );
            assert_eq!(
                fe.chars.iter().collect::<String>(),
                "extra",
                "prefilled with the current value"
            );
        }

        // ---- category: picking a known value applies it ------------------
        {
            let fe = st.field_editor.as_mut().unwrap();
            fe.src_editing = None;
            fe.chars.clear();
            fe.sel = category_row;
        }
        begin_src_edit(&mut st);
        {
            let fe = st.field_editor.as_mut().unwrap();
            let le = fe.list_edit.as_mut().unwrap();
            le.sel = le.options.iter().position(|o| o.value == "home").unwrap();
        }
        apply_src_list_edit(&mut st);
        {
            let prof = &st.profile.as_ref().unwrap().1;
            match &prof.sources[0] {
                profile::SourceSpec::Tree { category, .. } => assert_eq!(category, "home"),
                _ => panic!("expected tree"),
            }
        }

        std::fs::remove_dir_all(&dir).ok();
    }
}
