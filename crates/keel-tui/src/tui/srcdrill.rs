//! Source drill-down + edit flow (#18 Inc 4c/4d): drilling into a
//! source and back, applying a field edit, committing the result.

use keel_core::plan;
use crate::tui::fields::visible_fields;
use crate::tui::srcfields::{SrcFieldId, methods_of, src_def, src_field_apply, src_field_value, src_fields};
use crate::tui::srcpickers::{list_apply_raw, open_list_picker};
use crate::tui::state::State;

/// Post-apply bookkeeping shared by both source editors: rebuild the plan,
/// mark `sources` touched + dirty, report, close the input — the drill-down
/// list stays open (same contract as [`apply_field_edit`]).
pub(crate) fn commit_src_edit(st: &mut State, label: &str, shown: &str) {
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded".into();
        st.field_editor = None;
        return;
    };
    let rebuilt = plan::build_plan(pp, prof);
    match rebuilt {
        Ok(p) => {
            st.plan = Some(p);
            st.plan_err = None;
        }
        Err(e) => st.plan_err = Some(format!("{e:#}")),
    }
    st.profile_dirty = true;
    st.profile_edited = true;
    st.touched.insert("sources");
    st.msg = format!("source {label} = {shown} — [s] saves it, [r] reloads discards");
    if let Some(fe) = st.field_editor.as_mut() {
        fe.src_editing = None;
        fe.list_edit = None;
        fe.excl_edit = None;
        fe.chars.clear();
        fe.cursor = 0;
    }
}

/// Shared tail of the text + list editors: apply `raw` to the field, then
/// [`commit_src_edit`]. Refusals keep the input open with its state intact.
pub(crate) fn finish_src_field_apply(
    st: &mut State,
    idx: usize,
    field: SrcFieldId,
    raw: &str,
    label: &str,
    shown: &str,
) {
    {
        let Some((_, prof)) = st.profile.as_mut() else {
            st.msg = "no profile loaded".into();
            st.field_editor = None;
            return;
        };
        let Some(spec) = prof.sources.get_mut(idx) else {
            st.msg = "source vanished — back to the field list".into();
            st.field_editor = None;
            return;
        };
        if let Err(e) = src_field_apply(field, spec, raw) {
            st.msg = e;
            return;
        }
    }
    commit_src_edit(st, label, shown);
    // borg selected but no `methods.borg` block yet → point at the config
    // fields (selecting borg reveals them — Kyo, 2026-12-14).
    if field == SrcFieldId::Methods {
        let needs_cfg = st.profile.as_ref().and_then(|(_, p)| {
            if p.methods.borg.is_some() {
                return None;
            }
            let spec = p.sources.get(idx)?;
            let uses = methods_of(spec)
                .map(|m| m.iter().any(|m| m == "borg"))
                .unwrap_or(false);
            if uses {
                Some(
                    " — borg needs methods.borg: set repo + passphrase_file in the editor \
                     (the fields just appeared under methods.borg)"
                        .to_string(),
                )
            } else {
                None
            }
        });
        if let Some(h) = needs_cfg {
            st.msg.push_str(&h);
        }
    }
}

