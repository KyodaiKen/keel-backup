//! The consolidated profile/plan view (TUI concept 2026-12-21, increment ③ —
//! "one place for the plan, one place for the options").
//!
//! This is the SHARED widget behind both greeting-menu entries:
//! * **Manage backup plans** ([`PvMode::Manage`]) — the full profile
//!   surface: metadata, destination, sources (toggle + inline main-value
//!   edit + per-source fields), method checkboxes, borg setup, engines,
//!   retention, env file.
//! * **Start a Backup** ([`PvMode::Run`]) — the SAME view plus the ▶ Run
//!   action (the confirm + elevation flow lives on the backup log).
//!
//! The old field-editor modal merged INTO this view (concept: "no separate
//! editor modal"): every editable field is a row, and Enter (or the
//! [Edit row] button) opens an INLINE prompt at the bottom of the view.
//! Rows rebuild from the profile on every render/keypress — `plan_sel`
//! indexes the flat list; section headers are rows too, navigation skips
//! them. The source/method toggles live in [`crate::tui::plantab`] (shared
//! with their tests): `active` flag + method-list membership, each with
//! the restore-on-failed-rebuild guarantee.
//!
//! Kyo's stranded-trap (2026-12-18) applies here too: the rows are built
//! from the PROFILE alone — a profile whose plan fails to build still
//! shows every field, so the fix can be typed right where the error is.

use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;
use crate::plan::{self, MethodKind};
use crate::profile;
use crate::tui::buttons::{self, button_width, wrap_buttons, BtnSpec};
use crate::tui::cands::cand_summary;
use crate::tui::dialogs::{self, DialogState};
use crate::tui::excl::normalize_excludes;
use crate::tui::fields::{field_apply, field_value, FIELDS, FieldId};
use crate::tui::input::LineEditor;
use crate::tui::plantab::{
    canonical_kind, canonical_write_name, kind_canonical_name, method_tag, toggle_active_source,
    toggle_method_at,
};
use crate::tui::profile_save::save_profile;
use crate::tui::profiles::{open_picker, open_switcher};
use crate::tui::srcfields::{
    methods_of, source_label, src_def, src_field_apply, src_field_value, src_fields, SrcFieldId,
};
use crate::tui::srcpickers::method_options;
use crate::tui::state::{NamePrompt, NamePurpose, State, TabScope};

/// Which greeting-menu entry opened the view: the Run mode adds the ▶ Run
/// action; Manage mode offers profile Remove instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PvMode {
    /// "Manage backup plans" — full editing surface + profile Remove.
    #[default]
    Manage,
    /// "Start a Backup based on a plan" — same view + the Run action.
    Run,
}

/// One visible row of the consolidated view; `plan_sel` indexes this flat
/// list. Headers are rows too (navigation skips them — they carry no state).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PvRow {
    /// Section header — not selectable.
    Header(&'static str),
    /// A static profile field (metadata, destination, borg, engines, …).
    Field { id: FieldId },
    /// A source: space/x flips its `active` flag; Enter inline-edits the
    /// kind's MAIN field (path / database / images / device / include).
    Source { idx: usize, active: bool },
    /// A secondary field of a source (excludes, subvolumes, name, category,
    /// pg_dump params, …) — Enter inline-edits it.
    SrcField { idx: usize, id: SrcFieldId },
    /// A method checkbox under an ACTIVE source — space/x or Enter flips
    /// its membership in the source's `methods:` list.
    Method { idx: usize, name: String, checked: bool },
}

/// What an open inline prompt edits.
#[derive(Debug, Clone)]
pub(crate) enum PvTarget {
    Field(FieldId),
    SourceMain { idx: usize },
    SrcField { idx: usize, id: SrcFieldId },
}

/// The open inline prompt: what it edits + the hand-rolled buffer.
#[derive(Debug, Clone)]
pub(crate) struct PvEdit {
    pub(crate) target: PvTarget,
    pub(crate) ed: LineEditor,
    pub(crate) label: String,
}

/// The kind's MAIN field — the one the source row's Enter edits (the value
/// `source_label` shows). None for kinds without a single main value
/// (systemd_state, efi — their source rows have nothing to edit inline).
fn main_field(spec: &profile::SourceSpec) -> Option<SrcFieldId> {
    match spec {
        profile::SourceSpec::Tree { .. } => Some(SrcFieldId::Path),
        profile::SourceSpec::PgDump { .. } => Some(SrcFieldId::Database),
        profile::SourceSpec::PodmanSave { .. } => Some(SrcFieldId::Images),
        profile::SourceSpec::Gpt { .. } => Some(SrcFieldId::Device),
        profile::SourceSpec::Creds { .. } => Some(SrcFieldId::Include),
        profile::SourceSpec::SystemdState { .. } | profile::SourceSpec::Efi { .. } => None,
    }
}

/// The effective method list of source `idx` (canonical write names): the
/// STORED list, else the kind default the plan resolved. Empty when neither
/// exists (a failed plan build — the rows still show, all unchecked).
fn effective_methods(st: &State, spec: &profile::SourceSpec, idx: usize) -> Vec<String> {
    match methods_of(spec) {
        Some(stored) => stored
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
    }
}

/// The flat row list — built from the PROFILE (the plan only enriches the
/// method checked-state; a broken plan never hides the editable fields).
pub(crate) fn pv_rows(st: &State) -> Vec<PvRow> {
    let Some((_, prof)) = st.profile.as_ref() else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    // ---- profile metadata ----
    rows.push(PvRow::Header("profile"));
    rows.push(PvRow::Field { id: FieldId::Name });
    rows.push(PvRow::Field { id: FieldId::Description });
    // ---- sources: the plan itself ----
    rows.push(PvRow::Header("sources"));
    for (idx, spec) in prof.sources.iter().enumerate() {
        let active = spec.active();
        rows.push(PvRow::Source { idx, active });
        if !active {
            continue;
        }
        // Secondary fields: everything except the main field (edited via
        // the source row) and Methods (the checkbox rows below).
        let main = main_field(spec);
        for def in src_fields(spec) {
            if def.id == SrcFieldId::Methods || main == Some(def.id) {
                continue;
            }
            rows.push(PvRow::SrcField { idx, id: def.id });
        }
        // Method checkboxes: the picker's applicable set, checked state =
        // the effective list.
        let checked = effective_methods(st, spec, idx);
        let fs_btrfs = match spec {
            profile::SourceSpec::Tree { path, .. } => {
                crate::detect::fs_type(path).as_deref() == Some("btrfs")
            }
            _ => false,
        };
        for opt in method_options(spec, fs_btrfs) {
            rows.push(PvRow::Method {
                idx,
                checked: checked.iter().any(|c| *c == opt.value),
                name: opt.value,
            });
        }
    }
    // ---- destination ----
    rows.push(PvRow::Header("destination"));
    for id in [
        FieldId::MountPoint,
        FieldId::BackupsDir,
        FieldId::MinFree,
        FieldId::Candidates,
    ] {
        rows.push(PvRow::Field { id });
    }
    // ---- borg (ALWAYS visible — Kyo dca19fa:2: hiding it until a block
    // existed confused anyone who had not set borg up yet) ----
    rows.push(PvRow::Header("borg — methods.borg"));
    for id in [
        FieldId::BorgRepo,
        FieldId::BorgPassphraseFile,
        FieldId::BorgCompression,
        FieldId::BorgKeepDaily,
        FieldId::BorgKeepWeekly,
        FieldId::BorgKeepMonthly,
    ] {
        rows.push(PvRow::Field { id });
    }
    // ---- engines / retention / environment ----
    rows.push(PvRow::Header("engines"));
    rows.push(PvRow::Field { id: FieldId::ZstdLevel });
    rows.push(PvRow::Field { id: FieldId::ZstdThreads });
    rows.push(PvRow::Header("retention"));
    rows.push(PvRow::Field { id: FieldId::RetentionKeep });
    rows.push(PvRow::Header("environment"));
    rows.push(PvRow::Field { id: FieldId::EnvFile });
    rows
}

/// Row count — for cursor clamping after a rebuild changed the list.
pub(crate) fn pv_row_count(st: &State) -> usize {
    pv_rows(st).len()
}

// ---- the responsive split (Kyo 15:13) ----------------------------------------
//
// Wide terminals show the view as TWO panels: left = profile + sources
// (the plan), right = destination / borg / engines / retention / env (the
// options). Narrow terminals can't fit both — the view PAGES instead:
// `pv_page` 0 = the plan page, 1 = the options page (`v` / the page
// button flips).

/// Below this width the side panel doesn't fit — the view pages instead.
pub(crate) const PV_SIDE_MIN_W: u16 = 100;

/// The width the responsive decision uses: the last rendered width; 0
/// (never rendered — tests) counts as wide.
fn pv_eff_width(st: &State) -> u16 {
    if st.pv_last_w == 0 {
        120
    } else {
        st.pv_last_w
    }
}

