//! Candidate builder (#5, Kyo 2026-12-17): CRUD list for
//! `destination.candidates` — add, edit, remove the mount candidates keel
//! tries in order. Same working-copy idiom as the excludes builder: nothing
//! touches the profile until Enter applies; Esc discards everything.

use crossterm::event::KeyCode;

use crate::plan;
use crate::profile;
use crate::tui::state::{CandEdit, CandKind, CandPrompt, State};

/// Short per-candidate label: `uuid:AB12-…`, `path:/run/media/…`.
pub(crate) fn cand_label(c: &profile::DestinationCandidate) -> String {
    let (kind, val) = CandKind::split(c);
    format!("{}:{val}", kind.name())
}

/// The settings-list summary for the candidates row: every candidate's
/// short label, ` · `-joined. Empty list = "(none)".
pub(crate) fn cand_summary(items: &[profile::DestinationCandidate]) -> String {
    if items.is_empty() {
        return "(none)".to_string();
    }
    items.iter().map(cand_label).collect::<Vec<_>>().join(" · ")
}

/// Open the builder, seeded with the profile's current candidates.
pub(crate) fn open_cand_builder(st: &mut State) {
    let Some((_, prof)) = &st.profile else {
        st.msg = "no profile loaded".into();
        return;
    };
    if let Some(fe) = st.field_editor.as_mut() {
        fe.cand_edit = Some(CandEdit {
            items: prof.destination.candidates.clone(),
            sel: 0,
            prompt: None,
        });
    }
}

/// Enter on a builder row: write the working copy to the profile, rebuild
/// the plan, mark the `destination` node touched + dirty, close the builder
/// (back to the field list).
pub(crate) fn apply_cand_builder(st: &mut State) {
    let Some(items) = st.field_editor.as_ref().and_then(|fe| {
        fe.cand_edit.as_ref().map(|ce| ce.items.clone())
    }) else {
        return;
    };
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded".into();
        st.field_editor = None;
        return;
    };
    prof.destination.candidates = items.clone();
    let rebuilt = plan::build_plan(pp, prof);
    match rebuilt {
        Ok(p) => {
            st.plan = Some(p);
            st.plan_err = None;
        }
        Err(e) => st.plan_err = Some(format!("{e:#}")),
    }
    st.profile_dirty = true;
    st.touched.insert("destination");
    let shown = cand_summary(&items);
    st.msg = format!("candidates = {shown} — [s] saves it, [r] reloads discards");
    if let Some(fe) = st.field_editor.as_mut() {
        fe.cand_edit = None;
    }
}

/// Validate typed candidate input for the current kind. The Err string is
/// the user-facing refusal (the prompt stays open on refusal).
fn validate(kind: CandKind, raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(format!("a {} candidate needs a value", kind.name()));
    }
    if kind.wants_path() && !t.starts_with('/') {
        return Err(format!(
            "a {} candidate must be an absolute path (got {t:?})",
            kind.name()
        ));
    }
    Ok(t.to_string())
}

/// One key press inside the builder; swallows everything while open.
pub(crate) fn cand_key(st: &mut State, code: KeyCode) {
    let in_prompt = st
        .field_editor
        .as_ref()
        .and_then(|fe| fe.cand_edit.as_ref())
        .map(|ce| ce.prompt.is_some())
        .unwrap_or(false);
    if in_prompt {
        cand_prompt_key(st, code);
    } else {
        cand_row_key(st, code);
    }
}

/// Row mode: ↑↓ move, `a` adds, `e` edits the row, `d` deletes it,
/// Enter applies, Esc cancels without touching the profile.
fn cand_row_key(st: &mut State, code: KeyCode) {
    match code {
        KeyCode::Up => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ce) = &mut fe.cand_edit {
                    ce.sel = ce.sel.saturating_sub(1);
                }
            }
        }
        KeyCode::Down => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ce) = &mut fe.cand_edit {
                    if ce.sel + 1 < ce.items.len() {
                        ce.sel += 1;
                    }
                }
            }
        }
        KeyCode::Char('a') => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ce) = &mut fe.cand_edit {
                    ce.prompt = Some(CandPrompt {
                        editing: None,
                        kind: CandKind::Uuid,
                        chars: Vec::new(),
                        cursor: 0,
                    });
                }
            }
        }
        KeyCode::Char('e') => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ce) = &mut fe.cand_edit {
                    if let Some(c) = ce.items.get(ce.sel) {
                        let (kind, val) = CandKind::split(c);
                        let chars: Vec<char> = val.chars().collect();
                        let cursor = chars.len();
                        ce.prompt = Some(CandPrompt {
                            editing: Some(ce.sel),
                            kind,
                            chars,
                            cursor,
                        });
                    }
                }
            }
        }
        KeyCode::Char('d') => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ce) = &mut fe.cand_edit {
                    if ce.sel < ce.items.len() {
                        ce.items.remove(ce.sel);
                        ce.sel = ce.sel.saturating_sub(1);
                    }
                }
            }
        }
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => apply_cand_builder(st),
        KeyCode::Esc => {
            if let Some(fe) = st.field_editor.as_mut() {
                fe.cand_edit = None;
            }
            st.msg = "candidates unchanged".into();
        }
        _ => {}
    }
}

