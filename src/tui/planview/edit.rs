//! Inline editing of the consolidated plan view (split pass 2026-12-21 —
//! extracted from the old monolithic planview.rs; behavior unchanged).
//!
//! The old field-editor modal merged INTO the view (concept: "no separate
//! editor modal"): every editable field is a row, Enter (or the [Edit row]
//! button) opens an inline prompt at the bottom. [`pv_key`] is the view's
//! key handler; the `apply_*` functions write the edited values back into
//! the profile (with the restore-on-failed-rebuild guarantee).

use crossterm::event::KeyCode;
use crate::plan;
use crate::profile;
use crate::tui::cands::cand_summary;
use crate::tui::excl::normalize_excludes;
use crate::tui::fields::{field_apply, field_value, FIELDS, FieldId};
use crate::tui::profile_save::save_profile;
use crate::tui::profiles::{open_picker, open_switcher};
use crate::tui::srcfields::{src_def, src_field_apply, src_field_value, SrcFieldId};
use crate::tui::state::{NamePrompt, NamePurpose, State};
use super::*;

/// Open the inline prompt for `target`, prefilled with the current value.
/// (Candidates edit as `kind:value, …` CSV — the prefill converts the
/// ` · `-joined display summary back into that form.)
pub(crate) fn pv_open_edit(st: &mut State, target: PvTarget) {
    if st.running {
        st.msg = "a run is going on — editing resumes after it".into();
        return;
    }
    let Some((_, prof)) = st.profile.as_ref() else {
        st.msg = "no profile loaded — nothing to edit (o seeds, n creates)".into();
        return;
    };
    let (label, value) = match &target {
        PvTarget::Field(id) => {
            let def = FIELDS.iter().find(|f| f.id == *id).expect("every FieldId has a def");
            let v = if *id == FieldId::Candidates {
                cand_summary(&prof.destination.candidates)
            } else {
                field_value(*id, prof, st.pv_borg_stage.as_ref())
            };
            (def.label.to_string(), v)
        }
        PvTarget::SourceMain { idx } => {
            let Some(spec) = prof.sources.get(*idx) else {
                st.msg = "source vanished — reload (r)".into();
                return;
            };
            let fid = main_field(spec).expect("source has a main field");
            let def = src_def(fid);
            (
                format!("{} (source #{idx})", def.label),
                src_field_value(fid, spec),
            )
        }
        PvTarget::SrcField { idx, id } => {
            let Some(spec) = prof.sources.get(*idx) else {
                st.msg = "source vanished — reload (r)".into();
                return;
            };
            let def = src_def(*id);
            (
                format!("{} (source #{idx})", def.label),
                src_field_value(*id, spec),
            )
        }
    };
    let prefill = if matches!(target, PvTarget::Field(FieldId::Candidates)) {
        // "uuid:A · path:B" → "uuid:A, path:B"; "(none)" → empty.
        if value == "(none)" {
            String::new()
        } else {
            value.replace(" · ", ", ")
        }
    } else {
        value
    };
    st.pv_edit = Some(PvEdit {
        target,
        ed: LineEditor::seeded(&prefill),
        label,
    });
}

/// Enter in the inline prompt: validate + apply. Refusals keep the prompt
/// open with the buffer intact (house idiom).
pub(crate) fn pv_apply_edit(st: &mut State) {
    let Some((target, raw, label)) = st.pv_edit.as_ref().map(|pe| {
        (pe.target.clone(), pe.ed.text(), pe.label.clone())
    }) else {
        return;
    };
    // Candidates: the `kind:value, …` CSV form.
    if let PvTarget::Field(FieldId::Candidates) = target {
        apply_cands_csv(st, &raw);
        return;
    }
    match target {
        PvTarget::Field(id) => apply_field(st, id, &raw, &label),
        PvTarget::SourceMain { idx } => {
            let field = st
                .profile
                .as_ref()
                .and_then(|(_, p)| p.sources.get(idx))
                .and_then(main_field);
            match field {
                Some(fid) => apply_src_field(st, idx, fid, &raw, &label),
                None => {
                    st.msg = "source kind changed under the prompt — Esc, then re-open".into();
                    st.pv_edit = None;
                }
            }
        }
        PvTarget::SrcField { idx, id } => apply_src_field(st, idx, id, &raw, &label),
    }
}