/// True when the terminal is too narrow for the side panel → pages.
pub(crate) fn pv_narrow(st: &State) -> bool {
    pv_eff_width(st) < PV_SIDE_MIN_W
}

/// The page (0 = plan, 1 = options) of every row — derived from the
/// section headers, so the split survives any row-list change.
fn pv_row_pages(rows: &[PvRow]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rows.len());
    let mut page = 0u8;
    for r in rows {
        if let PvRow::Header(h) = r {
            if matches!(
                *h,
                "destination" | "borg — methods.borg" | "engines" | "retention" | "environment"
            ) {
                page = 1;
            }
        }
        out.push(page);
    }
    out
}

/// The page whose rows the cursor navigates: narrow → the open page;
/// wide → the FOCUSED side panel (`pv_focus_side`, Tab flips it —
/// Kyo 15:32).
pub(crate) fn pv_cur_page(st: &State) -> u8 {
    if pv_narrow(st) {
        st.pv_page
    } else {
        st.pv_focus_side as u8
    }
}

/// The row indices on the CURRENT page (headers included) — narrow:
/// the open page; wide: the focused panel's rows.
pub(crate) fn pv_page_indices(st: &State) -> Vec<usize> {
    let rows = pv_rows(st);
    let pages = pv_row_pages(&rows);
    let cur = pv_cur_page(st);
    (0..rows.len()).filter(|&i| pages[i] == cur).collect()
}

/// The SELECTABLE (non-header) indices on the current page — the cursor
/// navigation list.
fn pv_nav_indices(st: &State) -> Vec<usize> {
    let rows = pv_rows(st);
    pv_page_indices(st)
        .into_iter()
        .filter(|&i| !matches!(rows[i], PvRow::Header(_)))
        .collect()
}

/// Tab / BackTab (Kyo 15:32): flip focus between the plan and options
/// panels — the wide layout's two side panels, the narrow layout's two
/// pages (same as `v`). The cursor lands on the new panel's first
/// selectable row; an open prompt closes (it targets a row that may live
/// on the other side).
pub(crate) fn pv_tab_panel(st: &mut State) {
    if pv_narrow(st) {
        pv_toggle_page(st);
        return;
    }
    st.pv_focus_side = !st.pv_focus_side;
    st.pv_edit = None;
    // Land the cursor on the new panel's first selectable row + reset
    // that panel's scroll to its top.
    if let Some(&first) = pv_nav_indices(st).first() {
        st.plan_sel = first;
    }
    if st.pv_focus_side {
        st.pv_side_scroll = 0;
    } else {
        st.plan_scroll = 0;
    }
}

/// `v` / the page button: flip between the plan and options pages. Only
/// meaningful on narrow terminals (wide shows everything — the page state
/// is then inert, so flipping says so instead of silently doing nothing).
pub(crate) fn pv_toggle_page(st: &mut State) {
    if !pv_narrow(st) {
        st.msg = "the window is wide — all sections are visible".into();
        return;
    }
    st.pv_page = 1 - st.pv_page;
    // An open prompt targets a row that may live on the other page.
    st.pv_edit = None;
    // Land the cursor on the first selectable row of the new page.
    if let Some(&first) = pv_nav_indices(st).first() {
        st.plan_sel = first;
    }
    st.plan_scroll = 0;
    st.pv_side_scroll = 0;
}

/// Mouse: click a row — move the cursor to it. A header click lands on
/// the next selectable row below (headers carry no state).
pub(crate) fn pv_select(st: &mut State, idx: usize) {
    let rows = pv_rows(st);
    let Some(row) = rows.get(idx) else {
        return;
    };
    if matches!(row, PvRow::Header(_)) {
        match (idx + 1..rows.len()).find(|&i| !matches!(rows[i], PvRow::Header(_))) {
            Some(i) => st.plan_sel = i,
            None => return,
        }
    } else {
        st.plan_sel = idx;
    }
    // The clicked panel takes focus (Kyo 15:32) — navigation follows it.
    let pages = pv_row_pages(&pv_rows(st));
    st.pv_focus_side = pages.get(st.plan_sel).copied().unwrap_or(0) == 1;
    // Keep the row visible — in ITS panel's scroll state.
    let scroll = if pv_cur_page(st) == 1 {
        st.pv_side_scroll
    } else {
        st.plan_scroll
    };
    if st.plan_sel < scroll {
        if pv_cur_page(st) == 1 {
            st.pv_side_scroll = st.plan_sel;
        } else {
            st.plan_scroll = st.plan_sel;
        }
    }
}

/// Mouse: click a source/method CHECKBOX — select the row first, then
/// flip the checkbox (Kyo 15:13: "clicking on the [ ] or [x] should also
/// switch via mouse").
pub(crate) fn pv_click_toggle(st: &mut State, idx: usize) {
    pv_select(st, idx);
    pv_toggle(st);
}

/// Clamp the cursor into the current row list.
fn clamp_sel(st: &mut State) {
    let n = pv_row_count(st);
    if st.plan_sel >= n {
        st.plan_sel = n.saturating_sub(1);
    }
}

/// Cursor up — skips section headers; narrow mode stays on the page.
pub(crate) fn pv_up(st: &mut State) {
    let vis = pv_nav_indices(st);
    if vis.is_empty() {
        return;
    }
    let next = match vis.iter().position(|&i| i == st.plan_sel) {
        Some(p) if p > 0 => vis[p - 1],
        Some(_) => return, // already at the top of the panel/page
        // Cursor off the nav list (header / stale after a rebuild): land
        // on the nearest selectable row above.
        None => *vis.iter().rev().find(|&&i| i < st.plan_sel).unwrap_or(&vis[0]),
    };
    st.plan_sel = next;
    let side = pv_cur_page(st) == 1;
    let scroll = if side { st.pv_side_scroll } else { st.plan_scroll };
    if st.plan_sel < scroll {
        if side {
            st.pv_side_scroll = st.plan_sel;
        } else {
            st.plan_scroll = st.plan_sel;
        }
    }
}

/// Cursor down — skips section headers; narrow mode stays on the page.
pub(crate) fn pv_down(st: &mut State) {
    let vis = pv_nav_indices(st);
    if vis.is_empty() {
        return;
    }
    let n = vis.len();
    let next = match vis.iter().position(|&i| i == st.plan_sel) {
        Some(p) if p + 1 < n => vis[p + 1],
        Some(_) => return, // already at the bottom of the panel/page
        None => *vis.iter().find(|&&i| i > st.plan_sel).unwrap_or(&vis[n - 1]),
    };
    st.plan_sel = next;
    let inner_h = 30; // heuristic; render clamps (house idiom)
    let side = pv_cur_page(st) == 1;
    let scroll = if side { st.pv_side_scroll } else { st.plan_scroll };
    if st.plan_sel >= scroll + inner_h {
        if side {
            st.pv_side_scroll = st.plan_sel;
        } else {
            st.plan_scroll = st.plan_sel;
        }
    }
}

/// space/x: toggle the row under the cursor — a source row flips `active`,
/// a method row flips its method-list membership, a FIELD row opens its
/// inline edit (checkbox convenience: space acts like Enter there).
pub(crate) fn pv_toggle(st: &mut State) {
    if st.running {
        st.msg = "a run is going on — editing resumes after it".into();
        return;
    }
    let rows = pv_rows(st);
    let Some(row) = rows.get(st.plan_sel) else {
        st.msg = "nothing to toggle here — reload (r)".into();
        return;
    };
    match row {
        PvRow::Source { idx, .. } => toggle_active_source(st, *idx),
        PvRow::Method { idx, name, .. } => toggle_method_at(st, *idx, name),
        PvRow::Field { id } => pv_open_edit(st, PvTarget::Field(*id)),
        PvRow::SrcField { idx, id } => pv_open_edit(st, PvTarget::SrcField { idx: *idx, id: *id }),
        PvRow::Header(_) => st.msg = "section header — ↑↓ onto a field row first".into(),
    }
}

