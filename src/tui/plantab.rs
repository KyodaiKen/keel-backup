//! The plan tab (Kyo 2026-12-14 checkbox rework): the flat row model, the
//! space/x toggles, and the renderer.
//!
//! Rows are rebuilt from profile + plan on every render/keypress —
//! `plan_sel` is an index into that flat list, never a stored position.
//! A SOURCE row's checkbox flips the source's `active` flag (inactive
//! sources stay in the profile, land in `plan.skipped` — display-only —
//! and lose their method rows). A METHOD row's checkbox rewrites the
//! source's `methods:` list: the first toggle materializes it (unset =
//! kind default), unchecking the last method is refused (an empty list
//! would back the source up with nothing), and a failed rebuild (e.g.
//! `borg` without a `[methods.borg]` block) restores the previous list.
//! Everything is in-memory: `s` saves, `r` reloads discards.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;
use crate::plan::{self, MethodKind};
use crate::profile;
use crate::tui::srcfields::{methods_of, set_methods};
use crate::tui::srcpickers::method_options;
use crate::tui::state::State;

/// One visible line of the plan tab; `plan_sel` indexes this flat list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PlanRow {
    /// A source: the checkbox flips its `active` flag.
    Source { idx: usize, active: bool },
    /// A method under an ACTIVE source: the checkbox flips its membership
    /// in the source's `methods:` list. Inactive (skipped) sources carry no
    /// methods in the plan — display-only — so they get no method rows.
    Method { idx: usize, name: String, checked: bool },
}

/// Canonical method name (what the pickers write) for a stored name that
/// may be an alias (`btrfs-send`, `tar-zstd`, `squash`). None = unknown.
fn canonical_write_name(n: &str) -> Option<&'static str> {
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
fn kind_canonical_name(k: MethodKind) -> &'static str {
    match k {
        MethodKind::Btrfs => "btrfs",
        MethodKind::Borg => "borg",
        MethodKind::Tar => "tar",
        MethodKind::Squashfs => "squashfs",
        MethodKind::Plain => "plain",
    }
}

/// The kind a (canonical or aliased) method name resolves to.
fn canonical_kind(name: &str) -> Option<MethodKind> {
    match canonical_write_name(name)? {
        "btrfs" => Some(MethodKind::Btrfs),
        "borg" => Some(MethodKind::Borg),
        "tar" => Some(MethodKind::Tar),
        "squashfs" => Some(MethodKind::Squashfs),
        _ => Some(MethodKind::Plain),
    }
}

/// Short method label for the plan tab's method column.
fn method_tag(k: MethodKind) -> &'static str {
    match k {
        MethodKind::Btrfs => "btrfs-send",
        MethodKind::Tar => "tar+zstd",
        MethodKind::Borg => "borg",
        MethodKind::Squashfs => "squashfs",
        MethodKind::Plain => "plain",
    }
}

/// The flat row list the plan tab renders and `plan_sel` indexes. Sources
/// in profile order; method rows only under ACTIVE sources — the picker's
/// applicable set (one source of truth for "what could work here"), with
/// the checked state = stored list, else the kind default the plan
/// resolved.
pub(crate) fn plan_rows(st: &State) -> Vec<PlanRow> {
    let Some((_, prof)) = st.profile.as_ref() else {
        return Vec::new();
    };
    let Some(plan) = st.plan.as_ref() else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for (idx, spec) in prof.sources.iter().enumerate() {
        let active = spec.active();
        rows.push(PlanRow::Source { idx, active });
        if !active {
            continue;
        }
        let fs_btrfs = match spec {
            profile::SourceSpec::Tree { path, .. } => {
                crate::detect::fs_type(path).as_deref() == Some("btrfs")
            }
            _ => false,
        };
        // `method_options` checks the STORED list internally; we need the
        // EFFECTIVE view (stored, else the plan's resolved default), so the
        // checked state is computed here.
        let checked: Vec<String> = match methods_of(spec) {
            Some(stored) => stored
                .iter()
                .filter_map(|n| canonical_write_name(n).map(str::to_string))
                .collect(),
            None => plan
                .items
                .iter()
                .find(|it| it.idx == idx)
                .map(|it| {
                    it.methods
                        .iter()
                        .map(|m| kind_canonical_name(m.kind).to_string())
                        .collect()
                })
                .unwrap_or_default(),
        };
        for opt in method_options(spec, fs_btrfs) {
            let name = opt.value;
            rows.push(PlanRow::Method {
                idx,
                checked: checked.iter().any(|c| *c == name),
                name,
            });
        }
    }
    rows
}

