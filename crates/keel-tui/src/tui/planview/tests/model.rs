//! Row model / navigation / inline editing / actions tests (split pass
//! 2026-12-21).

use super::*;
use crossterm::event::KeyCode;
use keel_core::profile;
use crate::tui::state::{State, TabScope};

// ---- the row model -------------------------------------------------------

#[test]
fn rows_carry_sections_fields_sources_and_methods() {
    let dir = tmp_dir("rows");
    let pp = fixture(&dir);
    let st = State::new(Some(pp.display().to_string()));
    assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
    let rows = pv_rows(&st);
    // Sections present, in order.
    let headers: Vec<&str> = rows
        .iter()
        .filter_map(|r| match r {
            PvRow::Header(h) => Some(*h),
            _ => None,
        })
        .collect();
    assert_eq!(
        headers,
        vec![
            "profile", "sources", "destination", "borg — methods.borg",
            "engines", "retention", "environment"
        ]
    );
    // Both sources present; the creds one carries its method checkbox.
    assert!(row_idx(&st, |r| matches!(r, PvRow::Source { idx: 0, .. })).is_some());
    assert!(row_idx(&st, |r| matches!(r, PvRow::Source { idx: 1, .. })).is_some());
    assert!(
        row_idx(&st, |r| matches!(r, PvRow::Method { idx: 0, name, .. } if name == "plain"))
            .is_some(),
        "creds source offers plain"
    );
    // The tree source carries its secondary fields (name/category —
    // path is the MAIN field, edited via the source row).
    assert!(row_idx(&st, |r| matches!(
        r,
        PvRow::SrcField { idx: 1, id: SrcFieldId::Name }
    ))
    .is_some());
    assert!(row_idx(&st, |r| matches!(
        r,
        PvRow::SrcField { idx: 1, id: SrcFieldId::Category }
    ))
    .is_some());
    assert!(
        row_idx(&st, |r| matches!(r, PvRow::SrcField { idx: 1, id: SrcFieldId::Path }))
            .is_none(),
        "the main field is NOT a separate row (the source row edits it)"
    );
    // Static fields: borg always visible (dca19fa:2), candidates there.
    for id in [
        FieldId::Name,
        FieldId::Description,
        FieldId::MountPoint,
        FieldId::Candidates,
        FieldId::BorgRepo,
        FieldId::ZstdLevel,
        FieldId::RetentionKeep,
        FieldId::EnvFile,
    ] {
        assert!(
            row_idx(&st, |r| matches!(r, PvRow::Field { id: i } if *i == id)).is_some(),
            "field {id:?} must have a row"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rows_survive_a_broken_plan() {
    // Kyo's stranded-trap: a profile whose plan fails to build must
    // STILL show every editable field. borg without a block = the
    // canonical broken plan.
    let dir = tmp_dir("broken");
    let pp = dir.join("profile.yaml");
    std::fs::write(
        &pp,
        "name: broken\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - kind: creds\n    methods: [borg]\n",
    )
    .unwrap();
    let st = State::new(Some(pp.display().to_string()));
    assert!(st.plan.is_none(), "the fixture must fail the plan build");
    assert!(st.plan_err.is_some());
    let rows = pv_rows(&st);
    assert!(
        rows.iter()
            .any(|r| matches!(r, PvRow::Field { id: FieldId::BorgRepo })),
        "the borg fields stay editable with a broken plan"
    );
    assert!(
        rows.iter()
            .any(|r| matches!(r, PvRow::Source { idx: 0, .. })),
        "the source row stays"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- navigation ----------------------------------------------------------

#[test]
fn navigation_skips_headers() {
    let dir = tmp_dir("nav");
    let pp = fixture(&dir);
    let mut st = State::new(Some(pp.display().to_string()));
    st.menu = None;
    st.plan_sel = 0; // the "profile" header
    pv_down(&mut st);
    assert!(
        !matches!(pv_rows(&st)[st.plan_sel], PvRow::Header(_)),
        "down from a header lands on a field"
    );
    let first_field = st.plan_sel;
    pv_up(&mut st);
    // Headers are never landed on: up from the FIRST field stays put
    // (row 0 is the "profile" header — not a stop).
    assert_eq!(st.plan_sel, first_field, "up from the first field stays");
    pv_down(&mut st);
    assert!(st.plan_sel > first_field, "down moves to the next field");
    pv_up(&mut st);
    assert_eq!(st.plan_sel, first_field);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- inline editing ------------------------------------------------------

#[test]
fn inline_name_edit_applies_and_marks() {
    let dir = tmp_dir("name");
    let pp = fixture(&dir);
    let mut st = State::new(Some(pp.display().to_string()));
    st.menu = None;
    st.plan_sel = row_idx(&st, |r| matches!(r, PvRow::Field { id: FieldId::Name })).unwrap();
    pv_enter(&mut st);
    assert!(st.pv_edit.is_some(), "Enter on name opens the inline prompt");
    // Clear + retype.
    st.pv_edit.as_mut().unwrap().ed = LineEditor::seeded("renamed");
    pv_apply_edit(&mut st);
    assert_eq!(st.profile.as_ref().unwrap().1.name, "renamed");
    assert!(st.touched.contains("name"), "the name node is marked");
    assert!(st.profile_dirty && st.profile_edited);
    assert!(st.name_set_in_editor, "a typed name outranks the file-name sync");
    assert!(st.pv_edit.is_none(), "a successful apply closes the prompt");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inline_invalid_edit_keeps_prompt_open() {
    let dir = tmp_dir("invalid");
    let pp = fixture(&dir);
    let mut st = State::new(Some(pp.display().to_string()));
    st.menu = None;
    st.plan_sel =
        row_idx(&st, |r| matches!(r, PvRow::Field { id: FieldId::ZstdLevel })).unwrap();
    pv_enter(&mut st);
    st.pv_edit.as_mut().unwrap().ed = LineEditor::seeded("0");
    pv_apply_edit(&mut st);
    assert!(st.pv_edit.is_some(), "a refused edit keeps the prompt open");
    assert!(st.msg.contains("1..=22"), "got: {}", st.msg);
    assert_eq!(st.profile.as_ref().unwrap().1.engines.zstd_level, 6, "unchanged");
    // Esc cancels.
    pv_key(&mut st, KeyCode::Esc);
    assert!(st.pv_edit.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn source_main_edit_rebuilds_plan() {
    let dir = tmp_dir("srcmain");
    let pp = fixture(&dir);
    let mut st = State::new(Some(pp.display().to_string()));
    st.menu = None;
    // Source #1 = the /srv tree — Enter edits its MAIN field (path).
    st.plan_sel = row_idx(&st, |r| matches!(r, PvRow::Source { idx: 1, .. })).unwrap();
    pv_enter(&mut st);
    assert!(st.pv_edit.is_some());
    assert!(st.pv_edit.as_ref().unwrap().label.starts_with("path"), "got: {}", st.pv_edit.as_ref().unwrap().label);
    st.pv_edit.as_mut().unwrap().ed = LineEditor::seeded("/");
    pv_apply_edit(&mut st);
    assert!(st.plan_err.is_none(), "rebuild must succeed: {:?}", st.plan_err);
    match &st.profile.as_ref().unwrap().1.sources[1] {
        profile::SourceSpec::Tree { path, .. } => assert_eq!(path, &std::path::PathBuf::from("/")),
        _ => panic!("wrong kind"),
    }
    assert!(st.touched.contains("sources"));
    assert!(st.profile_dirty);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn excludes_inline_normalizes_to_any_depth_form() {
    let dir = tmp_dir("excl");
    let pp = dir.join("profile.yaml");
    std::fs::write(
        &pp,
        "name: excl\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /etc\n    name: srv\n",
    )
    .unwrap();
    let mut st = State::new(Some(pp.display().to_string()));
    st.menu = None;
    st.plan_sel =
        row_idx(&st, |r| matches!(r, PvRow::SrcField { id: SrcFieldId::Excludes, .. }))
            .unwrap();
    pv_enter(&mut st);
    st.pv_edit.as_mut().unwrap().ed = LineEditor::seeded("cache/, build");
    pv_apply_edit(&mut st);
    match &st.profile.as_ref().unwrap().1.sources[0] {
        profile::SourceSpec::Tree { excludes, .. } => {
            assert_eq!(excludes, &vec!["**/cache".to_string(), "**/build".to_string()]);
        }
        _ => panic!("wrong kind"),
    }
    assert!(st.touched.contains("sources"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// eb158ad#B5: Enter on the candidates row opens the builder MODAL
/// (the inline CSV prompt is retired) — seeded with the profile's
/// current candidates; add + apply update the profile and close the
/// WHOLE editor.
#[test]
fn cands_row_opens_the_builder_modal() {
    let dir = tmp_dir("cands");
    let pp = fixture(&dir);
    let mut st = State::new(Some(pp.display().to_string()));
    st.menu = None;
    st.plan_sel =
        row_idx(&st, |r| matches!(r, PvRow::Field { id: FieldId::Candidates })).unwrap();
    pv_enter(&mut st);
    assert!(st.pv_edit.is_none(), "the inline CSV prompt is retired");
    let fe = st.field_editor.as_ref().expect("the builder opened");
    let ce = fe.cand_edit.as_ref().expect("the builder's edit state");
    assert_eq!(ce.items.len(), 1, "seeded from the profile");
    assert_eq!(crate::tui::cands::cand_label(&ce.items[0]), "uuid:DEST-UUID");

    // Add a path candidate via the builder's keys (cycle uuid → path).
    crate::tui::cands::cand_key(&mut st, KeyCode::Char('a'));
    crate::tui::cands::cand_key(&mut st, KeyCode::Right);
    for ch in "/mnt/x".chars() {
        crate::tui::cands::cand_key(&mut st, KeyCode::Char(ch));
    }
    crate::tui::cands::cand_key(&mut st, KeyCode::Enter); // keep
    crate::tui::cands::cand_key(&mut st, KeyCode::Enter); // apply
    assert!(st.field_editor.is_none(), "apply closes the whole editor");
    let c = &st.profile.as_ref().unwrap().1.destination.candidates;
    assert_eq!(c.len(), 2);
    assert_eq!(crate::tui::cands::cand_label(&c[1]), "path:/mnt/x");
    assert!(st.touched.contains("destination"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- actions -------------------------------------------------------------

#[test]
fn run_arms_confirm_and_moves_to_the_log() {
    let dir = tmp_dir("run");
    let pp = fixture(&dir);
    let mut st = State::new(Some(pp.display().to_string()));
    st.menu = None;
    st.pv_mode = PvMode::Run;
    pv_run(&mut st);
    assert!(st.confirm_start, "run arms the confirm");
    assert_eq!(st.tab, 2, "the confirm lives on the backup log");
    assert_eq!(st.tab_scope, TabScope::Backup);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_deletes_the_file_and_switches_to_a_survivor() {
    let dir = tmp_dir("remove");
    let pp = fixture(&dir);
    let other = dir.join("other.yaml");
    std::fs::write(
        &other,
        "name: other\ndestination:\n  mount_point: /mnt/other\n",
    )
    .unwrap();
    let mut st = State::new(Some(pp.display().to_string()));
    st.menu = None;
    // list_available sees only real config dirs — point the session at
    // the fixture by path instead: removal uses the loaded path.
    assert!(pp.exists());
    // Direct fire (the dialog choice path) — no dialog needed here.
    st.profile_err = None;
    // The survivor lookup uses profile::list_available (HOME-based);
    // in the test env that's empty, so removal lands in the empty state.
    pv_remove_yes(&mut st);
    assert!(!pp.exists(), "the file is gone");
    assert!(st.msg.contains("removed"), "got: {}", st.msg);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_refuses_while_dirty() {
    let dir = tmp_dir("removedirty");
    let pp = fixture(&dir);
    let mut st = State::new(Some(pp.display().to_string()));
    st.menu = None;
    st.profile_dirty = true;
    st.profile_edited = true;
    pv_remove_confirm(&mut st);
    assert!(st.dialog.is_none(), "the confirm dialog must not open");
    assert!(st.msg.contains("save") || st.msg.contains("discard"), "got: {}", st.msg);
    assert!(pp.exists(), "nothing was removed");
    let _ = std::fs::remove_dir_all(&dir);
}