/// Enter: the row's primary action — fields/sources open their inline
/// edit, method checkboxes toggle.
pub(crate) fn pv_enter(st: &mut State) {
    let rows = pv_rows(st);
    let Some(row) = rows.get(st.plan_sel) else {
        st.msg = "nothing here — reload (r)".into();
        return;
    };
    match row {
        PvRow::Header(_) => st.msg = "section header — ↑↓ onto a row, Enter edits it".into(),
        PvRow::Field { id } => pv_open_edit(st, PvTarget::Field(*id)),
        PvRow::Source { idx, .. } => {
            let has_main = st
                .profile
                .as_ref()
                .and_then(|(_, p)| p.sources.get(*idx))
                .map(main_field)
                .unwrap_or(None);
            match has_main {
                Some(_) => pv_open_edit(st, PvTarget::SourceMain { idx: *idx }),
                None => st.msg = "this source kind has no main field to edit".into(),
            }
        }
        PvRow::SrcField { idx, id } => pv_open_edit(st, PvTarget::SrcField { idx: *idx, id: *id }),
        // Enter on a checkbox = toggle it (the click contract).
        PvRow::Method { idx, name, .. } => toggle_method_at(st, *idx, name),
    }
}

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
        KeyCode::Char('d') | KeyCode::Char('D') => {
            if !st.running {
                open_picker(st);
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

// ---- actions (buttons + menu wiring) ------------------------------------------

/// ESC / [Back (ESC)] (Kyo 15:32): leave the view for the greeting menu
/// — but not before the unsaved-changes guard has been answered. Clean
/// profile: straight back. Edits pending: the save/discard/cancel modal.
pub(crate) fn pv_back(st: &mut State) {
    // Inc ⑥: a running process guards the way back too — the Back
    // (ESC) button and the idle ESC both route through here. The abort
    // modal comes before the unsaved-changes guard (the run is the more
    // dangerous thing to lose).
    let restore = st.restore_running;
    if st.running || restore {
        crate::tui::dialogs::open_running_guard(st, restore);
        return;
    }
    if st.profile_dirty && st.profile_edited {
        pv_esc_guard(st, "menu");
        return;
    }
    crate::tui::menu::open(st);
}

/// The unsaved-changes guard (Kyo 15:32 + the concept's ESC semantics):
/// a modal asking save / discard / cancel before leaving. `then` says
/// where an answered guard goes — "menu" (ESC from the view) or "quit"
/// (the greeting menu's Quit entry). Fired from
/// [`crate::tui::dialogs::choice_activate_index`] (`save:<then>` /
/// `discard:<then>`).
pub(crate) fn pv_esc_guard(st: &mut State, then: &str) {
    use crate::tui::dialogs::{DialogChoice, DialogState};
    dialogs::open(
        st,
        DialogState {
            title: "Unsaved profile changes".into(),
            body: vec![
                "The profile has edits that are not written to disk.".into(),
                "Save them, discard them, or cancel and keep editing?".into(),
            ],
            choices: vec![
                DialogChoice {
                    label: "Save changes".into(),
                    cmd: format!("save:{then}"),
                },
                DialogChoice {
                    label: "Discard changes".into(),
                    cmd: format!("discard:{then}"),
                },
                DialogChoice {
                    label: "Cancel".into(),
                    cmd: "close".into(),
                },
            ],
            sel: 0,
        },
    );
}

/// ▶ Run (Run mode): arm the confirm on the backup log — the existing
/// y/n + sudo-elevation flow lives there; the view just hands over.
pub(crate) fn pv_run(st: &mut State) {
    if st.running {
        st.msg = "a run is already going — see the backup log".into();
        return;
    }
    if st.plan.is_none() {
        st.msg = "no plan loaded — fix the profile first (the error is shown above)".into();
        return;
    }
    st.pv_edit = None;
    st.confirm_start = true;
    st.tab_scope = TabScope::Backup;
    st.tab = 2; // the backup log: confirm prompt + run output live there
    st.msg = "START BACKUP? — y starts, n/Esc cancels".into();
}

/// [Remove] (Manage mode): the confirm dialog — the deletion itself is
/// [`pv_remove_yes`], fired by the dialog's choice.
pub(crate) fn pv_remove_confirm(st: &mut State) {
    if st.running {
        st.msg = "a run is going on — removal waits for it".into();
        return;
    }
    let Some((pp, _)) = st.profile.as_ref() else {
        st.msg = "no profile loaded".into();
        return;
    };
    if !pp.exists() {
        st.msg = format!(
            "{} is not on disk (a seed) — nothing to remove; n creates named profiles",
            pp.display()
        );
        return;
    }
    if st.profile_dirty && st.profile_edited {
        st.msg = "unsaved edits — save (s) or discard (r) before removing".into();
        return;
    }
    let path = pp.display().to_string();
    dialogs::open(
        st,
        DialogState::confirm(
            "Remove profile?",
            &[
                format!("Delete `{path}` from disk?"),
                "The profile file is removed — this cannot be undone from the TUI.".to_string(),
            ],
            &[("Remove profile", "pv:rm-yes"), ("Cancel", "close")],
        ),
    );
}

/// The dialog's "Remove profile" choice: delete the file, then switch to
/// the first survivor (or land in the empty state with the onboarding
/// hints). Called from `dialogs::choice_activate_index`.
pub(crate) fn pv_remove_yes(st: &mut State) {
    st.dialog = None;
    let Some((pp, _)) = st.profile.clone() else {
        return;
    };
    if st.profile_dirty && st.profile_edited {
        st.msg = "unsaved edits appeared — save (s) or discard (r) first".into();
        return;
    }
    let path = pp.display().to_string();
    if let Err(e) = std::fs::remove_file(&pp) {
        st.msg = format!("could not remove {path}: {e}");
        return;
    }
    // Switch to a survivor when one exists; otherwise the empty state.
    let survivor = profile::list_available()
        .into_iter()
        .find(|e| e.path != pp);
    match survivor {
        Some(e) => {
            st.active_ref = Some(e.path.to_string_lossy().into_owned());
            st.reload();
            st.msg = format!("removed {path} — switched to `{}`", e.name);
        }
        None => {
            st.active_ref = None;
            st.reload();
            st.msg = format!("removed {path} — no profiles left (o seeds, n creates)");
        }
    }
}

// ---- rendering -----------------------------------------------------------------

/// The view's button bar — real buttons for every key (the concept's core
/// directive), flex-wrapped below the panel. Run mode adds ▶ Run; Manage
/// mode adds Remove.
fn pv_buttons(st: &State) -> Vec<BtnSpec> {
    let running = st.running;
    let mut v = vec![
        // Kyo 15:32: the way back to the greeting menu is a real button
        // FIRST in the row (it mirrors ESC — same unsaved-changes guard).
        BtnSpec::new("pv:back", "Back (ESC)", None),
        BtnSpec::new("pv:edit", "Edit row", None),
        BtnSpec::new("pv:save", "Save", Some('s')),
        BtnSpec::new("pv:reload", "Reload", Some('r')),
        BtnSpec::new("pv:switch", "Switch", Some('p')),
        BtnSpec::new("pv:new", "New", Some('n')),
        BtnSpec::new("pv:dest", "Dest", Some('d')),
    ];
    match st.pv_mode {
        // Kyo 2026-12-21: the ▶ glyph (U+25B6) renders DOUBLE-width on his
        // terminal but `button_width` counts it as one char → the box came
        // out a column too narrow and the label pushed the right border
        // out. Decorative glyphs are banned anyway (three failed rounds);
        // plain "Run" + its `(b)` hint carries the action.
        PvMode::Run => v.push(BtnSpec::new("pv:run", "Run", Some('b'))),
        PvMode::Manage => v.push(BtnSpec::new("pv:remove", "Remove", None)),
    }
    if running {
        v = v.into_iter().map(|b| b.disabled()).collect();
    }
    v
}

/// The consolidated view: context header, the flat rows (section headers,
/// fields, source/method checkboxes), the inline prompt line, and the
/// button bar. `plan_sel` is the cursor; the view scrolls with it
/// ([`crate::tui::plantab::plan_view_offset`]).
pub(crate) fn render_plan_view(f: &mut Frame, st: &mut State, area: Rect) {
    // The responsive decision (side panel vs pages) reads the CURRENT
    // width — record it before anything else consults it (Kyo 15:13).
    st.pv_last_w = area.width;
    // Layout: [content (min)][inline prompt (1 row when open)][buttons].
    let mut btns = pv_buttons(st);
    if pv_narrow(st) {
        // Narrow terminals page the view — the switch joins the bar
        // (the `v` key mirrors it).
        let label = if st.pv_page == 0 { "Options" } else { "Plan" };
        btns.push(BtnSpec::new("pv:page", label, Some('v')));
    }
    let widths: Vec<u16> = btns.iter().map(|b| button_width(&b.text())).collect();
    let bar_rows = wrap_buttons(&widths, area.width).len().max(1);
    let bar_h = (bar_rows as u16) * 3 + bar_rows.saturating_sub(1) as u16;
    let prompt_h = if st.pv_edit.is_some() { 1 } else { 0 };
    let chunks = Layout::default()
        .direction(ratatui::layout::Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(prompt_h), Constraint::Length(bar_h)])
        .split(area);

    render_view_content(f, st, chunks[0]);

    // The inline prompt: one line — label + the hand-rolled editor spans
    // (inverted block cursor, windowed for long values).
    if let Some(pe) = st.pv_edit.as_ref() {
        let maxw = (chunks[1].width as usize)
            .saturating_sub(pe.label.chars().count() + 8)
            .clamp(8, 64);
        let mut spans = vec![Span::styled(
            format!(" {} › ", pe.label),
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )];
        spans.extend(pe.ed.spans(maxw));
        f.render_widget(Paragraph::new(Line::from(spans)), chunks[1]);
    }

    if bar_h > 0 {
        let pressed = st.hits.pressed.clone();
        let hover = st.hits.hover.clone();
        buttons::draw_button_bar(
            f,
            &mut st.hits,
            chunks[2],
            &btns,
            pressed.as_deref(),
            hover.as_deref(),
        );
    }
}

/// The content panel: no-profile guidance, or the rows — WIDE terminals
/// get the two-panel split (plan | options side panel), NARROW ones page
/// the view instead (Kyo 15:13: "destination, borg, engines … on a side
/// panel; if the terminal is small, a separate tab, responsive").
fn render_view_content(f: &mut Frame, st: &mut State, area: Rect) {
    // A seeded-but-unsaved onboarding profile must not look saved.
    let title = if st.seeded.is_some() {
        " plan + options — SEEDED, NOT SAVED — s writes it "
    } else {
        " plan + options "
    };
    if st.profile.is_none() {
        // Fresh machine / no profile: the onboarding guidance (moved from
        // the old plan tab — #05 put it here, the view keeps it).
        if st.plan_err.is_none() && st.profile_err.is_none() {
            let mut lines = Vec::new();
            lines.push(Line::styled(
                "   No profile loaded — this is where keel starts on a fresh machine.",
                Style::default().add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::from(Span::raw("")));
            lines.push(Line::styled(
                "   [o]  seed a starting profile from this host's detection",
                Style::default().fg(Color::Green),
            ));
            lines.push(Line::styled(
                "        (root fs + subvolumes, /boot, ESP, GPT — what `keel suggest` prints)",
                Style::default().fg(Color::DarkGray),
            ));
            lines.push(Line::styled(
                "   [1]  review what this system can back up (capabilities/doctor)",
                Style::default().fg(Color::Green),
            ));
            lines.push(Line::styled(
                "   [d]  seed, then pick the destination device",
                Style::default().fg(Color::Green),
            ));
            lines.push(Line::styled(
                "   [s]  saves — nothing is ever written without you pressing s",
                Style::default().fg(Color::DarkGray),
            ));
            f.render_widget(
                Paragraph::new(lines)
                    .block(Block::default().borders(Borders::ALL).title(title)),
                area,
            );
            return;
        }
        // A failed profile load lands here too — show ITS reason, and the
        // escape keys (Kyo's TUI trap, 2026-12-18).
        let msg = st
            .plan_err
            .clone()
            .or_else(|| st.profile_err.clone())
            .unwrap_or_else(|| "no profile".into());
        f.render_widget(
            Paragraph::new(format!(
                "   {msg}\n\n   \
                 Fix the profile file, then press [r] to reload.\n   \
                 Or get unstuck without touching the file:\n   \
                 [p] switch to another profile · [n] new profile · [o] seed from detection"
            ))
            .block(Block::default().borders(Borders::ALL).title(title)),
            area,
        );
        return;
    }

    let rows = pv_rows(st);
    if rows.is_empty() {
        return;
    }
    let pages = pv_row_pages(&rows);
    if pv_narrow(st) {
        // ---- narrow: one panel, two pages ----
        let idxs: Vec<usize> = (0..rows.len()).filter(|&i| pages[i] == st.pv_page).collect();
        let t = if st.pv_page == 0 {
            format!("{title}— plan page (v: options) ")
        } else {
            format!("{title}— options page (v: plan) ")
        };
        render_pv_panel(f, st, area, &rows, &idxs, &t, true, false, true);
    } else {
        // ---- wide: side panels (plan | options) ----
        let split = pages.iter().position(|&p| p == 1).unwrap_or(rows.len());
        let left: Vec<usize> = (0..split).collect();
        let right: Vec<usize> = (split..rows.len()).collect();
        let cols = Layout::default()
            .direction(ratatui::layout::Direction::Horizontal)
            .constraints([Constraint::Percentage(54), Constraint::Percentage(46)])
            .split(area);
        // The focused panel gets the bright border (Kyo 15:32 — Tab flips
        // the focus; the border is the "you are here" cue). Kyo 15:57: the
        // "(press tab)" hint rides on the INACTIVE box — it names the switch
        // Tab is about to perform.
        let lt = if st.pv_focus_side {
            format!("{title}(press tab) ")
        } else {
            title.to_string()
        };
        let rt = if st.pv_focus_side {
            " options ".to_string()
        } else {
            " options (press tab) ".to_string()
        };
        render_pv_panel(f, st, cols[0], &rows, &left, &lt, true, false, !st.pv_focus_side);
        if !right.is_empty() {
            render_pv_panel(f, st, cols[1], &rows, &right, &rt, false, true, st.pv_focus_side);
        }
    }
}

/// One bordered panel of the view. `idxs` = ABSOLUTE row indices (mouse
/// hits + the cursor compare against them); `with_context` adds the
/// profile/day-dir header, the exclude warnings and the mode hint;
/// `side` picks the scroll state (plan side → `plan_scroll`, options
/// side → `pv_side_scroll`).
///
/// Mouse hit rects are registered per DISPLAY row (wrapped lines count
/// their display rows — [`crate::tui::render::wrapped_rows`]) so a click
/// lands on the row the user actually sees.
fn render_pv_panel(
    f: &mut Frame,
    st: &mut State,
    area: Rect,
    rows: &[PvRow],
    idxs: &[usize],
    title: &str,
    with_context: bool,
    side: bool,
    focused: bool,
) {
    if area.width < 10 || area.height < 4 {
        return;
    }
    // Label column: the widest field label in THIS panel (stable columns).
    let label_w = idxs
        .iter()
        .filter_map(|&i| match &rows[i] {
            PvRow::Field { id } => FIELDS
                .iter()
                .find(|f| f.id == *id)
                .map(|f| f.label.chars().count()),
            _ => None,
        })
        .chain(idxs.iter().filter_map(|&i| match &rows[i] {
            PvRow::SrcField { id, .. } => Some(src_def(*id).label.chars().count()),
            _ => None,
        }))
        .max()
        .unwrap_or(10);
    // Method tag column (same idiom as the old plan tab).
    let tag_w = idxs
        .iter()
        .filter_map(|&i| match &rows[i] {
            PvRow::Method { name, .. } => {
                canonical_kind(name).map(|k| method_tag(k).chars().count())
            }
            _ => None,
        })
        .max()
        .unwrap_or(4);

    let mut lines: Vec<Line> = Vec::new();
    if with_context {
        // Context header (plan-derived; skipped when the plan is broken).
        if let Some(p) = st.plan.as_ref() {
            lines.push(Line::styled(
                format!("   profile   : {}", p.profile_path.display()),
                Style::default().fg(Color::DarkGray),
            ));
            lines.push(Line::styled(
                format!("   day dir   : {}", p.day_dir.display()),
                Style::default().fg(Color::Cyan),
            ));
            for it in p.items.iter() {
                for w in plan::exclude_warnings(&it.excludes, &it.methods) {
                    lines.push(Line::styled(
                        format!("   ⚠ {}: {}", it.name, w.replace('\n', " ")),
                        Style::default().fg(Color::Yellow),
                    ));
                }
            }
        } else if let Some(e) = st.plan_err.as_ref() {
            lines.push(Line::styled(
                format!("   ⚠ plan failed to build: {e} — fields stay editable, fix + [s] to save"),
                Style::default().fg(Color::Yellow),
            ));
        }
        lines.push(Line::from(Span::raw("")));
    }
    let header_len = lines.len();
    for &i in idxs {
        let sel = i == st.plan_sel;
        lines.push(pv_row_line(st, &rows[i], sel, label_w, tag_w));
    }
    if with_context {
        lines.push(Line::from(Span::raw("")));
        if let Some(p) = st.plan.as_ref() {
            if p.items.is_empty() && !p.skipped.is_empty() {
                lines.push(Line::styled(
                    "   ⚠ all sources are inactive — nothing will run until you activate one ([space]).",
                    Style::default().fg(Color::Yellow),
                ));
                lines.push(Line::from(Span::raw("")));
            }
        }
        match st.pv_mode {
            PvMode::Run => lines.push(Line::styled(
                "   ↑↓ rows · Enter edits · space toggles · Tab switches panels · [b / ▶ Run] starts the backup (confirm on the log)",
                Style::default().fg(Color::DarkGray),
            )),
            PvMode::Manage => lines.push(Line::styled(
                "   ↑↓ rows · Enter edits · space toggles · Tab switches panels · s saves · r reloads · ESC back to the menu",
                Style::default().fg(Color::DarkGray),
            )),
        }
    }

    // ---- geometry: wrapped display rows ----
    let inner_w = (area.width as usize).saturating_sub(2);
    let inner_h = (area.height as usize).saturating_sub(2);
    let heights: Vec<usize> = lines
        .iter()
        .map(|l| crate::tui::render::wrapped_rows(l, inner_w))
        .collect();
    let total: usize = heights.iter().sum();
    let scroll = if side { st.pv_side_scroll } else { st.plan_scroll };
    // The cursor's display-row position — only when it is in THIS panel
    // (otherwise keep the current scroll; never yank a panel the cursor
    // isn't in).
    let row_line = match idxs.iter().position(|&i| i == st.plan_sel) {
        Some(j) => heights[..header_len + j].iter().sum(),
        None => scroll,
    };
    let offset = crate::tui::plantab::plan_view_offset(scroll, row_line, total, inner_h);

    // ---- mouse hit rects (Kyo 15:13) ----
    let mut cum = 0usize;
    for li in 0..lines.len() {
        let is_row = li >= header_len && li < header_len + idxs.len();
        // Visibility is decided WITHOUT a sentinel: `u16::MAX + 2` overflows
        // (debug panic — Kyo's 15:22 crash: resize-narrow wraps lines, the
        // view scrolls, the first row above the viewport panicked here).
        let visible = if cum >= offset {
            let y = area.y + 1 + (cum - offset) as u16;
            y >= area.y + 1 && y.saturating_add(2) <= area.y.saturating_add(area.height)
        } else {
            false // scrolled above the viewport
        };
        if is_row && visible {
            let y = area.y + 1 + (cum - offset) as u16;
            let i = idxs[li - header_len];
            crate::tui::mouse::register(
                &mut st.hits,
                buttons::RowKind::PlanRow,
                i,
                Rect::new(area.x + 1, y, area.width - 2, 1),
            );
            // The checkbox sub-rect wins INSIDE its area (row_at scans in
            // reverse registration order): source rows carry the marker
            // (`▸  ` = 3 cols), method rows an 8-col indent.
            let box_off = match &rows[i] {
                PvRow::Source { .. } => 3u16,
                PvRow::Method { .. } => 8,
                _ => u16::MAX,
            };
            if box_off != u16::MAX {
                crate::tui::mouse::register(
                    &mut st.hits,
                    buttons::RowKind::PlanToggle,
                    i,
                    Rect::new(area.x + 1 + box_off, y, 5, 1),
                );
            }
        }
        cum += heights[li];
    }

    // The focused panel's border is bright; the other one recedes (the
    // Tab-focus cue — Kyo 15:32). Narrow mode has a single panel: bright.
    let border_st = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border_st)
                    .title(title),
            )
            .wrap(ratatui::widgets::Wrap { trim: false })
            .scroll((offset as u16, 0)),
        area,
    );
}