/// Cancel the inline prompt.
pub(crate) fn pv_cancel_edit(st: &mut State) {
    st.pv_edit = None;
    st.msg = "edit cancelled".into();
}

/// One key press in the view layer. Returns true when consumed (Esc falls
/// through so the global ESC→menu arm owns it; `q`/Ctrl+C/1-4/arrows-out
/// stay global too).
pub(crate) fn pv_key(st: &mut State, code: KeyCode) -> bool {
    // The inline prompt owns EVERY key while open.
    if st.pv_edit.is_some() {
        match code {
            KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => pv_apply_edit(st),
            KeyCode::Esc => pv_cancel_edit(st),
            code => {
                if let Some(pe) = st.pv_edit.as_mut() {
                    pe.ed.key(code);
                }
            }
        }
        return true;
    }
    match code {
        KeyCode::Up => {
            pv_up(st);
            true
        }
        KeyCode::Down => {
            pv_down(st);
            true
        }
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
            pv_enter(st);
            true
        }
        KeyCode::Char(' ') | KeyCode::Char('x') | KeyCode::Char('X') => {
            pv_toggle(st);
            true
        }
        // Save/reload/switch/new/dest — the same keys the global arms
        // handled on the old plan tab (the view owns them now; the guards
        // mirror the global arms exactly).
        KeyCode::Char('s') | KeyCode::Char('S') => {
            if !st.running {
                save_profile(st);
            }
            true
        }
        KeyCode::Char('r') | KeyCode::Char('R') => {
            if !st.running {
                let dirty = st.profile_dirty;
                st.pv_edit = None;
                st.reload();
                st.msg = if dirty {
                    "profile reloaded — unsaved changes discarded".into()
                } else {
                    "profile reloaded".into()
                };
            }
            true
        }
        KeyCode::Char('p') | KeyCode::Char('P') => {
            if !st.running {
                open_switcher(st);
            }
            true
        }
        KeyCode::Char('n') | KeyCode::Char('N') => {
            if !st.running && st.name_prompt.is_none() {
                st.name_prompt = Some(NamePrompt {
                    title: "new profile".into(),
                    chars: Vec::new(),
                    cursor: 0,
                    purpose: NamePurpose::NewProfile,
                });
            }
            true
        }
        // eb158ad#B4: `d` = Dest (the picker); `D` = Remove (the Manage
        // button's new (⬆D) shortcut — the shift convention, buttons.rs).
        KeyCode::Char('d') => {
            if !st.running {
                open_picker(st);
            }
            true
        }
        KeyCode::Char('D') => {
            if st.pv_mode == PvMode::Manage && !st.running {
                pv_remove_confirm(st);
            }
            true
        }
        // Narrow terminals: flip between the plan and options pages
        // (wide: the view shows everything, the key says so).
        KeyCode::Char('v') | KeyCode::Char('V') => {
            pv_toggle_page(st);
            true
        }
        // Tab/BackTab (Kyo 15:32): wide → focus flips between the two
        // side panels; narrow → same as `v` (pages). Consumed here so the
        // global tab-cycling arm never sees it on this screen.
        KeyCode::Tab | KeyCode::BackTab => {
            pv_tab_panel(st);
            true
        }
        // Run mode: `b` = start the backup (the ▶ Run button's key —
        // Kyo 15:32 asked for a keyboard hint; `b` for backup is free on
        // this screen: the restore tab's `b` = browse lives on another
        // tab, and Manage mode declines the key).
        KeyCode::Char('b') | KeyCode::Char('B') => {
            if st.pv_mode == PvMode::Run && !st.running {
                pv_run(st);
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

// ---- apply implementations ---------------------------------------------------

/// Static-field apply: [`field_apply`] + the plan rebuild + targeted-save
/// marking (mirrors the old field editor's `apply_field_edit` exactly —
/// borg staging included).
fn apply_field(st: &mut State, id: FieldId, raw: &str, label: &str) {
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded".into();
        st.pv_edit = None;
        return;
    };
    let node = FIELDS
        .iter()
        .find(|f| f.id == id)
        .map(|f| f.node)
        .unwrap_or("profile");
    let stage = &mut st.pv_borg_stage;
    let changed = match field_apply(id, prof, raw, stage) {
        Ok(c) => c,
        Err(e) => {
            st.msg = e; // the prompt stays open with the buffer intact
            return;
        }
    };
    if !changed {
        // Borg staging-only edit: repo/passphrase_file still incomplete —
        // the profile is untouched, so no dirty/touched/plan work.
        st.msg = format!(
            "{label} staged — the borg block materialises once repo is set \
             and passphrase_file (or the profile env_file) is set"
        );
        st.pv_edit = None;
        return;
    }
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
    st.touched.insert(node);
    if id == FieldId::Name {
        // An explicitly typed name outranks the file-name sync (Kyo,
        // 2026-12-14 — same rule the old editor applied).
        st.name_set_in_editor = true;
    }
    let shown = if raw.trim().is_empty() {
        "(unset)".to_string()
    } else {
        raw.trim().to_string()
    };
    st.msg = format!("{label} = {shown} — [s] saves it, [r] reloads discards");
    st.pv_edit = None;
    clamp_sel(st);
}

/// Source-field apply: [`src_field_apply`] + rebuild + `sources` marking.
/// Excludes get the builder's normalization (`cache/` → `**/cache`) before
/// the apply — the inline prompt replaces the old excludes builder.
fn apply_src_field(st: &mut State, idx: usize, field: SrcFieldId, raw: &str, label: &str) {
    let raw = if field == SrcFieldId::Excludes {
        normalize_excludes(raw).join(", ")
    } else {
        raw.to_string()
    };
    {
        let Some((_, prof)) = st.profile.as_mut() else {
            st.msg = "no profile loaded".into();
            st.pv_edit = None;
            return;
        };
        let Some(spec) = prof.sources.get_mut(idx) else {
            st.msg = "source vanished — reload (r)".into();
            st.pv_edit = None;
            return;
        };
        if let Err(e) = src_field_apply(field, spec, &raw) {
            st.msg = e; // the prompt stays open
            return;
        }
    }
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded".into();
        st.pv_edit = None;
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
    let shown = if raw.trim().is_empty() {
        "(unset)".to_string()
    } else {
        raw.trim().to_string()
    };
    st.msg = format!("{label} = {shown} — [s] saves it, [r] reloads discards");
    st.pv_edit = None;
    clamp_sel(st);
}

/// Candidates apply: parse the `kind:value, …` CSV into
/// `destination.candidates`. Any malformed item refuses (the prompt stays
/// open, the message names the item); empty input clears the list.
fn apply_cands_csv(st: &mut State, raw: &str) {
    let mut items: Vec<profile::DestinationCandidate> = Vec::new();
    for (i, part) in raw.split(',').enumerate() {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let Some((kind, val)) = p.split_once(':') else {
            st.msg = format!(
                "candidate {}: `{p}` — use `kind:value` with kind = uuid, path, device or label",
                i + 1
            );
            return;
        };
        let val = val.trim();
        if val.is_empty() {
            st.msg = format!("candidate {}: `{p}` — empty value", i + 1);
            return;
        }
        let c = match kind.trim() {
            "uuid" => profile::DestinationCandidate::Uuid {
                uuid: val.to_string(),
            },
            "path" => {
                if !val.starts_with('/') {
                    st.msg = format!("candidate {}: path must be absolute (got {val:?})", i + 1);
                    return;
                }
                profile::DestinationCandidate::Path {
                    path: val.to_string().into(),
                }
            }
            "device" => {
                if !val.starts_with('/') {
                    st.msg = format!(
                        "candidate {}: device must be absolute (got {val:?})",
                        i + 1
                    );
                    return;
                }
                profile::DestinationCandidate::Device {
                    device: val.to_string().into(),
                }
            }
            "label" => profile::DestinationCandidate::Label {
                label: val.to_string(),
            },
            other => {
                st.msg = format!(
                    "candidate {}: unknown kind `{other}` — use uuid, path, device or label",
                    i + 1
                );
                return;
            }
        };
        items.push(c);
    }
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded".into();
        st.pv_edit = None;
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
    st.msg = format!(
        "candidates = {} — [s] saves it, [r] reloads discards",
        cand_summary(&items)
    );
    st.pv_edit = None;
}
