//! The restore tab (P8 Inc 8e): browse a backup DAY DIR for native
//! restore. Same flat-row pattern as the plan tab — a SOURCE row carries
//! the inclusion toggle, METHOD rows below an included source carry the
//! active-method pick — but the input is the day's manifest, not the
//! profile. Nothing here writes: `Enter` (execution + elevation) lands in
//! 8e.2; this increment is the browse/select/edit surface.
//!
//! Keys (restore tab only): `d` day-dir prompt · ↑↓ cursor · space/x
//! include toggle · `m` cycle method (restorable ones) · `t` edit target
//! path (empty = back to the captured path) · `r` reload the day.
//!
//! The open text input (day-dir prompt / target edit) lives in
//! `State::restore_prompt` — separate from the loaded day, so the prompt
//! can open before any day exists. Tests: `tests.rs`.

use std::path::{Path, PathBuf};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;
use crate::engine::human;
use crate::restore::native::{load_day, NativeDay};
use crate::tui::state::State;

/// One visible line of the restore tab; `RestoreDay.sel` indexes this list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RestoreRow {
    /// A captured source: space/x flips its inclusion (the day's restorable
    /// sources start included — the CLI full-day default).
    Source { idx: usize, included: bool },
    /// A method under an INCLUDED source: the active one is what a restore
    /// would use; `m` cycles through the RESTORABLE methods only.
    Method { idx: usize, engine: String, active: bool },
}

/// Per-source UI state, parallel to `NativeDay::sources`.
#[derive(Debug, Clone)]
pub(crate) struct RestoreSrc {
    /// Space toggle — included sources are what the restore would cover.
    pub(crate) included: bool,
    /// Active method engine name (default = the manifest's preferred pick,
    /// `NativeSource::preferred_method`).
    pub(crate) method: String,
    /// Target override (None = the captured path from the manifest).
    pub(crate) target: Option<PathBuf>,
}

/// What an open [`RestorePrompt`]'s Enter submits.
#[derive(Debug, Clone)]
pub(crate) enum RestorePurpose {
    /// Day dir: load the day (a bad path keeps the prompt open).
    DayDir,
    /// Target path of source `idx` — empty input resets to the captured
    /// path (the manifest default).
    Target(usize),
}

/// A single-line text input — same primitive shape as `NamePrompt`, its own
/// layer (house pattern: every overlay owns its key block). Day-dir prompt +
/// target-path editing share it.
#[derive(Debug, Clone)]
pub(crate) struct RestorePrompt {
    pub(crate) title: String,
    pub(crate) chars: Vec<char>,
    pub(crate) cursor: usize,
    pub(crate) purpose: RestorePurpose,
}

/// The loaded backup day + its UI state.
#[derive(Debug, Clone)]
pub(crate) struct RestoreDay {
    pub(crate) day: NativeDay,
    /// Parallel to `day.sources` — inclusion, active method, target override.
    pub(crate) srcs: Vec<RestoreSrc>,
    pub(crate) sel: usize,
    pub(crate) scroll: usize,
}

impl RestoreDay {
    /// Build the UI state for a freshly loaded day: restorable sources start
    /// INCLUDED (mirrors the CLI full-day default); bare-metal and sources
    /// without a restorable method start out — there is nothing to do, and
    /// the toggle refuses them. The active method defaults to the source's
    /// preferred pick.
    fn new(day: NativeDay) -> Self {
        let srcs = day
            .sources
            .iter()
            .map(|s| RestoreSrc {
                included: s.restorable(),
                method: s
                    .preferred_method()
                    .map(|m| m.engine.clone())
                    .unwrap_or_default(),
                target: None,
            })
            .collect();
        RestoreDay { day, srcs, sel: 0, scroll: 0 }
    }

    /// The source index whose row the cursor is on (None = a method row).
    fn source_at_sel(&self) -> Option<usize> {
        restore_rows(self)
            .get(self.sel)
            .and_then(|r| match r {
                RestoreRow::Source { idx, .. } => Some(*idx),
                RestoreRow::Method { .. } => None,
            })
    }
}