/// One row's display line (the old flat-list match, now panel-aware):
/// the cursor highlight is the BLUE row background (house idiom).
fn pv_row_line(
    st: &State,
    row: &PvRow,
    sel: bool,
    label_w: usize,
    tag_w: usize,
) -> Line<'static> {
    let prof = st.profile.as_ref().map(|(_, p)| p);
    match (row, prof) {
        // Kyo 15:57: the "(press tab)" hint MOVED — it now lives on the
        // INACTIVE panel's block title (see render_view_content), so the
        // headers stay clean shouts.
        (PvRow::Header(t), _) => Line::from(Span::styled(
            format!("  {} ", t.to_uppercase()),
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
        (PvRow::Field { id }, Some(prof)) => {
            let def = FIELDS.iter().find(|f| f.id == *id).expect("def");
            let value = if *id == FieldId::Candidates {
                cand_summary(&prof.destination.candidates)
            } else {
                field_value(*id, prof, st.pv_borg_stage.as_ref())
            };
            let (vcol, shown) = if value.is_empty() || value == "(none)" {
                (Color::DarkGray, "(unset)".to_string())
            } else {
                (Color::White, value.clone())
            };
            field_line(sel, def.label, label_w, &shown, vcol)
        }
        (PvRow::Source { idx, active }, Some(prof)) => {
            let label = prof
                .sources
                .get(*idx)
                .map(source_label)
                .unwrap_or_else(|| format!("source #{idx}"));
            let (box_st, text_st) = if !*active {
                (
                    Style::default().fg(Color::DarkGray),
                    Style::default().fg(Color::DarkGray),
                )
            } else {
                (
                    Style::default().fg(Color::Green),
                    Style::default().add_modifier(Modifier::BOLD),
                )
            };
            let spans = vec![
                marker_span(sel),
                Span::styled(if *active { "[x] " } else { "[ ] " }, box_st),
                Span::styled(label, text_st),
            ];
            let mut l = Line::from(spans);
            if sel {
                l = l.style(Style::default().bg(Color::Blue));
            }
            l
        }
        (PvRow::SrcField { idx, id }, Some(prof)) => {
            let def = src_def(*id);
            let value = prof
                .sources
                .get(*idx)
                .map(|s| src_field_value(*id, s))
                .unwrap_or_default();
            let (vcol, shown) = if value.is_empty() {
                (Color::DarkGray, "(unset)".to_string())
            } else {
                (Color::White, value)
            };
            // Nested look: 8-col indent (same as the method rows),
            // then the padded label column + value.
            let spans = vec![
                Span::raw("        "),
                Span::styled(
                    format!("{:<label_w$}  ", def.label),
                    Style::default().fg(Color::White),
                ),
                Span::styled(shown, Style::default().fg(vcol)),
            ];
            let mut l = Line::from(spans);
            if sel {
                l = l.style(Style::default().bg(Color::Blue));
            }
            l
        }
        (PvRow::Method { idx, name, checked }, Some(_)) => {
            let kind = canonical_kind(name);
            let tag = kind.map(method_tag).unwrap_or(name.as_str());
            // The artifact only exists once the method is effective —
            // looked up from the PLAN item (the profile has no methods).
            let artifact = if *checked {
                kind.and_then(|k| {
                    st.plan.as_ref().and_then(|pl| {
                        pl.items.iter().find(|it| it.idx == *idx).and_then(|it| {
                            it.methods.iter().find(|m| m.kind == k).map(|m| match m.kind {
                                MethodKind::Btrfs => {
                                    format!("{}/{}.zst", it.category, it.name)
                                }
                                MethodKind::Borg => format!("<repo>::{}", m.artifact),
                                MethodKind::Tar | MethodKind::Squashfs => {
                                    m.artifact.clone()
                                }
                                MethodKind::Plain => "capture dir".into(),
                            })
                        })
                    })
                })
            } else {
                None
            };
            let text_style = if sel {
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD)
            } else if *checked {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::DarkGray)
            };
            let mut spans = vec![
                Span::raw("        "),
                Span::styled(
                    if *checked { "[x] " } else { "[ ] " },
                    text_style,
                ),
                Span::styled(format!("{tag:<tag_w$}"), text_style),
            ];
            if let Some(a) = artifact {
                spans.push(Span::styled(format!("  {a}"), text_style));
            }
            let mut l = Line::from(spans);
            if sel {
                l = l.style(Style::default().bg(Color::Blue));
            }
            l
        }
        (_, None) => Line::from(Span::raw("   no profile loaded")),
    }
}

