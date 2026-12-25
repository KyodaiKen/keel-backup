//! Excludes builder (Inc 4e, Kyo's picker spec): CRUD list for the tree
//! `excludes` field that normalizes everything typed into the portable
//! `**/name` form. The empirical semantics (4e-a, pinned 2026-12-14):
//! tar and borg only reliably honour `**/name` at any depth — bare names
//! match nothing in borg, slash patterns are root-anchored in tar — so the
//! builder promotes bare input (`cache`, `ollama-models/blobs`) to
//! `**/cache`, `**/ollama-models/blobs`, and shows the promotion live in
//! the prompt preview. borg-only `re:` patterns pass through as typed.

use crossterm::event::KeyCode;

use keel_core::profile;
use crate::tui::srcdrill::{back_from_source, finish_src_field_apply};
use crate::tui::srcfields::SrcFieldId;
use crate::tui::state::{ExclPrompt, State};

/// Normalize typed excludes input into the portable canonical form.
///
/// Rules (visible to the user via the prompt preview — nothing silent):
/// - split on commas, trim, drop empty pieces;
/// - `re:` patterns (borg-only escape hatch) pass through as typed;
/// - everything else becomes `**/<core>`, where core keeps any glob chars
///   the user typed — the `**/` prefix is what makes tar/borg match at any
///   depth, and it's the one form all three engines agree on;
/// - a trailing `/` is trimmed before promotion (`cache/` → `**/cache`);
/// - duplicates collapse, order preserved.
pub(crate) fn normalize_excludes(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for piece in raw.split(',') {
        let p = piece.trim();
        if p.is_empty() {
            continue;
        }
        let norm = if let Some(_re) = p.strip_prefix("re:") {
            p.to_string()
        } else {
            let core = p.strip_prefix("**/").unwrap_or(p).trim_end_matches('/');
            if core.is_empty() {
                continue;
            }
            format!("**/{core}")
        };
        if !out.contains(&norm) {
            out.push(norm);
        }
    }
    out
}

/// Open the builder for source `idx`, seeded with the source's current
/// excludes. Only tree sources carry excludes; anything else is refused.
pub(crate) fn open_excl_builder(st: &mut State, idx: usize) {
    let Some((_, prof)) = &st.profile else {
        st.msg = "no profile loaded".into();
        return;
    };
    let items = match prof.sources.get(idx) {
        Some(profile::SourceSpec::Tree { excludes, .. }) => excludes.clone(),
        Some(_) => {
            st.msg = "excludes only apply to tree sources".into();
            return;
        }
        None => {
            st.msg = "source vanished — back to the field list".into();
            back_from_source(st);
            return;
        }
    };
    if let Some(fe) = st.field_editor.as_mut() {
        fe.excl_edit = Some(crate::tui::state::ExclEdit {
            items,
            sel: 0,
            prompt: None,
        });
    }
}

/// Enter on a builder row: write the working copy to the field and commit
/// (plan rebuild + touched-marking + dirty flag all come from the shared
/// source-field apply tail). Empty list = clear the field.
pub(crate) fn apply_excl_builder(st: &mut State) {
    let Some((idx, items)) = st.field_editor.as_ref().and_then(|fe| {
        let idx = fe.drill?;
        let ee = fe.excl_edit.as_ref()?;
        Some((idx, ee.items.clone()))
    }) else {
        return;
    };
    let raw = items.join(", ");
    let shown = if raw.is_empty() {
        "(none — everything gets backed up)".to_string()
    } else {
        raw.clone()
    };
    finish_src_field_apply(st, idx, SrcFieldId::Excludes, &raw, "excludes", &shown);
}

/// One key press inside the builder; swallows everything while open.
pub(crate) fn excl_key(st: &mut State, code: KeyCode) {
    let in_prompt = st
        .field_editor
        .as_ref()
        .and_then(|fe| fe.excl_edit.as_ref())
        .map(|ee| ee.prompt.is_some())
        .unwrap_or(false);
    if in_prompt {
        excl_prompt_key(st, code);
    } else {
        excl_row_key(st, code);
    }
}

/// Row mode: ↑↓ move, `a` adds, `e` edits the row, `d` deletes it,
/// Enter applies, Esc cancels without touching the profile.
fn excl_row_key(st: &mut State, code: KeyCode) {
    match code {
        KeyCode::Up => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ee) = &mut fe.excl_edit {
                    ee.sel = ee.sel.saturating_sub(1);
                }
            }
        }
        KeyCode::Down => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ee) = &mut fe.excl_edit {
                    if ee.sel + 1 < ee.items.len() {
                        ee.sel += 1;
                    }
                }
            }
        }
        KeyCode::Char('a') => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ee) = &mut fe.excl_edit {
                    ee.prompt = Some(ExclPrompt {
                        editing: None,
                        chars: Vec::new(),
                        cursor: 0,
                    });
                }
            }
        }
        KeyCode::Char('e') => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ee) = &mut fe.excl_edit {
                    if let Some(item) = ee.items.get(ee.sel) {
                        let chars: Vec<char> = item.chars().collect();
                        let cursor = chars.len();
                        ee.prompt = Some(ExclPrompt {
                            editing: Some(ee.sel),
                            chars,
                            cursor,
                        });
                    }
                }
            }
        }
        KeyCode::Char('d') => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ee) = &mut fe.excl_edit {
                    if ee.sel < ee.items.len() {
                        ee.items.remove(ee.sel);
                        ee.sel = ee.sel.saturating_sub(1);
                    }
                }
            }
        }
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => apply_excl_builder(st),
        KeyCode::Esc => {
            if let Some(fe) = st.field_editor.as_mut() {
                fe.excl_edit = None;
            }
            st.msg = "excludes unchanged".into();
        }
        _ => {}
    }
}