/// Flat row list (rebuilt on every render/keypress — `sel` is an index into
/// this, never a stored position). Method rows only under INCLUDED sources;
/// bare-metal / unrestorable sources carry no method rows.
pub(crate) fn restore_rows(rd: &RestoreDay) -> Vec<RestoreRow> {
    let mut rows = Vec::new();
    for (idx, src) in rd.day.sources.iter().enumerate() {
        let st = &rd.srcs[idx];
        rows.push(RestoreRow::Source { idx, included: st.included });
        if !st.included {
            continue;
        }
        for m in &src.methods {
            rows.push(RestoreRow::Method {
                idx,
                engine: m.engine.clone(),
                active: m.engine == st.method,
            });
        }
    }
    rows
}

pub(crate) fn restore_row_count(rd: &RestoreDay) -> usize {
    restore_rows(rd).len()
}

fn clamp_sel(rd: &mut RestoreDay) {
    let n = restore_row_count(rd);
    if rd.sel >= n {
        rd.sel = n.saturating_sub(1);
    }
    if rd.sel < rd.scroll {
        rd.scroll = rd.sel;
    }
}

// ---- key actions (all no-ops without a loaded day) -------------------------

/// `d`: open the day-dir prompt, prefilled with the last-used day dir.
pub(crate) fn open_restore_day_prompt(st: &mut State) {
    let prefill = st
        .last_restore_day
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let title = if st
        .restore
        .as_ref()
        .map(|rd| !rd.day.day_dir.as_os_str().is_empty())
        .unwrap_or(false)
    {
        "restore — day dir (Enter loads, Esc keeps the current day)".to_string()
    } else {
        "restore — day dir (the folder with manifest.yaml)".to_string()
    };
    let chars: Vec<char> = prefill.chars().collect();
    let cursor = chars.len();
    st.restore_prompt = Some(RestorePrompt { title, chars, cursor, purpose: RestorePurpose::DayDir });
    st.msg = "type the day dir and press Enter".into();
}

/// Load a day dir into the state (prompt submit). A bad path / unreadable
/// manifest sets the message and KEEPS the prompt open — the buffer
/// survives, no retyping; a previously loaded day stays untouched.
pub(crate) fn restore_load_day(st: &mut State, dir: &str) {
    let dir = expand_tilde(dir.trim());
    if dir.is_empty() {
        st.msg = "no day dir typed — the prompt stays open".into();
        return;
    }
    let p = Path::new(&dir);
    if !p.is_dir() {
        st.msg = format!("not a directory: {dir}");
        return;
    }
    match load_day(p) {
        Ok(day) => {
            let n = day.sources.len();
            let restorable = day.sources.iter().filter(|s| s.restorable()).count();
            st.last_restore_day = Some(p.to_path_buf());
            st.restore = Some(RestoreDay::new(day));
            st.restore_prompt = None;
            st.msg = format!(
                "day loaded: {n} source(s), {restorable} restorable — space include · m method · t target"
            );
        }
        Err(e) => {
            // load_day's context chain names the missing manifest — keep it.
            st.msg = format!("{e:#}");
        }
    }
}

/// `r` on the restore tab: reload the loaded day from disk (selection and
/// target overrides RESET — the day on disk is the truth).
pub(crate) fn restore_reload_day(st: &mut State) {
    let dir = st
        .restore
        .as_ref()
        .filter(|rd| !rd.day.day_dir.as_os_str().is_empty())
        .map(|rd| rd.day.day_dir.clone());
    let Some(dir) = dir else {
        st.msg = "no day loaded — press d for the day-dir prompt".into();
        return;
    };
    match load_day(&dir) {
        Ok(day) => {
            st.restore = Some(RestoreDay::new(day));
            st.msg = "day reloaded from disk — selection reset".into();
        }
        Err(e) => st.msg = format!("reload failed: {e:#}"),
    }
}