/// The cursor marker prefix (`▸  ` selected / `   ` plain) — equal-width,
/// the house idiom.
fn marker_span(sel: bool) -> Span<'static> {
    Span::styled(
        if sel { "▸  " } else { "   " },
        Style::default().fg(if sel { Color::Yellow } else { Color::DarkGray }),
    )
}

/// A field row: marker + padded label + value. The selection highlight is
/// a BLUE background over the whole line (the house row-highlight).
fn field_line(sel: bool, label: &str, label_w: usize, value: &str, vcol: Color) -> Line<'static> {
    let spans = vec![
        marker_span(sel),
        Span::styled(
            format!("{label:<label_w$}  "),
            Style::default().fg(Color::White),
        ),
        Span::styled(value.to_string(), Style::default().fg(vcol)),
    ];
    let mut l = Line::from(spans);
    if sel {
        l = l.style(Style::default().bg(Color::Blue));
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::State;

    /// Unique temp dir per test (tag + process id — tests share a process).
    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("keel-tui-planview-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A container-safe fixture: creds source (plain default — no engine
    /// binary needed) + a tree on an EXISTING path (build_plan fails on
    /// missing paths — /srv does not exist in the test container; /etc
    /// always does). Returns the profile path.
    fn fixture(dir: &std::path::Path) -> std::path::PathBuf {
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"
name: pvtest
destination:
  candidates:
    - kind: uuid
      uuid: DEST-UUID
  mount_point: /mnt/backup
sources:
  - kind: creds
    name: creds
  - path: /etc
    name: srv
    category: extra
"#,
        )
        .unwrap();
        pp
    }

    /// Row index matching a predicate.
    fn row_idx(st: &State, pred: impl Fn(&PvRow) -> bool) -> Option<usize> {
        pv_rows(st).iter().position(|r| pred(r))
    }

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

    #[test]
    fn cands_csv_parses_and_refuses_bad_items() {
        let dir = tmp_dir("cands");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.menu = None;
        st.plan_sel =
            row_idx(&st, |r| matches!(r, PvRow::Field { id: FieldId::Candidates })).unwrap();
        pv_enter(&mut st);
        // The prefill converts the display summary into the CSV form.
        assert!(
            st.pv_edit.as_ref().unwrap().ed.text().contains("uuid:DEST-UUID"),
            "got: {}",
            st.pv_edit.as_ref().unwrap().ed.text()
        );
        // A bad kind refuses — the prompt stays open.
        st.pv_edit.as_mut().unwrap().ed = LineEditor::seeded("ftp://nope");
        pv_apply_edit(&mut st);
        assert!(st.pv_edit.is_some(), "a malformed item keeps the prompt open");
        assert!(st.msg.contains("unknown kind"), "got: {}", st.msg);
        // Valid CSV applies.
        st.pv_edit.as_mut().unwrap().ed =
            LineEditor::seeded("uuid:AB12, path:/mnt/x, label:BACKUP");
        pv_apply_edit(&mut st);
        assert!(st.pv_edit.is_none());
        let c = &st.profile.as_ref().unwrap().1.destination.candidates;
        assert_eq!(c.len(), 3);
        assert_eq!(crate::tui::cands::cand_label(&c[0]), "uuid:AB12");
        assert_eq!(crate::tui::cands::cand_label(&c[1]), "path:/mnt/x");
        assert_eq!(crate::tui::cands::cand_label(&c[2]), "label:BACKUP");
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

    // ---- rendering / buttons -------------------------------------------------

    /// Render the view into a TestBackend and return the buffer's text.
    fn render_text(st: &mut State, w: u16, h: u16) -> String {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        st.menu = None; // the menu covers everything by design
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render_plan_view(f, st, f.area())).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn run_mode_shows_the_run_button_manage_does_not() {
        let dir = tmp_dir("btns");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.pv_mode = PvMode::Run;
        let all = render_text(&mut st, 100, 30);
        assert!(all.contains("Run (b)"), "Run mode shows the Run button, got:\n{all}");
        assert!(!all.contains("Remove"), "Run mode has no Remove button");
        // The button registered as a hit (clickable).
        assert!(
            st.hits.btns.iter().any(|b| b.cmd == "pv:run"),
            "pv:run must be registered"
        );
        let mut st2 = State::new(Some(pp.display().to_string()));
        st2.pv_mode = PvMode::Manage;
        let all2 = render_text(&mut st2, 100, 30);
        assert!(all2.contains("Remove"), "Manage mode shows Remove");
        assert!(!all2.contains("Run (b)"), "Manage mode has no Run button");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inline_prompt_renders_the_editor_line() {
        let dir = tmp_dir("prompt");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.plan_sel = row_idx(&st, |r| matches!(r, PvRow::Field { id: FieldId::Name })).unwrap();
        pv_enter(&mut st);
        let all = render_text(&mut st, 100, 30);
        assert!(all.contains("name ›"), "the prompt label renders, got:\n{all}");
        assert!(all.contains("pvtest"), "the prefilled value renders");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- the responsive layout + mouse wiring (Kyo 15:13) ------------------

    /// Wide terminals: TWO panels — left carries the plan sections,
    /// right the options — and every visible row registers a clickable
    /// hit (click-to-select), source/method rows a checkbox sub-hit.
    #[test]
    fn wide_view_renders_side_panels_and_registers_row_hits() {
        let dir = tmp_dir("wide");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        let all = render_text(&mut st, 120, 40);
        // Both panels render: plan sections on the left, options right.
        assert!(all.contains("SOURCES"), "left panel: got:\n{all}");
        assert!(all.contains("DESTINATION"), "right panel: got:\n{all}");
        // Row hits registered (click-to-select) + toggle sub-hits.
        let row_hits: Vec<_> = st
            .hits
            .rows
            .iter()
            .filter(|r| r.kind == crate::tui::buttons::RowKind::PlanRow)
            .collect();
        assert!(row_hits.len() >= 10, "every row must be clickable, got {}", row_hits.len());
        let toggles: Vec<_> = st
            .hits
            .rows
            .iter()
            .filter(|r| r.kind == crate::tui::buttons::RowKind::PlanToggle)
            .collect();
        assert!(
            toggles.iter().any(|t| matches!(
                pv_rows(&st)[t.idx],
                PvRow::Source { .. }
            )),
            "a source row must carry a checkbox hit"
        );
        assert!(
            toggles.iter().any(|t| matches!(
                pv_rows(&st)[t.idx],
                PvRow::Method { .. }
            )),
            "a method row must carry a checkbox hit"
        );
        // The checkbox sub-rect sits at the glyph column: source rows
        // after the 3-col marker, method rows after the 8-col indent.
        let src = row_hits
            .iter()
            .find(|r| matches!(pv_rows(&st)[r.idx], PvRow::Source { .. }))
            .unwrap();
        let src_toggle = toggles
            .iter()
            .find(|t| t.idx == src.idx)
            .unwrap();
        assert_eq!(src_toggle.rect.x, src.rect.x + 3, "source checkbox at marker+3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Narrow terminals: ONE panel showing the current page — the other
    /// page's rows are NOT rendered/hittable — and the page button joins
    /// the bar; `v` flips pages and moves the cursor.
    #[test]
    fn narrow_view_pages_the_options_and_the_button_switches() {
        let dir = tmp_dir("narrow");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.pv_last_w = 80;
        let all = render_text(&mut st, 80, 40);
        assert!(all.contains("SOURCES"), "plan page first: got:\n{all}");
        assert!(
            !all.contains("DESTINATION"),
            "the options page must not render while on the plan page"
        );
        assert!(
            st.hits
                .btns
                .iter()
                .any(|b| b.cmd == "pv:page" && b.rect.width > 0),
            "the page switch must be a button"
        );
        // `v` flips to the options page; the cursor lands on its first row.
        assert!(pv_key(&mut st, KeyCode::Char('v')));
        assert_eq!(st.pv_page, 1);
        let rows = pv_rows(&st);
        assert!(
            matches!(rows[st.plan_sel], PvRow::Field { id: FieldId::MountPoint, .. }),
            "the cursor must land on the first options row, got {:?}",
            rows[st.plan_sel]
        );
        let all2 = render_text(&mut st, 80, 40);
        assert!(all2.contains("DESTINATION"), "options page renders: got:\n{all2}");
        assert!(
            !all2.contains("SOURCES"),
            "the plan page must not render while on the options page"
        );
        // Navigation stays ON the page: from the top, up STAYS PUT (it
        // must not jump into the plan page's rows).
        let first = st.plan_sel;
        pv_up(&mut st);
        assert_eq!(st.plan_sel, first, "up at the page top stays put");
        pv_down(&mut st);
        pv_up(&mut st);
        assert_eq!(st.plan_sel, first, "down+up returns to the page's first row");
        // …and back flips to the plan page.
        pv_key(&mut st, KeyCode::Char('v'));
        assert_eq!(st.pv_page, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wide terminals ignore the page state (everything is visible) —
    /// the switch says so instead of silently doing nothing.
    #[test]
    fn page_switch_is_inert_when_wide() {
        let dir = tmp_dir("pageinert");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.pv_last_w = 120;
        pv_toggle_page(&mut st);
        assert_eq!(st.pv_page, 0, "the page must not flip while wide");
        assert!(st.msg.contains("wide"), "got: {}", st.msg);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (Kyo 15:22 crash — resize-narrow + wheel): content
    /// taller than the viewport scrolls; the rows ABOVE the viewport used
    /// to panic the draw (`u16::MAX + 2` overflow in the visibility test).
    /// Cursor on the LAST row (both panels scroll) must render clean, and
    /// only VISIBLE rows may register hits.
    #[test]
    fn scrolled_view_with_rows_above_the_viewport_does_not_panic() {
        let dir = tmp_dir("overflow");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        // 20 rows: the fixture's content (≈28 display rows at 120 cols)
        // does NOT fit — the view must scroll once the cursor is at the
        // bottom, putting rows above the viewport.
        st.plan_sel = pv_row_count(&st) - 1;
        let all = render_text(&mut st, 120, 20);
        // No panic = the regression is fixed; hits exist for the visible
        // rows only — every rect inside the screen, the cursor's row
        // included (it is at the bottom of the scrolled view).
        assert!(
            !st.hits.rows.is_empty(),
            "visible rows must stay clickable, got:\n{all}"
        );
        for r in &st.hits.rows {
            assert!(
                r.rect.y < 20 && r.rect.x + r.rect.width <= 120,
                "hit rect off-screen: {:?}",
                r.rect
            );
        }
        assert!(
            st.hits.rows.iter().any(|r| r.idx == st.plan_sel),
            "the cursor's row (bottom of the scrolled view) must be hittable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Click-to-select moves the cursor (a header click lands on the next
    /// selectable row); a checkbox click selects AND toggles.
    #[test]
    fn click_selects_and_checkbox_clicks_toggle() {
        let dir = tmp_dir("click");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        // A source row click: cursor moves there.
        let src = row_idx(&st, |r| matches!(r, PvRow::Source { idx: 1, .. })).unwrap();
        pv_select(&mut st, src);
        assert_eq!(st.plan_sel, src);
        // A header click skips to the next selectable row.
        pv_select(&mut st, 0); // the "profile" header
        assert!(
            !matches!(pv_rows(&st)[st.plan_sel], PvRow::Header(_)),
            "a header click must not park the cursor on the header"
        );
        // A checkbox click on source #1 toggles it (select first, then flip).
        pv_click_toggle(&mut st, src);
        assert_eq!(st.plan_sel, src);
        assert!(
            !st.profile.as_ref().unwrap().1.sources[1].active(),
            "the checkbox click must have toggled the source off"
        );
        // …and back on.
        pv_click_toggle(&mut st, src);
        assert!(st.profile.as_ref().unwrap().1.sources[1].active());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- the toggle engine, through the view's row model (moved from
    // plantab's tests when the row model moved; the mutation logic itself
    // stays in plantab::toggle_active_source / toggle_method_at) ----

    /// Row index of method `name` under source `idx`.
    fn method_row(st: &State, idx: usize, name: &str) -> Option<usize> {
        pv_rows(st).iter().position(|r| {
            matches!(r, PvRow::Method { idx: i, name: n, .. } if *i == idx && n == name)
        })
    }

    /// Method checkboxes on a creds source — the container-safe happy path:
    /// `plain` needs no engine binary, `tar` finds tar+zstd, `borg`
    /// materialises its default block (dca19fa:2).
    #[test]
    fn method_toggle_materialises_borg_block_and_plan_stays_consistent() {
        let dir = tmp_dir("creds");
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"
name: planview
destination:
  candidates:
    - kind: uuid
      uuid: DEST-UUID
  mount_point: /mnt/backup
sources:
  - kind: creds
    name: creds
"#,
        )
        .unwrap();
        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        let plan = st.plan.as_ref().unwrap();
        assert_eq!(plan.items.len(), 1);
        // Default = plain, resolved off the plan item; kind sources get the
        // `plain` row (trees never do).
        assert_eq!(kind_canonical_name(plan.items[0].methods[0].kind), "plain");
        assert!(method_row(&st, 0, "plain").is_some(), "kind sources offer plain");
        // Nothing stored yet — the first toggle materializes the list.
        assert!(methods_of(&st.profile.as_ref().unwrap().1.sources[0]).is_none());

        // Check `tar`: materializes [plain, tar]; the plan carries both.
        st.plan_sel = method_row(&st, 0, "tar").unwrap();
        pv_toggle(&mut st);
        assert!(st.plan_err.is_none(), "rebuild must succeed: {:?}", st.plan_err);
        assert_eq!(
            methods_of(&st.profile.as_ref().unwrap().1.sources[0]),
            Some(&vec!["plain".to_string(), "tar".to_string()]),
        );
        assert_eq!(st.plan.as_ref().unwrap().items[0].methods.len(), 2);
        assert!(st.profile_dirty, "toggle must mark dirty");
        assert!(st.touched.contains("sources"), "toggle must mark sources");

        // Uncheck `plain` → [tar] only.
        st.plan_sel = method_row(&st, 0, "plain").unwrap();
        pv_toggle(&mut st);
        assert_eq!(
            methods_of(&st.profile.as_ref().unwrap().1.sources[0]),
            Some(&vec!["tar".to_string()]),
        );

        // Unchecking the LAST method is refused — the list stays, no
        // rebuild is attempted.
        st.plan_sel = method_row(&st, 0, "tar").unwrap();
        pv_toggle(&mut st);
        assert_eq!(
            methods_of(&st.profile.as_ref().unwrap().1.sources[0]),
            Some(&vec!["tar".to_string()]),
            "the last method must not be uncheckable",
        );
        assert!(st.msg.contains("at least one method"), "got: {}", st.msg);
        assert!(st.plan_err.is_none(), "a refusal must not fail the plan");

        // Check `borg`: no [methods.borg] block → dca19fa:2 materialises a
        // default block so the toggle ENABLES borg instead of dead-ending
        // on the config error. The rebuild succeeds WHETHER OR NOT the
        // `borg` binary is present — the binary check moved to run time.
        st.plan_sel = method_row(&st, 0, "borg").unwrap();
        pv_toggle(&mut st);
        assert!(
            st.plan_err.is_none(),
            "a missing borg binary must not fail the rebuild, got: {:?}",
            st.plan_err,
        );
        assert_eq!(
            methods_of(&st.profile.as_ref().unwrap().1.sources[0]),
            Some(&vec!["tar".to_string(), "borg".to_string()]),
        );
        assert!(
            st.profile.as_ref().unwrap().1.methods.borg.is_some(),
            "the default borg block must be materialised",
        );
        let expected_methods: Vec<String> = vec!["tar".to_string(), "borg".to_string()];
        assert_eq!(
            st.plan.as_ref().unwrap().items[0].methods.len(),
            expected_methods.len(),
            "the plan stays consistent with the method list",
        );

        // `s` persists the materialized list (r would discard it).
        crate::tui::profile_save::save_profile(&mut st);
        let text = std::fs::read_to_string(&pp).unwrap();
        let on_disk: crate::profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            methods_of(&on_disk.sources[0]),
            Some(&expected_methods),
            "save must persist the methods list, got:\n{text}",
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The moved #7a checkbox test, flat-row aware: source rows toggle
    /// `active`, and INACTIVE sources lose their method rows (skipped
    /// entries are display-only). The trees plan with the default `tar`
    /// (tar+zstd exist in the test environment); the exact method-row
    /// count depends on the filesystem (btrfs adds a row), so the shape is
    /// asserted, not the number.
    #[test]
    fn toggle_active_source_flips_flag_and_rebuilds_plan() {
        let dir = tmp_dir("srcsel");
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"
name: srcsel
destination:
  candidates:
    - kind: uuid
      uuid: DEST-UUID
  mount_point: /mnt/backup
sources:
  - path: /
    name: root
  - path: /etc
    name: etc
"#,
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.plan.as_ref().unwrap().items.len(), 2, "both sources planned");
        // Flat rows: header + source rows + their applicable method rows.
        // Trees never offer `plain`; every tree gets at least borg/tar/
        // squashfs.
        let n0 = pv_row_count(&st);
        assert!(n0 >= 10, "1 header + 2 sources × (source + ≥3 methods) + headers, got {n0}");
        let src0 = row_idx(&st, |r| matches!(r, PvRow::Source { idx: 0, .. }));
        let src1 = row_idx(&st, |r| matches!(r, PvRow::Source { idx: 1, .. }));
        assert!(src0.is_some() && src1.is_some());
        assert!(method_row(&st, 0, "tar").is_some(), "default tar row exists");
        assert!(method_row(&st, 0, "plain").is_none(), "trees never offer plain");
        assert!(method_row(&st, 1, "borg").is_some());

        // Toggle the second source (etc) off — through the view's key path.
        st.plan_sel = src1.unwrap();
        pv_toggle(&mut st);

        // The source STAYS in the profile — only the flag flips.
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(prof.sources.len(), 2, "toggle must NOT remove the source");
        assert!(prof.sources[0].active(), "first source stays active");
        assert!(!prof.sources[1].active(), "second source must flip to inactive");

        // The plan moves it to `skipped`; its method rows are GONE.
        let plan = st.plan.as_ref().unwrap();
        assert_eq!(plan.items.len(), 1, "plan must rebuild to one active item");
        assert_eq!(plan.skipped.len(), 1, "inactive source lands in skipped");
        assert_eq!(plan.skipped[0].idx, 1, "skipped carries the source idx");
        assert!(
            method_row(&st, 1, "tar").is_none(),
            "inactive sources carry no method rows"
        );
        assert!(pv_row_count(&st) < n0, "the method rows shrank with the source");
        assert!(st.profile_dirty, "toggle must mark dirty");
        assert!(st.touched.contains("sources"), "toggle must mark sources");
        assert!(st.msg.contains("deactivated"), "msg must confirm, got: {}", st.msg);

        // Nothing on disk yet — the flag is in-memory until `s`.
        let text = std::fs::read_to_string(&pp).unwrap();
        assert!(!text.contains("active"), "toggle must NOT touch disk before s, got:\n{text}");

        // `s` persists the flag.
        crate::tui::profile_save::save_profile(&mut st);
        let on_disk: crate::profile::Profile =
            serde_yaml::from_str(&std::fs::read_to_string(&pp).unwrap()).unwrap();
        assert_eq!(on_disk.sources.len(), 2, "save keeps both sources");
        assert!(on_disk.sources[0].active());
        assert!(!on_disk.sources[1].active(), "save must persist active: false");
        assert!(!st.profile_dirty, "save clears dirty");

        // Toggle again → back into the plan, with its method rows.
        st.plan_sel = row_idx(&st, |r| matches!(r, PvRow::Source { idx: 1, .. })).unwrap();
        pv_toggle(&mut st);
        let plan = st.plan.as_ref().unwrap();
        assert_eq!(plan.items.len(), 2, "re-activation returns it to items");
        assert!(plan.skipped.is_empty(), "nothing skipped after re-activation");
        assert!(st.profile.as_ref().unwrap().1.sources[1].active());
        assert!(
            method_row(&st, 1, "tar").is_some(),
            "re-activation restores the method rows"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- Kyo 15:32: Tab panel focus, ESC guard, run key, Back button ----

    /// Wide terminals: Tab flips the panel focus — the cursor lands on the
    /// new panel's first selectable row, ↑↓ navigate WITHIN the focused
    /// panel (up at its top stays put), Tab again returns.
    #[test]
    fn tab_flips_panel_focus_and_navigation_stays_in_the_panel() {
        let dir = tmp_dir("tabfocus");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.menu = None;
        st.pv_last_w = 120; // wide — side panels
        assert!(!st.pv_focus_side, "the plan panel starts focused");
        let mount = |st: &State| {
            row_idx(st, |r| matches!(r, PvRow::Field { id: FieldId::MountPoint })).unwrap()
        };
        let name = |st: &State| {
            row_idx(st, |r| matches!(r, PvRow::Field { id: FieldId::Name })).unwrap()
        };
        // Tab → options panel: focus flips, cursor lands on its first row.
        assert!(pv_key(&mut st, KeyCode::Tab), "Tab is consumed on this screen");
        assert!(st.pv_focus_side);
        assert_eq!(st.plan_sel, mount(&st), "the cursor lands on the first options row");
        // Up at the panel top STAYS PUT (no jump into the plan panel).
        pv_up(&mut st);
        assert_eq!(st.plan_sel, mount(&st));
        // Down moves within the options panel.
        pv_down(&mut st);
        assert!(
            matches!(pv_rows(&st)[st.plan_sel], PvRow::Field { id: FieldId::BackupsDir }),
            "got {:?}",
            pv_rows(&st)[st.plan_sel]
        );
        // Tab again → back to the plan panel, cursor on its first row.
        pv_key(&mut st, KeyCode::Tab);
        assert!(!st.pv_focus_side);
        assert_eq!(st.plan_sel, name(&st));
        // Narrow terminals: Tab pages, exactly like `v`.
        st.pv_last_w = 80;
        st.pv_page = 0;
        pv_key(&mut st, KeyCode::Tab);
        assert_eq!(st.pv_page, 1, "narrow Tab flips the page");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The "(press tab)" hint sits on the INACTIVE panel's title (Kyo
    /// 15:57 — replaces the old per-header hints; the active box must NOT
    /// advertise the switch away from itself).
    #[test]
    fn press_tab_hint_sits_on_inactive_panel() {
        let dir = tmp_dir("presstab");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.pv_last_w = 120; // wide → two side panels
        // Left focused → hint on the right (options) box only.
        st.pv_focus_side = false;
        let all = render_text(&mut st, 120, 40);
        assert!(
            !all.contains("plan + options (press tab)"),
            "active box must not carry the hint, got:\n{all}"
        );
        assert_eq!(
            all.matches("options (press tab)").count(),
            1,
            "exactly the inactive box advertises Tab, got:\n{all}"
        );
        // Right focused → hint flips to the left (plan) box.
        st.pv_focus_side = true;
        let all = render_text(&mut st, 120, 40);
        assert!(
            all.contains("plan + options (press tab)"),
            "inactive box must carry the hint, got:\n{all}"
        );
        assert_eq!(
            all.matches("options (press tab)").count(),
            1,
            "the hint moved to the plan box, got:\n{all}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ESC / Back: a CLEAN profile goes straight to the greeting menu; a
    /// dirty+edited one raises the save/discard/cancel modal instead
    /// (Kyo 15:32 — the guard must never be skippable).
    #[test]
    fn esc_back_guard_opens_when_dirty_and_menu_when_clean() {
        let dir = tmp_dir("escguard");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.menu = None;
        // Clean: straight back.
        pv_back(&mut st);
        assert!(st.menu.is_some(), "a clean profile goes straight to the menu");
        assert!(st.dialog.is_none());
        // Dirty + edited: the modal holds the screen.
        st.menu = None;
        st.profile_dirty = true;
        st.profile_edited = true;
        pv_back(&mut st);
        assert!(st.menu.is_none(), "the guard must hold the screen");
        let d = st.dialog.as_ref().expect("the guard dialog opens");
        let cmds: Vec<&str> = d.choices.iter().map(|c| c.cmd.as_str()).collect();
        assert_eq!(cmds, vec!["save:menu", "discard:menu", "close"]);
        assert_eq!(d.sel, 0, "Save is the default choice");
        // Seeding alone (dirty but NOT edited) must not nag — the quit
        // guard's philosophy applies here too.
        st.dialog = None;
        st.menu = None;
        st.profile_edited = false;
        pv_back(&mut st);
        assert!(st.menu.is_some(), "seed-only stays quiet");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Run mode: the Run button carries its key hint, and `b` arms the
    /// confirm. Manage mode declines the key (no Run there).
    #[test]
    fn run_button_carries_the_b_key_and_the_key_arms_the_confirm() {
        let dir = tmp_dir("runkey");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.menu = None;
        st.pv_mode = PvMode::Run;
        let all = render_text(&mut st, 120, 40);
        assert!(
            all.contains("Run (b)"),
            "the Run button must show its key hint, got:\n{all}"
        );
        assert!(pv_key(&mut st, KeyCode::Char('b')));
        assert!(st.confirm_start, "b arms the confirm");
        let _ = std::fs::remove_dir_all(&dir);
        // Manage mode: `b` falls through untouched.
        let mut st2 = State::new(Some(pp.display().to_string()));
        st2.menu = None;
        st2.pv_mode = PvMode::Manage;
        assert!(!pv_key(&mut st2, KeyCode::Char('b')));
        assert!(!st2.confirm_start);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// [Back (ESC)] is the FIRST button in the row, registered as a hit,
    /// and fires the same path the ESC key takes (Kyo 15:32).
    #[test]
    fn back_button_is_first_in_the_row_and_wired() {
        let dir = tmp_dir("backbtn");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        let all = render_text(&mut st, 120, 40);
        assert!(all.contains("Back (ESC)"), "got:\n{all}");
        assert!(
            st.hits.btns.iter().any(|b| b.cmd == "pv:back"),
            "pv:back must be registered"
        );
        // First in the row = topmost-then-leftmost hit.
        let first = st
            .hits
            .btns
            .iter()
            .min_by_key(|b| (b.rect.y, b.rect.x))
            .unwrap();
        assert_eq!(first.cmd, "pv:back", "Back must be the first button");
        // Firing it = the ESC path (clean profile → menu).
        st.menu = None;
        crate::tui::mouse::fire_command(&mut st, "pv:back");
        assert!(st.menu.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Inc ⑥: while a run is active, Back (ESC) raises the abort modal
    /// instead of going back — the run is the more dangerous thing to
    /// lose, so the guard comes before the unsaved-changes one.
    #[test]
    fn back_during_a_run_raises_the_abort_modal() {
        let dir = tmp_dir("backrun");
        let pp = fixture(&dir);
        let mut st = State::new(Some(pp.display().to_string()));
        st.menu = None; // the greeting menu opens at startup — close it first
        st.running = true;
        crate::tui::mouse::fire_command(&mut st, "pv:back");
        assert!(st.menu.is_none(), "no way back while the run is live");
        let d = st.dialog.as_ref().expect("abort modal");
        assert_eq!(d.title, "Backup running");
        assert_eq!(d.choices[0].cmd, "run:abort");

        // The restore variant names the restore child.
        let mut st2 = State::new(Some(pp.display().to_string()));
        st2.restore_running = true;
        crate::tui::planview::pv_back(&mut st2);
        assert_eq!(st2.dialog.as_ref().unwrap().title, "Restore running");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