/// Enter in the list-mode picker (Inc 4d): apply the checked set (multi)
/// or the highlighted row (single). Errors keep the picker open.
pub(crate) fn apply_src_list_edit(st: &mut State) {
    // Owned snapshot first (the plan-borrow pattern): which source, which
    // field, the options + cursor — then the profile can be borrowed.
    let Some((idx, field, opts, sel, multi)) = st.field_editor.as_ref().and_then(|fe| {
        let idx = fe.drill?;
        let le = fe.list_edit.as_ref()?;
        Some((idx, le.field, le.options.clone(), le.sel, le.multi))
    }) else {
        return;
    };
    let Some(prof) = st.profile.as_ref().map(|(_, p)| p) else {
        st.msg = "no profile loaded".into();
        st.field_editor = None;
        return;
    };
    let Some(spec) = prof.sources.get(idx) else {
        st.msg = "source vanished — back to the field list".into();
        st.field_editor = None;
        return;
    };
    let label = src_def(field).label.to_string();

    if !multi {
        // ---- dropdown (category): apply the highlighted row -------------
        let Some(chosen) = opts.get(sel.min(opts.len().saturating_sub(1))) else {
            return;
        };
        if chosen.value.is_empty() {
            // `custom…` → fall back to the text box, prefilled with the
            // current value.
            let cur = spec.category();
            if let Some(fe) = st.field_editor.as_mut() {
                fe.list_edit = None;
                fe.src_editing = Some(field);
                fe.chars = cur.chars().collect();
                fe.cursor = fe.chars.len();
            }
            st.msg = "type a custom category — Enter applies".into();
            return;
        }
        let raw = chosen.value.clone();
        finish_src_field_apply(st, idx, field, &raw, &label, &raw);
        return;
    }

    // ---- checkbox list ---------------------------------------------------
    let checked: Vec<String> = opts
        .iter()
        .filter(|o| o.checked)
        .map(|o| o.value.clone())
        .collect();
    let raw = match list_apply_raw(field, &checked) {
        Ok(r) => r,
        Err(e) => {
            st.msg = e;
            return;
        }
    };
    let shown = if raw.trim().is_empty() {
        "(kind default)".to_string()
    } else {
        raw.clone()
    };
    finish_src_field_apply(st, idx, field, &raw, &label, &shown);
}

/// Drill into a source (Enter on a sources row): the list switches to that
/// source's fields. Bounds-checked — a stale index is refused.
pub(crate) fn drill_into_source(st: &mut State, idx: usize) {
    let Some((_, prof)) = &st.profile else {
        st.msg = "no profile loaded".into();
        st.field_editor = None;
        return;
    };
    if idx >= prof.sources.len() {
        st.msg = "no such source — back to the field list".into();
        return;
    }
    if let Some(fe) = st.field_editor.as_mut() {
        fe.drill = Some(idx);
        fe.sel = 0;
        fe.scroll = 0;
    }
}

/// Esc in the drill-down list: back to the main list, re-selecting the
/// source row we came from.
pub(crate) fn back_from_source(st: &mut State) {
    let Some(fe) = st.field_editor.as_mut() else { return };
    let Some(idx) = fe.drill.take() else { return };
    let base = st
        .profile
        .as_ref()
        .map(|(_, p)| visible_fields(p).len())
        .unwrap_or(0);
    fe.sel = base + idx;
    fe.scroll = fe.sel.saturating_sub(9);
}

/// Enter in the drill-down list: start editing the selected source field,
/// prefilled at the cursor. A stale source index bails back to the list.
pub(crate) fn begin_src_edit(st: &mut State) {
    let (idx, sel) = match st.field_editor.as_ref() {
        Some(fe) => match fe.drill {
            Some(idx) => (idx, fe.sel),
            None => return,
        },
        None => return,
    };
    let prefill: Option<(SrcFieldId, String)> = st.profile.as_ref().and_then(|(_, p)| {
        let spec = p.sources.get(idx)?;
        let fields = src_fields(spec);
        let f = fields.get(sel.min(fields.len().saturating_sub(1)))?;
        Some((f.id, src_field_value(f.id, spec)))
    });
    match prefill {
        Some((id, val)) => {
            // List-mode fields (Inc 4d) open the picker instead of the text
            // box; excludes (Inc 4e) opens the CRUD builder with live
            // normalization; everything else edits as text.
            if matches!(id, SrcFieldId::Methods | SrcFieldId::Subvolumes | SrcFieldId::Category)
            {
                open_list_picker(st, idx, id);
            } else if id == SrcFieldId::Excludes {
                crate::tui::excl::open_excl_builder(st, idx);
            } else if let Some(fe) = st.field_editor.as_mut() {
                fe.src_editing = Some(id);
                fe.chars = val.chars().collect();
                fe.cursor = fe.chars.len();
            }
        }
        None => {
            st.msg = "source vanished — back to the field list".into();
            back_from_source(st);
        }
    }
}