/// Prompt mode: typing with a live normalization preview (rendered);
/// Enter folds the input into the working copy, Esc discards it.
///
/// Enter semantics: input splits on commas like the add flow — adding
/// appends every normalized pattern; editing replaces the row (empty
/// input deletes the row, extra patterns splice in after it).
fn excl_prompt_key(st: &mut State, code: KeyCode) {
    match code {
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            let raw: String = st
                .field_editor
                .as_ref()
                .and_then(|fe| fe.excl_edit.as_ref())
                .and_then(|ee| ee.prompt.as_ref())
                .map(|p| p.chars.iter().collect())
                .unwrap_or_default();
            let norm = normalize_excludes(&raw);
            let Some(fe) = st.field_editor.as_mut() else { return };
            let Some(ee) = &mut fe.excl_edit else { return };
            let Some(prompt) = ee.prompt.take() else { return };
            match prompt.editing {
                None => {
                    for n in &norm {
                        ee.items.push(n.clone());
                    }
                    if !norm.is_empty() {
                        ee.sel = ee.items.len() - 1;
                    }
                }
                Some(i) => {
                    if norm.is_empty() {
                        if i < ee.items.len() {
                            ee.items.remove(i);
                            ee.sel = ee.sel.saturating_sub(1);
                        }
                    } else {
                        ee.items[i] = norm[0].clone();
                        for (k, extra) in norm[1..].iter().enumerate() {
                            ee.items.insert(i + 1 + k, extra.clone());
                        }
                        ee.sel = (i + norm.len() - 1).min(ee.items.len() - 1);
                    }
                }
            }
        }
        KeyCode::Esc => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(ee) = &mut fe.excl_edit {
                    ee.prompt = None;
                }
            }
        }
        KeyCode::Backspace => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.excl_edit.as_mut().and_then(|ee| ee.prompt.as_mut()) {
                    if p.cursor > 0 {
                        p.chars.remove(p.cursor - 1);
                        p.cursor -= 1;
                    }
                }
            }
        }
        KeyCode::Delete => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.excl_edit.as_mut().and_then(|ee| ee.prompt.as_mut()) {
                    if p.cursor < p.chars.len() {
                        p.chars.remove(p.cursor);
                    }
                }
            }
        }
        KeyCode::Left => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.excl_edit.as_mut().and_then(|ee| ee.prompt.as_mut()) {
                    p.cursor = p.cursor.saturating_sub(1);
                }
            }
        }
        KeyCode::Right => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.excl_edit.as_mut().and_then(|ee| ee.prompt.as_mut()) {
                    if p.cursor < p.chars.len() {
                        p.cursor += 1;
                    }
                }
            }
        }
        KeyCode::Home => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.excl_edit.as_mut().and_then(|ee| ee.prompt.as_mut()) {
                    p.cursor = 0;
                }
            }
        }
        KeyCode::End => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.excl_edit.as_mut().and_then(|ee| ee.prompt.as_mut()) {
                    p.cursor = p.chars.len();
                }
            }
        }
        KeyCode::Char(c) => {
            if let Some(fe) = st.field_editor.as_mut() {
                if let Some(p) = &mut fe.excl_edit.as_mut().and_then(|ee| ee.prompt.as_mut()) {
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
    use keel_core::profile;
    use crate::tui::field_editor::open_field_editor;
    use crate::tui::srcdrill::{begin_src_edit, drill_into_source};
    use crate::tui::state::State;
    use crossterm::event::KeyCode;

    /// Full builder flow (Inc 4e): Enter on the excludes field opens the
    /// builder, the prompt normalizes typed input (`cache` → `**/cache`,
    /// comma lists split, trailing slashes trimmed), rows delete, and Enter
    /// writes the working copy to the spec + marks `sources` touched.
    /// Esc cancels without touching the profile.
    #[test]
    fn excl_builder_flows_and_normalizes() {
        let dir = std::env::temp_dir().join(format!("keel-tui-excl-{}", std::process::id()));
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
        drill_into_source(&mut st, 0);
        // Tree field order: path, excludes, subvolumes, name, category, methods.
        st.field_editor.as_mut().unwrap().sel = 1;
        begin_src_edit(&mut st);
        assert!(
            st.field_editor.as_ref().unwrap().excl_edit.is_some(),
            "Enter on excludes opens the builder (4e routing)"
        );

        // Add `cache` through the prompt → stored as `**/cache`.
        excl_key(&mut st, KeyCode::Char('a'));
        for c in "cache".chars() {
            excl_key(&mut st, KeyCode::Char(c));
        }
        excl_key(&mut st, KeyCode::Enter);
        {
            let ee = st.field_editor.as_ref().unwrap().excl_edit.as_ref().unwrap();
            assert_eq!(ee.items, vec!["**/cache".to_string()]);
            assert!(ee.prompt.is_none(), "Enter folds the prompt into the list");
        }

        // Add a comma list with a trailing slash → two normalized rows.
        excl_key(&mut st, KeyCode::Char('a'));
        for c in "ollama-models/blobs, tmp/".chars() {
            excl_key(&mut st, KeyCode::Char(c));
        }
        excl_key(&mut st, KeyCode::Enter);
        {
            let ee = st.field_editor.as_ref().unwrap().excl_edit.as_ref().unwrap();
            assert_eq!(
                ee.items,
                vec!["**/cache", "**/ollama-models/blobs", "**/tmp"]
            );
            assert_eq!(ee.sel, 2, "cursor lands on the last added row");
        }

        // Delete the middle row (Up first).
        excl_key(&mut st, KeyCode::Up);
        excl_key(&mut st, KeyCode::Char('d'));
        {
            let ee = st.field_editor.as_ref().unwrap().excl_edit.as_ref().unwrap();
            assert_eq!(ee.items, vec!["**/cache", "**/tmp"]);
            assert_eq!(ee.sel, 0, "cursor clamps after the delete");
        }

        // Apply → spec updated, builder closed, sources marked.
        excl_key(&mut st, KeyCode::Enter);
        assert!(
            st.field_editor.as_ref().unwrap().excl_edit.is_none(),
            "builder closes on apply"
        );
        match &st.profile.as_ref().unwrap().1.sources[0] {
            profile::SourceSpec::Tree { excludes, .. } => assert_eq!(
                excludes,
                &vec!["**/cache".to_string(), "**/tmp".to_string()]
            ),
            _ => panic!("wrong source kind"),
        }
        assert!(st.touched.contains("sources"));
        assert!(st.profile_dirty);

        // Reopen and cancel → profile untouched by the cancel.
        let before_excl = match &st.profile.as_ref().unwrap().1.sources[0] {
            profile::SourceSpec::Tree { excludes, .. } => excludes.clone(),
            _ => panic!("wrong source kind"),
        };
        st.field_editor.as_mut().unwrap().sel = 1;
        begin_src_edit(&mut st);
        excl_key(&mut st, KeyCode::Char('a'));
        for c in "junk".chars() {
            excl_key(&mut st, KeyCode::Char(c));
        }
        excl_key(&mut st, KeyCode::Esc); // discard prompt
        excl_key(&mut st, KeyCode::Esc); // cancel builder
        assert!(st.field_editor.as_ref().unwrap().excl_edit.is_none());
        let after_excl = match &st.profile.as_ref().unwrap().1.sources[0] {
            profile::SourceSpec::Tree { excludes, .. } => excludes.clone(),
            _ => panic!("wrong source kind"),
        };
        assert_eq!(after_excl, before_excl, "Esc must not touch the profile");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn normalize_promotes_bare_forms() {
        // bare name and bare multi-component path both promote
        assert_eq!(normalize_excludes("cache"), vec!["**/cache"]);
        assert_eq!(
            normalize_excludes("ollama-models/blobs"),
            vec!["**/ollama-models/blobs"]
        );
        // already-portable form unchanged
        assert_eq!(normalize_excludes("**/cache"), vec!["**/cache"]);
        // comma lists: split, trim, empties dropped
        assert_eq!(
            normalize_excludes("cache, tmp"),
            vec!["**/cache", "**/tmp"]
        );
        assert_eq!(normalize_excludes("  a , , b  "), vec!["**/a", "**/b"]);
        // globs survive inside the promoted core
        assert_eq!(normalize_excludes("*.tmp"), vec!["**/*.tmp"]);
        assert_eq!(normalize_excludes("**/*.tmp"), vec!["**/*.tmp"]);
        // borg-only regex passes through as typed
        assert_eq!(normalize_excludes("re:^var/log"), vec!["re:^var/log"]);
        // trailing slash trimmed before promotion
        assert_eq!(normalize_excludes("cache/"), vec!["**/cache"]);
        assert_eq!(normalize_excludes("**/a/"), vec!["**/a"]);
        // degenerate inputs drop out
        assert_eq!(normalize_excludes("**/"), Vec::<String>::new());
        assert_eq!(normalize_excludes(""), Vec::<String>::new());
        assert_eq!(normalize_excludes(" , "), Vec::<String>::new());
        // duplicates collapse, order preserved
        assert_eq!(normalize_excludes("b, a, **/b, b/"), vec!["**/b", "**/a"]);
    }
}