/// Enter on the open prompt: DayDir loads (prompt clears on success),
/// Target stores the override — empty input resets to the captured path.
pub(crate) fn restore_prompt_submit(st: &mut State) {
    let Some((purpose, input)) = st.restore_prompt.as_ref().map(|p| {
        (p.purpose.clone(), p.chars.iter().collect::<String>())
    }) else {
        return;
    };
    match purpose {
        RestorePurpose::DayDir => restore_load_day(st, &input),
        RestorePurpose::Target(idx) => {
            let Some(rd) = st.restore.as_mut() else { return; };
            let trimmed = input.trim().to_string();
            if trimmed.is_empty() {
                rd.srcs[idx].target = None;
                st.msg = "target reset to the captured path".into();
            } else {
                let t = PathBuf::from(expand_tilde(&trimmed));
                rd.srcs[idx].target = Some(t.clone());
                st.msg = format!("target override set: {}", t.display());
            }
            st.restore_prompt = None;
            clamp_sel(rd);
        }
    }
}

/// `t`: open the target-path prompt for the source under the cursor,
/// prefilled with the effective target (override else captured path).
pub(crate) fn restore_begin_target_edit(st: &mut State) {
    let Some(rd) = st.restore.as_ref() else { return; };
    let Some(idx) = rd.source_at_sel() else {
        st.msg = "move the cursor onto a source row first".into();
        return;
    };
    let src = &rd.day.sources[idx];
    let effective = rd
        .srcs[idx]
        .target
        .clone()
        .unwrap_or_else(|| PathBuf::from(&src.captured));
    let chars: Vec<char> = effective.to_string_lossy().chars().collect();
    let cursor = chars.len();
    st.restore_prompt = Some(RestorePrompt {
        title: format!(
            "restore target for '{}' (empty = captured {})",
            src.name, src.captured
        ),
        chars,
        cursor,
        purpose: RestorePurpose::Target(idx),
    });
}

/// space/x: flip the source under the cursor's inclusion. Bare-metal and
/// sources without a restorable method refuse — there is nothing to include.
pub(crate) fn restore_toggle(st: &mut State) {
    let Some(rd) = st.restore.as_mut() else { return; };
    let Some(idx) = rd.source_at_sel() else {
        st.msg = "move the cursor onto a source row first".into();
        return;
    };
    let src = &rd.day.sources[idx];
    if src.bare_metal {
        st.msg = format!(
            "'{}' is bare-metal (gpt/efi) — RESTORE.sh territory, nothing to restore here",
            src.name
        );
        return;
    }
    if !src.restorable() {
        st.msg = format!(
            "'{}' has no restorable method — every method failed or its payload is gone",
            src.name
        );
        return;
    }
    rd.srcs[idx].included = !rd.srcs[idx].included;
    clamp_sel(rd);
}

/// `m`: cycle the source under the cursor through its RESTORABLE methods
/// (ok + payload present — the only ones a restore can actually use).
pub(crate) fn restore_cycle_method(st: &mut State) {
    let Some(rd) = st.restore.as_mut() else { return; };
    let Some(idx) = rd.source_at_sel() else {
        st.msg = "move the cursor onto a source row first".into();
        return;
    };
    let ok: Vec<String> = rd.day.sources[idx]
        .methods
        .iter()
        .filter(|m| m.restorable())
        .map(|m| m.engine.clone())
        .collect();
    match ok.len() {
        0 => st.msg = "no restorable method to switch".into(),
        1 => st.msg = format!("only one restorable method ({})", ok[0]),
        _ => {
            let cur = rd.srcs[idx].method.as_str();
            let pos = ok.iter().position(|e| e == cur).map(|p| p + 1).unwrap_or(0);
            rd.srcs[idx].method = ok[pos % ok.len()].clone();
            st.msg = format!("method: {}", rd.srcs[idx].method);
            clamp_sel(rd);
        }
    }
}

pub(crate) fn restore_up(st: &mut State) {
    let Some(rd) = st.restore.as_mut() else { return; };
    if rd.sel > 0 {
        rd.sel -= 1;
    }
    if rd.sel < rd.scroll {
        rd.scroll = rd.sel;
    }
}