/// Prompt mode: kind cycles with ←/→/Tab; Enter validates and folds the
/// input into the working copy, Esc discards it. Empty values are refused
/// (a candidate without a value is meaningless — unlike excludes, there is
/// no "clear" via empty input here; use `d` to delete a row).
fn cand_prompt_key(st: &mut State, code: KeyCode) {
    match code {
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            // Owned snapshot: kind + input, then mutate.
            let Some((kind, raw, editing)) = st.field_editor.as_ref().and_then(|fe| {
                let p = fe.cand_edit.as_ref()?.prompt.as_ref()?;
                Some((p.kind, p.chars.iter().collect::<String>(), p.editing))
            }) else {
                return;
            };
            // Refusal keeps the prompt open with the buffer intact.
            let val = match validate(kind, &raw) {
                Ok(v) => v,
                Err(e) => {
                    st.msg = e;
                    return;
                }
            };
            let Some(fe) = st.field_editor.as_mut() else { return };
            let Some(ce) = &mut fe.cand_edit else { return };
            let cand = kind.make(&val);
            match editing {
                None => {
                    ce.items.push(cand);
                    ce.sel = ce.items.len() - 1;
                    ce.prompt = None;
                }
                Some(i) => {
                    if i < ce.items.len() {
                        ce.items[i] = cand;
                    }
                    ce.prompt = None;
                }
            }
        }
        KeyCode::Esc => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ce) = &mut fe.cand_edit {
                    ce.prompt = None;
                }
            }
        }
        KeyCode::Left | KeyCode::Tab | KeyCode::BackTab => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.cand_edit.as_mut().and_then(|ce| ce.prompt.as_mut()) {
                    p.kind = p.kind.prev();
                }
            }
        }
        KeyCode::Right => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.cand_edit.as_mut().and_then(|ce| ce.prompt.as_mut()) {
                    p.kind = p.kind.next();
                }
            }
        }
        KeyCode::Backspace => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.cand_edit.as_mut().and_then(|ce| ce.prompt.as_mut()) {
                    if p.cursor > 0 {
                        p.chars.remove(p.cursor - 1);
                        p.cursor -= 1;
                    }
                }
            }
        }
        KeyCode::Delete => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.cand_edit.as_mut().and_then(|ce| ce.prompt.as_mut()) {
                    if p.cursor < p.chars.len() {
                        p.chars.remove(p.cursor);
                    }
                }
            }
        }
        KeyCode::Char(c) => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.cand_edit.as_mut().and_then(|ce| ce.prompt.as_mut()) {
                    p.chars.insert(p.cursor.min(p.chars.len()), c);
                    p.cursor += 1;
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::field_editor::open_field_editor;
    use crate::tui::fields::{FieldId, field_value, visible_fields};
    use crate::tui::profile_save::save_profile;
    use crate::tui::state::State;
    use crossterm::event::KeyCode;

    fn type_chars(st: &mut State, s: &str) {
        for c in s.chars() {
            cand_key(st, KeyCode::Char(c));
        }
    }

    /// The settings list shows a candidates row under destination, with the
    /// working summary of the profile's candidates.
    #[test]
    fn candidates_row_shows_summary() {
        let dir = std::env::temp_dir().join(format!("keel-tui-cands-row-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"name: TEST
destination:
  mount_point: /mnt/backup
  candidates:
    - kind: uuid
      uuid: AB12-34
    - kind: path
      path: /run/media/kyo/x
sources:
  - path: /
    name: rootfs
"#,
        )
        .unwrap();
        let st = State::new(Some(pp.display().to_string()));
        let prof = st.profile.as_ref().unwrap().1.clone();
        let fields = visible_fields(&prof);
        let cidx = fields.iter().position(|f| f.id == FieldId::Candidates).unwrap();
        let val = field_value(FieldId::Candidates, &prof, None);
        assert_eq!(val, "uuid:AB12-34 · path:/run/media/kyo/x");
        // The row sits in the destination section, after min_free.
        assert_eq!(fields[cidx].section, "destination");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Full builder flow (#5): add (with kind cycling), validation refusals,
    /// edit, delete, Enter applies + marks `destination` touched, save round
    /// trips, Esc discards.
    #[test]
    fn cand_builder_crud_apply_save_discard() {
        let dir = std::env::temp_dir().join(format!("keel-tui-cands-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"name: TEST
destination:
  mount_point: /mnt/backup
sources:
  - path: /
    name: rootfs
"#,
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        open_field_editor(&mut st);
        open_cand_builder(&mut st);
        assert!(st.field_editor.as_ref().unwrap().cand_edit.is_some());

        // Add a uuid candidate (the prompt defaults to kind=uuid).
        cand_key(&mut st, KeyCode::Char('a'));
        type_chars(&mut st, "AB12-34");
        cand_key(&mut st, KeyCode::Enter);
        {
            let ce = st.field_editor.as_ref().unwrap().cand_edit.as_ref().unwrap();
            assert_eq!(ce.items, vec![profile::DestinationCandidate::Uuid { uuid: "AB12-34".into() }]);
            assert!(ce.prompt.is_none());
        }

        // Cycle the kind to path, add a path candidate.
        cand_key(&mut st, KeyCode::Char('a'));
        cand_key(&mut st, KeyCode::Right);
        type_chars(&mut st, "/run/media/kyo/backup");
        cand_key(&mut st, KeyCode::Enter);

        // Refusals: empty value, and a relative path for a path candidate.
        cand_key(&mut st, KeyCode::Char('a'));
        cand_key(&mut st, KeyCode::Enter); // empty → refused, prompt stays
        assert!(st.field_editor.as_ref().unwrap().cand_edit.as_ref().unwrap().prompt.is_some());
        assert!(st.msg.contains("needs a value"), "got: {}", st.msg);
        cand_key(&mut st, KeyCode::Right); // cycle uuid → path
        type_chars(&mut st, "relative/path");
        cand_key(&mut st, KeyCode::Enter);
        assert!(st.msg.contains("absolute path"), "got: {}", st.msg);
        cand_key(&mut st, KeyCode::Esc); // discard the refused input
        assert!(st.field_editor.as_ref().unwrap().cand_edit.as_ref().unwrap().prompt.is_none());
        assert_eq!(
            st.field_editor.as_ref().unwrap().cand_edit.as_ref().unwrap().items.len(),
            2,
            "refusals changed nothing"
        );

        // Edit row 0: prefill = the current kind + value.
        cand_key(&mut st, KeyCode::Up);
        cand_key(&mut st, KeyCode::Char('e'));
        {
            let p = st.field_editor.as_ref().unwrap().cand_edit.as_ref().unwrap().prompt.as_ref().unwrap();
            assert_eq!(p.kind, CandKind::Uuid);
            let pre: String = p.chars.iter().collect();
            assert_eq!(pre, "AB12-34");
        }
        type_chars(&mut st, "-CDEF");
        cand_key(&mut st, KeyCode::Enter);
        assert_eq!(
            st.field_editor.as_ref().unwrap().cand_edit.as_ref().unwrap().items[0],
            profile::DestinationCandidate::Uuid { uuid: "AB12-34-CDEF".into() }
        );

        // Delete row 1 (the path one).
        cand_key(&mut st, KeyCode::Down);
        cand_key(&mut st, KeyCode::Char('d'));
        assert_eq!(
            st.field_editor.as_ref().unwrap().cand_edit.as_ref().unwrap().items.len(),
            1
        );

        // Enter applies: profile updated, destination touched, dirty, closed.
        cand_key(&mut st, KeyCode::Enter);
        assert!(st.field_editor.as_ref().unwrap().cand_edit.is_none(), "apply closes the builder");
        assert_eq!(
            st.profile.as_ref().unwrap().1.destination.candidates,
            vec![profile::DestinationCandidate::Uuid { uuid: "AB12-34-CDEF".into() }]
        );
        assert!(st.profile_dirty && st.touched.contains("destination"));
        assert!(st.plan.is_some(), "the plan rebuilt after apply");

        // Save round trips through YAML.
        save_profile(&mut st);
        let text = std::fs::read_to_string(&pp).unwrap();
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            re.destination.candidates,
            vec![profile::DestinationCandidate::Uuid { uuid: "AB12-34-CDEF".into() }],
            "candidates survive the save, got:\n{text}"
        );

        // Esc discards: reopen, wipe everything, cancel — profile untouched.
        open_field_editor(&mut st);
        open_cand_builder(&mut st);
        cand_key(&mut st, KeyCode::Char('d'));
        assert_eq!(st.field_editor.as_ref().unwrap().cand_edit.as_ref().unwrap().items.len(), 0);
        cand_key(&mut st, KeyCode::Esc);
        assert!(st.field_editor.as_ref().unwrap().cand_edit.is_none());
        assert_eq!(
            st.profile.as_ref().unwrap().1.destination.candidates.len(),
            1,
            "Esc must not touch the profile"
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