/// Row count — for cursor clamping after a rebuild changed the list.
pub(crate) fn plan_row_count(st: &State) -> usize {
    plan_rows(st).len()
}

/// Clamp the cursor into the current row list.
fn clamp_sel(st: &mut State) {
    let n = plan_row_count(st);
    if st.plan_sel >= n {
        st.plan_sel = n.saturating_sub(1);
    }
}

pub(crate) fn plan_up(st: &mut State) {
    if st.plan_sel > 0 {
        st.plan_sel -= 1;
    }
}

pub(crate) fn plan_down(st: &mut State) {
    let n = plan_row_count(st);
    if st.plan_sel + 1 < n {
        st.plan_sel += 1;
    }
}

/// space/x on the plan tab: toggle whatever row the cursor is on — a
/// source row flips `active`, a method row flips its membership in the
/// source's `methods:` list.
pub(crate) fn plan_toggle(st: &mut State) {
    if st.running {
        return;
    }
    let rows = plan_rows(st);
    let Some(row) = rows.get(st.plan_sel) else {
        st.msg = "nothing to toggle here — reload (r)".into();
        return;
    };
    match row {
        PlanRow::Source { idx, .. } => toggle_active_source(st, *idx),
        PlanRow::Method { idx, name, .. } => toggle_method_at(st, *idx, name),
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
            crate::detect::fs_type(path).as_deref() == Some("btrfs")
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

/// The plan tab: header, then the flat rows (source checkbox rows with
/// their applicable method rows nested underneath), then hints. Selected
/// rows get the editor-style blue background — visible on disabled entries
/// too (Kyo, 2026-12-14).
/// Plan-tab scroll math (#01; mirrors `render.rs::log_view_offset`):
/// `scroll` = desired top line (header lines included), `row_line` = the
/// selected row's line, `total` = all content lines, `inner_h` = viewport
/// height. Clamps so the selection stays visible and the scroll stays
/// inside the content (footer reachable). Pure for testability.
fn plan_view_offset(scroll: usize, row_line: usize, total: usize, inner_h: usize) -> usize {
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

pub(crate) fn render_plan(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    // A seeded-but-unsaved onboarding profile (#14) must not look like a
    // saved one — the title says so until `s` commits it.
    let title = if st.seeded.is_some() {
        "backup plan — SEEDED, NOT SAVED — s writes it"
    } else {
        "backup plan"
    };
    match &st.plan {
        None => {
            // Fresh machine, no profile at all: the old profile tab's
            // onboarding panel (#14) — #05 removed that tab, so this is
            // where the first-run guidance lives now. (run_app auto-seeds
            // when it can; this is the visible fallback.)
            if st.profile.is_none() && st.plan_err.is_none() && st.profile_err.is_none() {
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
                    "   [2]  seed, then [d] pick the destination device",
                    Style::default().fg(Color::Green),
                ));
                lines.push(Line::styled(
                    "   [s]  saves — nothing is ever written without you pressing s",
                    Style::default().fg(Color::DarkGray),
                ));
                f.render_widget(
                    Paragraph::new(lines)
                        .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title)),
                    area,
                );
                return;
            }
            // A failed profile load lands here too — show ITS reason, not a
            // bare "no plan" (Kyo, 2026-12-14: a corrupted profile gave no
            // clue where the user actually was).
            let msg = st
                .plan_err
                .clone()
                .or_else(|| st.profile_err.clone())
                .unwrap_or_else(|| "no plan".into());
            // Kyo's TUI trap (2026-12-18): a saved-but-unloadable profile used
            // to strand the user on this screen — the editor needs a loaded
            // profile, and nothing said the escape keys existed. Name them.
            f.render_widget(
                Paragraph::new(format!(
                    "   {msg}\n\n   \
                     Fix the profile file, then press [r] to reload.\n   \
                     Or get unstuck without touching the file:\n   \
                     [p] switch to another profile · [n] new profile · [o] seed from detection"
                ))
                .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title)),
                area,
            );
        }
        Some(p) => {
            let rows = plan_rows(st);
            let mut lines = Vec::new();
            lines.push(Line::styled(format!("   profile   : {}", p.profile_path.display()), Style::default().fg(Color::DarkGray)));
            lines.push(Line::styled(format!("   name      : {}", p.profile_name), Style::default().fg(Color::DarkGray)));
            lines.push(Line::styled(format!("   destination: {}", p.destination), Style::default().fg(Color::Cyan)));
            lines.push(Line::styled(format!("   day dir   : {}", p.day_dir.display()), Style::default().fg(Color::Cyan)));
            // P10b: exclude patterns that won't take effect for the selected
            // methods (same pure function the CLI surfaces call).
            for it in p.items.iter() {
                for w in plan::exclude_warnings(&it.excludes, &it.methods) {
                    lines.push(Line::styled(
                        format!("   ⚠ {}: {}", it.name, w.replace('\n', " ")),
                        Style::default().fg(Color::Yellow),
                    ));
                }
            }
            lines.push(Line::from(Span::raw("   ")));
            // Real columns: category width across source rows, tag width
            // across the applicable method rows (stable — applicability
            // doesn't depend on what's checked).
            let cat_w = p
                .items
                .iter()
                .chain(p.skipped.iter())
                .map(|it| it.category.chars().count())
                .max()
                .unwrap_or(4);
            let tag_w = rows
                .iter()
                .filter_map(|r| match r {
                    PlanRow::Method { name, .. } => {
                        canonical_kind(name).map(|k| method_tag(k).chars().count())
                    }
                    PlanRow::Source { .. } => None,
                })
                .max()
                .unwrap_or(4);
            let header_len = lines.len();
            for (ri, row) in rows.iter().enumerate() {
                let sel = ri == st.plan_sel;
                match row {
                    PlanRow::Source { idx, active } => {
                        // Category + display string from the plan item
                        // (active: items, inactive: skipped).
                        let it = p
                            .items
                            .iter()
                            .chain(p.skipped.iter())
                            .find(|it| it.idx == *idx);
                        let (cat_style, src_style) = if sel {
                            (
                                Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                                Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                            )
                        } else if *active {
                            (
                                Style::default().fg(Color::Yellow),
                                Style::default().add_modifier(Modifier::BOLD),
                            )
                        } else {
                            (
                                Style::default().fg(Color::DarkGray),
                                Style::default().fg(Color::DarkGray),
                            )
                        };
                        let mut line = Line::from(vec![
                            // Editor-style highlight: equal-width `▸  ` / `   ` prefix.
                            Span::styled(
                                if sel { "▸  " } else { "   " },
                                Style::default().fg(if sel { Color::Yellow } else { Color::DarkGray }),
                            ),
                            Span::styled(
                                if *active { "[x] " } else { "[ ] " },
                                Style::default().fg(if sel {
                                    Color::White
                                } else if *active {
                                    Color::Green
                                } else {
                                    Color::DarkGray
                                }),
                            ),
                            Span::styled(
                                format!("{:<cat_w$}  ", it.map(|i| i.category.as_str()).unwrap_or("?")),
                                cat_style,
                            ),
                            Span::styled(it.map(|i| i.source.clone()).unwrap_or_default(), src_style),
                        ]);
                        if sel {
                            line = line.style(Style::default().bg(Color::Blue));
                        }
                        lines.push(line);
                    }
                    PlanRow::Method { idx, name, checked } => {
                        let kind = canonical_kind(name);
                        let tag = kind.map(method_tag).unwrap_or(name.as_str());
                        // The artifact only exists once the method is
                        // effective — looked up from the plan item.
                        let artifact = if *checked {
                            kind.and_then(|k| {
                                p.items.iter().find(|it| it.idx == *idx).and_then(|it| {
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
                            // Indented under the source row; the glyph and
                            // the tag column keep the method column real.
                            Span::raw("        "),
                            Span::styled(if *checked { "[x] " } else { "[ ] " }, text_style),
                            Span::styled(format!("{tag:<tag_w$}"), text_style),
                        ];
                        if let Some(a) = artifact {
                            spans.push(Span::styled(format!("  {a}"), text_style));
                        }
                        let mut line = Line::from(spans);
                        if sel {
                            line = line.style(Style::default().bg(Color::Blue));
                        }
                        lines.push(line);
                    }
                }
            }
            lines.push(Line::from(Span::raw("   ")));
            if p.items.is_empty() && !p.skipped.is_empty() {
                lines.push(Line::styled(
                    "   ⚠ all sources are inactive — nothing will run until you activate one ([space]).",
                    Style::default().fg(Color::Yellow),
                ));
                lines.push(Line::from(Span::raw("   ")));
            }
            lines.push(Line::styled(
                "   start: switch to the [log] tab and press Enter.",
                Style::default().fg(Color::DarkGray),
            ));
            lines.push(Line::styled(
                "   destination: press [d] anywhere to pick a backup device (Enter stamps, s saves).",
                Style::default().fg(Color::DarkGray),
            ));
            lines.push(Line::styled(
                "   sources: [↑↓] select — the list scrolls with the cursor · [space] on a source: toggle active · on a method: toggle method · [s] save · [r] reload",
                Style::default().fg(Color::DarkGray),
            ));
            // #01: the flat row list overflows the viewport — scroll it
            // like the caps/log tabs, keeping `plan_sel` visible.
            let inner_h = (area.height as usize).saturating_sub(4);
            let row_line = header_len + st.plan_sel.min(rows.len().saturating_sub(1));
            let offset = plan_view_offset(st.plan_scroll, row_line, lines.len(), inner_h);
            f.render_widget(
                Paragraph::new(lines)
                    .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
                    .wrap(ratatui::widgets::Wrap { trim: false })
                    .scroll((offset as u16, 0)),
                area,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::profile_save::save_profile;
    use crate::tui::state::State;

    /// Unique temp dir per test (tag + process id — tests share a process);
    /// callers clean up.
    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("keel-tui-plantab-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Row index of source `idx` (None = no such row).
    fn source_row(st: &State, idx: usize) -> Option<usize> {
        plan_rows(st)
            .iter()
            .position(|r| matches!(r, PlanRow::Source { idx: i, .. } if *i == idx))
    }

    /// Row index of method `name` under source `idx`.
    fn method_row(st: &State, idx: usize, name: &str) -> Option<usize> {
        plan_rows(st).iter().position(|r| {
            matches!(r, PlanRow::Method { idx: i, name: n, .. } if *i == idx && n == name)
        })
    }

    /// Method checkboxes on a creds source — the container-safe happy path:
    /// `plain` needs no engine binary, `tar` finds tar+zstd, `borg` fails
    /// on the missing `[methods.borg]` block (the restore path).
    #[test]
    fn method_toggle_materializes_list_and_restores_on_failed_rebuild() {
        let dir = tmp_dir("creds");
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"
name: plantab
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
        plan_toggle(&mut st);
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
        plan_toggle(&mut st);
        assert_eq!(
            methods_of(&st.profile.as_ref().unwrap().1.sources[0]),
            Some(&vec!["tar".to_string()]),
        );

        // Unchecking the LAST method is refused — the list stays, no
        // rebuild is attempted.
        st.plan_sel = method_row(&st, 0, "tar").unwrap();
        plan_toggle(&mut st);
        assert_eq!(
            methods_of(&st.profile.as_ref().unwrap().1.sources[0]),
            Some(&vec!["tar".to_string()]),
            "the last method must not be uncheckable",
        );
        assert!(st.msg.contains("at least one method"), "got: {}", st.msg);
        assert!(st.plan_err.is_none(), "a refusal must not fail the plan");

        // Check `borg`: no [methods.borg] block → rebuild fails → the
        // previous list is restored and the error surfaces.
        // Check `borg`: no [methods.borg] block → dca19fa:2 materialises a
        // default block so the toggle ENABLES borg instead of dead-ending on
        // the config error. Whether the rebuild then succeeds depends on the
        // `borg` binary (absent in the test container — the plan's binary
        // check still fails, but on the BINARY, never on the block).
        let borg_bin = crate::detect::which("borg").is_some();
        st.plan_sel = method_row(&st, 0, "borg").unwrap();
        plan_toggle(&mut st);
        if let Some(err) = &st.plan_err {
            assert!(
                !err.contains("no `methods.borg` block"),
                "the dead-end block error must be gone, got: {err}",
            );
            assert!(!borg_bin, "with the borg binary present the toggle must succeed");
            // A failed rebuild restores the list AND removes the fresh block.
            assert_eq!(
                methods_of(&st.profile.as_ref().unwrap().1.sources[0]),
                Some(&vec!["tar".to_string()]),
                "a failed rebuild must restore the previous list",
            );
            assert!(
                st.profile.as_ref().unwrap().1.methods.borg.is_none(),
                "a failed rebuild must not leave the materialised block behind",
            );
        } else {
            assert!(borg_bin, "without the borg binary the rebuild must fail");
            assert_eq!(
                methods_of(&st.profile.as_ref().unwrap().1.sources[0]),
                Some(&vec!["tar".to_string(), "borg".to_string()]),
            );
            assert!(
                st.profile.as_ref().unwrap().1.methods.borg.is_some(),
                "the default borg block must be materialised",
            );
        }
        let expected_methods: Vec<String> = if borg_bin {
            vec!["tar".to_string(), "borg".to_string()]
        } else {
            vec!["tar".to_string()]
        };
        assert_eq!(
            st.plan.as_ref().unwrap().items[0].methods.len(),
            expected_methods.len(),
            "the plan stays consistent with the method list",
        );

        // `s` persists the materialized list (r would discard it).
        save_profile(&mut st);
        let text = std::fs::read_to_string(&pp).unwrap();
        let on_disk: crate::profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            methods_of(&on_disk.sources[0]),
            Some(&expected_methods),
            "save must persist the methods list, got:\n{text}",
        );

        std::fs::remove_dir_all(&dir).ok();
    }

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
        // Flat rows: a source row + its applicable method rows per source.
        // Trees never offer `plain`; every tree gets at least borg/tar/
        // squashfs.
        let n0 = plan_row_count(&st);
        assert!(n0 >= 8, "2 sources × (source + ≥3 methods), got {n0}");
        assert_eq!(source_row(&st, 0), Some(0));
        assert!(method_row(&st, 0, "tar").is_some(), "default tar row exists");
        assert!(method_row(&st, 0, "plain").is_none(), "trees never offer plain");
        assert!(method_row(&st, 1, "borg").is_some());

        // Toggle the second source (etc) off — through the real key path.
        st.plan_sel = source_row(&st, 1).unwrap();
        plan_toggle(&mut st);

        // The source STAYS in the profile — only the flag flips.
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(prof.sources.len(), 2, "toggle must NOT remove the source");
        assert!(prof.sources[0].active(), "first source stays active");
        assert!(!prof.sources[1].active(), "second source must flip to inactive");

        // The plan moves it to `skipped`; its method rows are GONE (the
        // cursor stays on the source row, which did not move).
        let plan = st.plan.as_ref().unwrap();
        assert_eq!(plan.items.len(), 1, "plan must rebuild to one active item");
        assert_eq!(plan.skipped.len(), 1, "inactive source lands in skipped");
        assert_eq!(plan.skipped[0].idx, 1, "skipped carries the source idx");
        assert!(
            method_row(&st, 1, "tar").is_none(),
            "inactive sources carry no method rows"
        );
        assert_eq!(source_row(&st, 1), Some(st.plan_sel), "cursor stays on the source row");
        assert!(plan_row_count(&st) < n0, "the method rows shrank with the source");
        assert!(st.profile_dirty, "toggle must mark dirty");
        assert!(st.touched.contains("sources"), "toggle must mark sources");
        assert!(st.msg.contains("deactivated"), "msg must confirm, got: {}", st.msg);

        // Nothing on disk yet — the flag is in-memory until `s`.
        let text = std::fs::read_to_string(&pp).unwrap();
        assert!(!text.contains("active"), "toggle must NOT touch disk before s, got:\n{text}");

        // `s` persists the flag.
        save_profile(&mut st);
        let on_disk: crate::profile::Profile =
            serde_yaml::from_str(&std::fs::read_to_string(&pp).unwrap()).unwrap();
        assert_eq!(on_disk.sources.len(), 2, "save keeps both sources");
        assert!(on_disk.sources[0].active());
        assert!(!on_disk.sources[1].active(), "save must persist active: false");
        assert!(!st.profile_dirty, "save clears dirty");

        // Toggle again → back into the plan, with its method rows.
        st.plan_sel = source_row(&st, 1).unwrap();
        plan_toggle(&mut st);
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