pub(crate) fn restore_down(st: &mut State) {
    let Some(rd) = st.restore.as_mut() else { return; };
    let n = restore_row_count(rd);
    if rd.sel + 1 < n {
        rd.sel += 1;
    }
    // Heuristic window (same idiom as the capabilities tab); render clamps.
    if rd.sel >= rd.scroll + 20 {
        rd.scroll = rd.sel;
    }
}

/// `~` → $HOME expansion for typed paths (the hand-rolled prompts have no
/// shell); anything else passes through.
fn expand_tilde(s: &str) -> String {
    if s == "~" {
        std::env::var("HOME").unwrap_or_else(|_| s.to_string())
    } else if let Some(rest) = s.strip_prefix("~/") {
        match std::env::var("HOME") {
            Ok(h) => format!("{h}/{rest}"),
            Err(_) => s.to_string(),
        }
    } else {
        s.to_string()
    }
}

// ---- rendering ---------------------------------------------------------------

pub(crate) fn render_restore(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    // No day loaded (or the day-less placeholder) → guidance panel.
    let Some(rd) = st.restore.as_ref().filter(|rd| !rd.day.day_dir.as_os_str().is_empty()) else {
        render_restore_guidance(f, area);
        return;
    };

    let d = &rd.day;
    let restorable = d.sources.iter().filter(|s| s.restorable()).count();
    let title = format!(
        " restore — {}  ·  {}  ·  {}{} ",
        d.day_dir.display(),
        d.host,
        d.completed_utc,
        if d.complete { "" } else { "  ·  INCOMPLETE DAY " },
    );
    let dim = Style::default().fg(Color::DarkGray);
    let sel_bg = Style::default().bg(Color::Blue).fg(Color::White);

    let rows = restore_rows(rd);
    let mut lines = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        let sel = ri == rd.sel;
        let mut spans: Vec<Span> = match row {
            RestoreRow::Source { idx, included } => {
                let src = &d.sources[*idx];
                let stt = &rd.srcs[*idx];
                let box_ = if *included { "[x]" } else { "[ ]" };
                let target = match &stt.target {
                    Some(t) => format!("{}  (edited)", t.display()),
                    None => src.captured.clone(),
                };
                let note = if src.bare_metal {
                    "   — bare-metal (gpt/efi): RESTORE.sh territory"
                } else if !src.restorable() {
                    "   — no restorable method (failed or payload pruned)"
                } else {
                    ""
                };
                let base = if *included {
                    Style::default()
                } else {
                    dim
                };
                vec![
                    Span::styled(format!(" {box_} "), base),
                    Span::styled(
                        format!("{} ", src.name),
                        if *included { base.add_modifier(Modifier::BOLD) } else { base },
                    ),
                    Span::styled(
                        format!("· {} · {} → {}", src.kind, src.category, target),
                        if *included {
                            base.fg(Color::Cyan)
                        } else {
                            base
                        },
                    ),
                    Span::styled(note.to_string(), Style::default().fg(Color::Yellow)),
                ]
            }
            RestoreRow::Method { idx, engine, active } => {
                let m = d.sources[*idx].methods.iter().find(|m| m.engine == *engine);
                let marker = if *active { " ▶ " } else { "   " };
                let (mark, mcol, detail) = match m {
                    Some(m) if !m.ok => (
                        "✘",
                        Color::Red,
                        format!(
                            " failed at backup time{}",
                            m.error.as_deref().map(|e| format!(": {e}")).unwrap_or_default()
                        ),
                    ),
                    Some(m) if !m.payload_present => (
                        "⚠",
                        Color::Yellow,
                        " payload missing (pruned?)".to_string(),
                    ),
                    Some(m) => {
                        let detail = if m.engine == "borg" {
                            format!(
                                "  {} :: {}",
                                m.repo.as_deref().unwrap_or("?"),
                                m.archive.as_deref().unwrap_or("?")
                            )
                        } else if let Some(rb) = m.raw_bytes {
                            format!("  {}", human(rb))
                        } else {
                            String::new()
                        };
                        ("✔", Color::Green, detail)
                    }
                    None => ("?", Color::DarkGray, String::new()),
                };
                let base = if sel { sel_bg } else { Style::default() };
                vec![
                    Span::styled(
                        format!("    {marker}"),
                        base.add_modifier(if *active { Modifier::BOLD } else { Modifier::empty() }),
                    ),
                    Span::styled(format!("{mark} {engine}"), base.fg(mcol)),
                    Span::styled(detail, base.fg(Color::DarkGray)),
                ]
            }
        };
        if sel {
            for s in &mut spans {
                s.style = s.style.bg(Color::Blue).fg(Color::White);
            }
        }
        lines.push(Line::from(spans));
    }

    let inner_h = (area.height as usize).saturating_sub(4);
    let n = lines.len();
    let offset = rd
        .scroll
        .min(n.saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
            .scroll((offset as u16, 0)),
        area,
    );

    // Key hint pinned to the bottom line of the tab area.
    let hint = format!(
        " {restorable} restorable · d day · ↑↓ move · space include · m method · t target · r reload "
    );
    let hint_area = ratatui::layout::Rect {
        y: area.y + area.height.saturating_sub(1),
        height: 1,
        ..area
    };
    f.render_widget(
        Paragraph::new(Line::styled(hint, dim)),
        hint_area,
    );
}