/// Enter in source-field edit mode: validate + apply, then rebuild the
/// plan, mark `sources` touched + dirty, close the input — the drill-down
/// list stays open (same contract as [`apply_field_edit`]).
pub(crate) fn apply_src_field_edit(st: &mut State) {
    // Owned snapshot first (the plan-borrow pattern): which source, which
    // field, typed text — then the profile can be mutably borrowed.
    let Some((idx, id, raw)) = st.field_editor.as_ref().and_then(|fe| {
        let idx = fe.drill?;
        let id = fe.src_editing?;
        let raw: String = fe.chars.iter().collect();
        Some((idx, id, raw))
    }) else {
        return;
    };
    let label = st
        .profile
        .as_ref()
        .and_then(|(_, prof)| {
            prof.sources
                .get(idx)
                .and_then(|spec| src_fields(spec).iter().find(|f| f.id == id).map(|f| f.label))
        })
        .unwrap_or("?")
        .to_string();
    let shown = if raw.trim().is_empty() { "(unset)".to_string() } else { raw.trim().to_string() };
    finish_src_field_apply(st, idx, id, &raw, &label, &shown);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::field_editor::open_field_editor;
    use crate::tui::fields::visible_fields;
    use crate::tui::profile_save::save_profile;
    use crate::tui::srcfields::{SrcFieldId, src_field_value, src_fields};
    use crate::tui::state::State;
    use keel_core::profile;

    /// The full drill flow: Enter on a source row drills into its fields,
    /// Enter on `path` edits it, apply validates + rebuilds + marks the
    /// `sources` node, a bad value is refused with the input open, Esc backs
    /// out re-selecting the source row, and `s` saves the sources node
    /// targeted (#18 Inc 4c).
    #[test]
    fn src_editor_drills_edits_applies_and_saves_targeted() {
        let dir = std::env::temp_dir().join(format!("keel-tui-srcedit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"# keel profile — generated by `keel suggest` on TEST.

name: TEST
# engines note — sits ABOVE the node, must survive a targeted engines save
engines:
  zstd_level: 6
destination:
  mount_point: /mnt/backup
# sources note — sits ABOVE the sources node, must survive a targeted save
sources:
  - path: /
    name: rootfs
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.profile.as_ref().unwrap().1.sources.len(), 1);

        // Open the editor; the source row sits after the 16 static fields
        // (the borg section is always visible — dca19fa:2).
        open_field_editor(&mut st);
        let nfields = visible_fields(&st.profile.as_ref().unwrap().1).len();
        assert_eq!(nfields, 16);
        st.field_editor.as_mut().unwrap().sel = nfields;

        // Enter on the source row → drill into its fields.
        drill_into_source(&mut st, 0);
        assert_eq!(st.field_editor.as_ref().unwrap().drill, Some(0));
        assert_eq!(st.field_editor.as_ref().unwrap().sel, 0);
        let tree_fields = src_fields(&st.profile.as_ref().unwrap().1.sources[0]);
        // #06: the subvolumes row only exists on btrfs hosts.
        let host_btrfs =
            keel_core::detect::fs_type(std::path::Path::new("/")).as_deref() == Some("btrfs");
        let expected = if host_btrfs { 6 } else { 5 };
        assert_eq!(tree_fields.len(), expected, "tree: path/excludes (+ subvolumes on btrfs) + the shared tail");
        assert_eq!(tree_fields[0].id, SrcFieldId::Path);

        // Enter on `path` → edit mode, prefilled with the current value.
        begin_src_edit(&mut st);
        {
            let fe = st.field_editor.as_ref().unwrap();
            assert_eq!(fe.src_editing, Some(SrcFieldId::Path));
            let prefill: String = fe.chars.iter().collect();
            assert_eq!(prefill, "/", "the input is prefilled with the current path");
            assert_eq!(fe.cursor, 1);
        }

        // Type /etc and apply.
        st.field_editor.as_mut().unwrap().chars = "/etc".chars().collect();
        st.field_editor.as_mut().unwrap().cursor = 4;
        apply_src_field_edit(&mut st);
        let spec0 = st.profile.as_ref().unwrap().1.sources[0].clone();
        assert_eq!(src_field_value(SrcFieldId::Path, &spec0), "/etc");
        assert!(st.touched.contains("sources"), "a source edit marks the sources node");
        assert!(st.profile_dirty, "an applied edit marks the profile dirty");
        assert!(st.plan.is_some(), "the plan rebuilt (/etc exists)");
        assert!(st.msg.contains("path = /etc"), "got: {}", st.msg);
        {
            let fe = st.field_editor.as_ref().unwrap();
            assert!(fe.src_editing.is_none(), "a successful apply closes the input");
            assert_eq!(fe.drill, Some(0), "the drill-down stays open");
        }

        // A relative path is refused: the message explains, the input stays
        // open, the value is unchanged.
        st.field_editor.as_mut().unwrap().src_editing = Some(SrcFieldId::Path);
        st.field_editor.as_mut().unwrap().chars = "nope".chars().collect();
        st.field_editor.as_mut().unwrap().cursor = 4;
        apply_src_field_edit(&mut st);
        assert!(st.msg.contains("absolute"), "refusal must explain, got: {}", st.msg);
        let spec0 = st.profile.as_ref().unwrap().1.sources[0].clone();
        assert_eq!(src_field_value(SrcFieldId::Path, &spec0), "/etc", "a refused edit changes nothing");
        assert!(st.field_editor.as_ref().unwrap().src_editing.is_some(), "a refused edit keeps the input open");

        // Esc-equivalent: back to the main list, re-selecting the source row.
        back_from_source(&mut st);
        assert_eq!(st.field_editor.as_ref().unwrap().sel, nfields);
        assert!(st.field_editor.as_ref().unwrap().drill.is_none());

        // Save — targeted sources replacement.
        st.field_editor = None;
        save_profile(&mut st);
        let text = std::fs::read_to_string(&pp).unwrap();
        assert!(text.contains("path: /etc"), "the new path is on disk, got:\n{text}");
        assert!(text.contains("kind: tree"), "the kind is explicit on save, got:\n{text}");
        assert!(text.contains("# sources note"), "the comment above sources survives, got:\n{text}");
        assert!(text.contains("# engines note"), "the engines comment survives, got:\n{text}");
        assert!(text.contains("generated by `keel suggest`"), "the suggest header survives, got:\n{text}");
        assert!(!text.contains("saved from the TUI"), "no re-serialization header on a targeted save");
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(re.sources.len(), 1);
        assert_eq!(src_field_value(SrcFieldId::Path, &re.sources[0]), "/etc");
        assert_eq!(src_field_value(SrcFieldId::Name, &re.sources[0]), "rootfs");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Drill bounds + back re-selection: a stale index is refused, back from
    /// a drill re-selects the source row, and begin_src_edit without a drill
    /// is a no-op (#18 Inc 4c).
    #[test]
    fn src_editor_drill_bounds_and_back_reselect() {
        let dir = std::env::temp_dir().join(format!("keel-tui-srcedit2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"name: TEST
destination:
  mount_point: /mnt/backup
sources:
  - path: /
    name: rootfs
  - kind: efi
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        open_field_editor(&mut st);
        let nfields = visible_fields(&st.profile.as_ref().unwrap().1).len();

        // A stale drill index is refused — nothing changes.
        drill_into_source(&mut st, 5);
        assert!(st.msg.contains("no such source"), "got: {}", st.msg);
        assert!(st.field_editor.as_ref().unwrap().drill.is_none());

        // Drill into the second source; back re-selects its row.
        drill_into_source(&mut st, 1);
        assert_eq!(st.field_editor.as_ref().unwrap().drill, Some(1));
        assert_eq!(st.field_editor.as_ref().unwrap().sel, 0);
        back_from_source(&mut st);
        assert_eq!(st.field_editor.as_ref().unwrap().sel, nfields + 1);
        assert!(st.field_editor.as_ref().unwrap().drill.is_none());

        // begin_src_edit without a drill is a no-op (main list).
        begin_src_edit(&mut st);
        assert!(st.field_editor.as_ref().unwrap().src_editing.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }
}
