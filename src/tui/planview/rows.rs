//! The row model + responsive navigation of the consolidated plan view
//! (split pass 2026-12-21 — extracted from the old monolithic planview.rs;
//! behavior unchanged).
//!
//! Rows rebuild from the PROFILE on every render/keypress: section headers,
//! static fields, sources, per-source fields, method checkboxes. Navigation
//! (up/down/page/toggle/enter) works on that flat list; the responsive
//! split (side panel vs pages — Kyo 15:13) lives here too.

use crate::profile;
use crate::tui::fields::FieldId;
use crate::tui::plantab::{
    canonical_write_name, kind_canonical_name, toggle_active_source,
    toggle_method_at,
};
use crate::tui::srcfields::{methods_of, src_fields, SrcFieldId};
use crate::tui::srcpickers::method_options;
use crate::tui::state::State;
use super::*;

/// The kind's MAIN field — the one the source row's Enter edits (the value
/// `source_label` shows). None for kinds without a single main value
/// (systemd_state, efi — their source rows have nothing to edit inline).
pub(crate) fn main_field(spec: &profile::SourceSpec) -> Option<SrcFieldId> {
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
pub(crate) fn pv_row_pages(rows: &[PvRow]) -> Vec<u8> {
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
pub(crate) fn clamp_sel(st: &mut State) {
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
        PvRow::Header(_) => st.msg = "section header — up/down onto a field row first".into(),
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
        PvRow::Header(_) => st.msg = "section header — up/down onto a row, Enter edits it".into(),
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