/// Guidance panel — no day loaded yet.
fn render_restore_guidance(f: &mut Frame, area: ratatui::layout::Rect) {
    let mut lines = Vec::new();
    lines.push(Line::styled(
        "   No backup day loaded — this tab browses a day dir for a NATIVE restore.",
        Style::default().add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        "   [d]  open the day-dir prompt (the folder holding manifest.yaml)",
        Style::default().fg(Color::Green),
    ));
    lines.push(Line::styled(
        "        (a day dir is what `keel run` wrote under the destination — or a",
        Style::default().fg(Color::DarkGray),
    ));
    lines.push(Line::styled(
        "         copied one from a rescue medium)",
        Style::default().fg(Color::DarkGray),
    ));
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        "   CLI equivalent: keel restore --day <dir> --native",
        Style::default().fg(Color::DarkGray),
    ));
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(" restore ")),
        area,
    );
}

/// The open restore prompt (day dir / target path) — centered box overlay,
/// same idiom as the name prompt (modals.rs): content-sized, windowed
/// buffer with a block cursor, title + hint lines. NOT a full-area box —
/// `Block::style` only restyles cells, it does not erase the symbols under
/// it, so a full-area overlay would let the day rows bleed through.
pub(crate) fn render_restore_prompt(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(p) = st.restore_prompt.as_ref() else { return; };
    let w = area.width.saturating_sub(4).clamp(40, 100);
    let h = 7u16;
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let verb = match p.purpose {
        RestorePurpose::DayDir => "Enter loads the day · Esc keeps the current day",
        RestorePurpose::Target(_) => "Enter sets the override · empty resets · Esc keeps",
    };
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        format!(" {verb} "),
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));

    // Buffer with an inverted block at the cursor; long buffers window so
    // the cursor stays visible (same idiom as the name prompt).
    const MAXW: usize = 72;
    let cut = p.cursor.min(p.chars.len());
    let start = cut.saturating_sub(MAXW.saturating_sub(1));
    let end = (start + MAXW).min(p.chars.len());
    let before: String = p.chars[start..cut].iter().collect();
    let block_ch = p.chars.get(cut).copied().unwrap_or(' ');
    let after: String = p.chars[cut..end].iter().skip(1).collect();
    lines.push(Line::from(vec![
        Span::styled(format!("  {before}"), Style::default().fg(Color::White)),
        Span::styled(
            block_ch.to_string(),
            Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
        ),
        Span::styled(after, Style::default().fg(Color::White)),
    ]));
    lines.push(Line::from(Span::raw("")));

    let hint = match p.purpose {
        RestorePurpose::DayDir => {
            "  the folder holding manifest.yaml — ~ expands to $HOME"
        }
        RestorePurpose::Target(_) => {
            "  empty input resets to the captured path — ~ expands to $HOME"
        }
    };
    lines.push(Line::styled(hint, Style::default().fg(Color::DarkGray)));

    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .title(format!(" {} ", p.title))
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        parea,
    );
}

#[cfg(test)]
mod tests;