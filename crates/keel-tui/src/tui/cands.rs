//! Candidate builder (#5, Kyo 2026-12-17): CRUD list for
//! `destination.candidates` — add, edit, remove the mount candidates keel
//! tries in order. Same working-copy idiom as the excludes builder: nothing
//! touches the profile until Enter applies; Esc discards everything.

use crossterm::event::KeyCode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use keel_core::plan;
use keel_core::profile;
use crate::tui::modals::overlay;
use crate::tui::render::hint_lines_white;
use crate::tui::state::{CandEdit, CandKind, CandPrompt, State};
use crate::tui::buttons;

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

/// eb158ad#B5: open the candidate builder modal DIRECTLY (the plan view's
/// entry point). The field editor opens as the builder's backdrop — the
/// builder is the window the user asked for; apply/Esc close BOTH and
/// return to the plan view (the field list is scaffolding nobody opens
/// on its own anymore).
pub(crate) fn open_cand_modal(st: &mut State) {
    if st.profile.is_none() {
        st.msg = "no profile loaded — nothing to edit (o seeds, n creates)".into();
        return;
    }
    crate::tui::field_editor::open_field_editor(st);
    if st.field_editor.is_some() {
        open_cand_builder(st);
    }
}

/// Click-to-SELECT on a builder row (the mouse contract's SELECT half —
/// keys keep working in parallel). Refused while the add/edit prompt is
/// open (the prompt owns the keys then).
pub(crate) fn cand_row_select(st: &mut State, idx: usize) {
    let Some(fe) = st.field_editor.as_mut() else { return };
    let Some(ce) = &mut fe.cand_edit else { return };
    if ce.prompt.is_none() && idx < ce.items.len() {
        ce.sel = idx;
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
    st.profile_edited = true;
    st.touched.insert("destination");
    let shown = cand_summary(&items);
    st.msg = format!("candidates = {shown} — [s] saves it, [r] reloads discards");
    // eb158ad#B5: apply closes the WHOLE editor — back to the plan view
    // (the field list behind the builder is scaffolding; returning to it
    // would strand the user in a window they never opened).
    st.field_editor = None;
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
            // eb158ad#B5: Esc leaves the builder ENTIRELY (back to the
            // plan view) — same reasoning as apply: the field list behind
            // is scaffolding, not a place the user asked to land.
            st.field_editor = None;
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

        // Enter applies: profile updated, destination touched, dirty, and
        // the WHOLE editor closes (eb158ad#B5 — back to the plan view).
        cand_key(&mut st, KeyCode::Enter);
        assert!(st.field_editor.is_none(), "apply closes the whole editor");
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

        // Esc discards: reopen, wipe everything, cancel — profile untouched
        // and the whole editor closes (eb158ad#B5).
        open_field_editor(&mut st);
        open_cand_builder(&mut st);
        cand_key(&mut st, KeyCode::Char('d'));
        assert_eq!(st.field_editor.as_ref().unwrap().cand_edit.as_ref().unwrap().items.len(), 0);
        cand_key(&mut st, KeyCode::Esc);
        assert!(st.field_editor.is_none(), "Esc closes the whole editor");
        assert_eq!(
            st.profile.as_ref().unwrap().1.destination.candidates.len(),
            1,
            "Esc must not touch the profile"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// eb158ad#B5 render smoke: the modal actually DRAWS — title, row-mode
    /// verbs, clickable rows — and the prompt mode swaps to the Keep/
    /// Discard/Kind trio. No panic, no missing labels.
    #[test]
    fn cand_modal_renders_buttons_and_rows() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir = std::env::temp_dir().join(format!("keel-tui-cands-render-{}", std::process::id()));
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
      uuid: SEED-1
sources:
  - path: /
    name: rootfs
"#,
        )
        .unwrap();
        let mut st = State::new(Some(pp.display().to_string()));
        st.menu = None;
        open_cand_modal(&mut st);
        assert!(st.field_editor.is_some(), "the modal opened");
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let flat = |term: &Terminal<TestBackend>| -> String {
            let buf = term.backend().buffer().clone();
            (0..30)
                .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let all = flat(&term);
        assert!(all.contains("candidate builder"), "modal title missing:\n{all}");
        assert!(all.contains("Add"), "Add button missing");
        assert!(all.contains("Apply"), "Apply button missing");
        assert!(
            st.hits.rows.iter().any(|r| r.kind == crate::tui::buttons::RowKind::CandRow),
            "no CandRow hits registered"
        );

        // Prompt mode: the row verbs swap to Keep/Discard/Kind.
        cand_key(&mut st, KeyCode::Char('a'));
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let all = flat(&term);
        assert!(all.contains("Keep") && all.contains("Kind"), "prompt buttons missing:\n{all}");
        assert!(!all.contains("Apply"), "row verbs must not show in prompt mode");

        std::fs::remove_dir_all(&dir).ok();
    }
}

/// The candidate builder box (#5, Kyo 2026-12-17): CRUD list of
/// `destination.candidates` + add/edit prompt with a kind selector — same
/// windowing idiom as the excludes builder. eb158ad#B5: real buttons for
/// every verb (row mode: Add/Edit/Remove/Apply/Cancel; prompt mode:
/// Keep/Discard/Kind) and rows register as [`buttons::RowKind::CandRow`]
/// (click-to-select — the mouse contract's SELECT half; keys keep working
/// in parallel).
pub(crate) fn render_cand_builder(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    const MAXROWS: usize = 8;
    const MAXW: usize = 56;
    // Snapshot the layout state FIRST — the button bar at the end needs
    // `&mut st.hits`, and the `st.field_editor` borrow must be dead by then.
    let (n_items, sel, start, rows_shown, prompt_open, prompt, labels) = {
        let Some(fe) = &st.field_editor else { return };
        let Some(ce) = &fe.cand_edit else { return };
        (
            ce.items.len(),
            ce.sel,
            ce.sel.saturating_sub(MAXROWS.saturating_sub(1)),
            ce.items.len().min(MAXROWS).max(1),
            ce.prompt.is_some(),
            ce.prompt
                .as_ref()
                .map(|p| (p.kind, p.chars.clone(), p.cursor, p.editing)),
            ce.items.iter().map(cand_label).collect::<Vec<_>>(),
        )
    };
    let w = area.width.saturating_sub(4).clamp(48, 84);

    // ---- buttons (eb158ad#B5) --------------------------------------------
    let btns: Vec<buttons::BtnSpec> = if prompt_open {
        vec![
            buttons::BtnSpec::new("cand:keep", "Keep", None).with_hint(" (enter)"),
            buttons::BtnSpec::new("cand:discard", "Discard", None).with_hint(" (esc)"),
            buttons::BtnSpec::new("cand:kind", "Kind", None).with_hint(" (→)"),
        ]
    } else {
        vec![
            buttons::BtnSpec::new("cand:add", "Add", Some('a')),
            buttons::BtnSpec::new("cand:edit", "Edit", Some('e')),
            buttons::BtnSpec::new("cand:remove", "Remove", Some('d')),
            buttons::BtnSpec::new("cand:apply", "Apply", None).with_hint(" (enter)"),
            buttons::BtnSpec::new("cand:cancel", "Cancel", None).with_hint(" (esc)"),
        ]
    };
    let widths: Vec<u16> = btns.iter().map(|b| buttons::button_width(&b.text())).collect();
    let btn_rows = buttons::wrap_buttons(&widths, w.saturating_sub(2)).len().max(1) as u16;
    let bar_h = btn_rows * 3 + btn_rows.saturating_sub(1);

    // Footer keeps only the non-interactive info line — the verb hints now
    // live on the buttons (scan-picker idiom, bug 3b1e608-5).
    let footer: Vec<Line> = if prompt_open {
        Vec::new()
    } else {
        hint_lines_white("order = trial order: the first mounted/usable candidate wins", w)
    };
    // Placeholder counts as one row so the empty list keeps the box height.
    let h = (rows_shown as u16
        + 5 // title + blank + blank + borders
        + footer.len() as u16
        + bar_h
        + if prompt_open { 3 } else { 0 }) // kind + input + blank
        .clamp(8, 28);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed.
    st.hits.overlay_rects.push(parea);
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " destination candidates — tried in order ".to_string(),
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    // Window the rows so the cursor stays visible (same idiom as the others).
    if n_items == 0 {
        lines.push(Line::styled(
            "   (no candidates — a run needs at least one)".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
    }
    for ii in start..(start + rows_shown).min(n_items) {
        let selected = ii == sel && !prompt_open;
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if selected { ">  " } else { "   " },
            Style::default().fg(Color::Yellow),
        ));
        spans.push(Span::styled(
            format!("{:>2}. ", ii + 1),
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            labels[ii].as_str(),
            Style::default().fg(if selected { Color::White } else { Color::Gray }),
        ));
        let mut line = Line::from(spans);
        if selected {
            line = line.style(Style::default().bg(Color::Blue));
        }
        lines.push(line);
    }
    lines.push(Line::from(Span::raw("")));
    if let Some((kind, chars, cursor, editing)) = &prompt {
        // Kind selector line: the current kind stands out, the cycle hint
        // sits next to it.
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            "  kind: ".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
        for k in [CandKind::Uuid, CandKind::Path, CandKind::Device, CandKind::Label] {
            let cur = k == *kind;
            spans.push(Span::styled(
                format!("{} ", k.name()),
                Style::default()
                    .fg(if cur { Color::Yellow } else { Color::DarkGray })
                    .add_modifier(if cur { Modifier::BOLD } else { Modifier::empty() }),
            ));
        }
        spans.push(Span::styled(
            "(←/→ cycle)".to_string(),
            Style::default().fg(Color::White),
        ));
        lines.push(Line::from(spans));
        // Input line: inverted block at the cursor, long buffers windowed.
        let verb = if editing.is_some() { "edit" } else { "add" };
        let cut = (*cursor).min(chars.len());
        let istart = cut.saturating_sub(MAXW.saturating_sub(1));
        let iend = (istart + MAXW).min(chars.len());
        let before: String = chars[istart..cut].iter().collect();
        let block = chars.get(cut).copied().unwrap_or(' ');
        let after: String = chars[cut..iend].iter().skip(1).collect();
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            format!("  {verb}: {before}"),
            Style::default().fg(Color::White),
        ));
        spans.push(Span::styled(
            block.to_string(),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(after, Style::default().fg(Color::White)));
        lines.push(Line::from(spans));
        lines.push(Line::from(Span::raw("")));
    }
    lines.extend(footer);
    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(" candidate builder ")
            .border_style(Style::default().fg(Color::Cyan)),
        lines,
        false,
        (0, 0),
    );

    // ---- clickable rows + button bar (eb158ad#B5) --------------------------
    // Rows register as CandRow (click selects — SELECT half of the contract);
    // the bar fires the verbs (click-release inside — house mouse contract).
    for ii in start..(start + rows_shown).min(n_items) {
        buttons::register_row(
            &mut st.hits,
            buttons::RowKind::CandRow,
            ii,
            ratatui::layout::Rect {
                x: parea.x + 1,
                y: parea.y + 3 + (ii - start) as u16,
                width: w.saturating_sub(2),
                height: 1,
            },
        );
    }
    let pressed = st.hits.pressed.clone();
    let hover = st.hits.hover.clone();
    buttons::draw_button_bar(
        f,
        &mut st.hits,
        ratatui::layout::Rect {
            x: parea.x + 1,
            y: parea.y + parea.height - 1 - bar_h,
            width: w.saturating_sub(2),
            height: bar_h + 1,
        },
        &btns,
        pressed.as_deref(),
        hover.as_deref(),
    );
}
