//! The restore tab (P8 Inc 8e): browse a backup DAY DIR for native
//! restore. Same flat-row pattern as the plan tab — a SOURCE row carries
//! the inclusion toggle, METHOD rows below an included source carry the
//! active-method pick — but the input is the day's manifest, not the
//! profile.
//!
//! DAY-FIRST (inc ④, Kyo 12-21): entering restore/browse mode runs the
//! backup-root discovery IMMEDIATELY — days found open the scan picker;
//! nothing found shows the friendly "connect + mount the backup source"
//! panel (the old `f` find key is retired; `r` re-runs discovery).
//!
//! Keys (restore tab only): `d` day-dir prompt / another day · ↑↓ cursor ·
//! space/x include toggle — on a METHOD row it is a RADIO pick (the active
//! method; ③ retired the old `m` cycle key) · `t` edit target path (empty =
//! back to the captured path) · `r` reload the day (no day: re-search) ·
//! `b` browse the active archive · `E` bare-metal mode · `Enter` confirm +
//! start (8e.2).
//!
//! Execution (8e.2): `Enter` prepares the selection (write-probes every
//! target as the current uid — same as the CLI), then opens the confirm
//! overlay: the included sources, what `prepare` would SKIP for lack of
//! root, and `[y]`/`[s]`/`[n]`. Starting writes the per-source selection
//! file and spawns `keel restore --day … --native --yes --selection …` as
//! a child (sudo-elevated when root is on the table) — its output streams
//! into the backup tab (see `events.rs`). An interrupt (Ctrl+C twice) SIGINTs
//! the child's whole process group; the outcome is "interrupted — partial"
//! (no rollback — Kyo's exit-code principle).
//!
//! The open text input (day-dir prompt / target edit) lives in
//! `State::restore_prompt` — separate from the loaded day, so the prompt
//! can open before any day exists. Tests: `tests.rs`.

pub(crate) mod browse;
pub(crate) mod disks;
pub(crate) mod scanpicker;

use std::path::{Path, PathBuf};
use anyhow::Context;
use crossterm::event::KeyCode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;
use crate::engine::human;
use crate::restore::native::{dryrun::{NativeOpts, SelectionFile, SelectedSource}, exec, load_day, NativeDay};
use crate::tui::buttons;
use crate::tui::modals::overlay;
use crate::tui::state::State;

/// One visible line of the restore tab; `RestoreDay.sel` indexes this list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RestoreRow {
    /// A captured source: space/x flips its inclusion (the day's restorable
    /// sources start included — the CLI full-day default).
    Source { idx: usize, included: bool },
    /// A method under an INCLUDED source: the active one is what a restore
    /// would use. space/x on the row is a RADIO pick — it makes that
    /// method active (only restorable methods can be picked; ③ retired
    /// the old `m` cycle key).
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
    /// Stage (g): the ERASE arming step — the input MUST equal "ERASE"
    /// exactly (capitals); anything else keeps the prompt open. Only
    /// reachable with a disk picked in bare-metal mode.
    Erase,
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

    /// (source index, engine name) of the METHOD row the cursor is on
    /// (None = a source row or nothing) — the radio-pick target.
    fn method_at_sel(&self) -> Option<(usize, String)> {
        restore_rows(self)
            .get(self.sel)
            .and_then(|r| match r {
                RestoreRow::Method { idx, engine, .. } => Some((*idx, engine.clone())),
                RestoreRow::Source { .. } => None,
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
        "restore — day dir or backup root (Enter loads / scans, Esc keeps)".to_string()
    } else {
        "restore — day dir, or a backup root to scan for days".to_string()
    };
    let chars: Vec<char> = prefill.chars().collect();
    let cursor = chars.len();
    st.restore_prompt = Some(RestorePrompt { title, chars, cursor, purpose: RestorePurpose::DayDir });
    st.msg = "type the day dir and press Enter".into();
}

/// Load a day dir into the state (prompt submit). Returns whether a day
/// loaded. A bad path / unreadable manifest sets the message and KEEPS the
/// prompt open — the buffer survives, no retyping; a previously loaded day
/// stays untouched.
///
/// P9: a path that is a directory but NOT a day dir (no `manifest.yaml`)
/// is treated as a backup ROOT and scanned for day dirs — the scan picker
/// opens with the results (the ISO front door: type the SSD's mount,
/// pick a day). Zero results keep the prompt open with the reason.
pub(crate) fn restore_load_day(st: &mut State, dir: &str) -> bool {
    restore_load_day_with_probe(st, dir, &disks::live_env_reason)
}

/// Inner day load with an INJECTED live-env probe (production passes the
/// real `disks::live_env_reason`; tests pass an installed-env probe —
/// the devenv container root is an overlay, which the live detection
/// classifies as live and would otherwise force bare-metal on every test
/// day load).
fn restore_load_day_with_probe(
    st: &mut State,
    dir: &str,
    live_probe: impl Fn() -> Option<String>,
) -> bool {
    let dir = expand_tilde(dir.trim());
    if dir.is_empty() {
        st.msg = "no day dir typed — the prompt stays open".into();
        return false;
    }
    let p = Path::new(&dir);
    if !p.is_dir() {
        st.msg = format!("not a directory: {dir}");
        return false;
    }
    if !p.join("manifest.yaml").is_file() {
        // Not a day dir — scan it as a backup root (P9 day scan).
        scanpicker::scan_and_offer(st, p);
        return false;
    }
    match load_day(p) {
        Ok(day) => {
            let n = day.sources.len();
            let restorable = day.sources.iter().filter(|s| s.restorable()).count();
            st.last_restore_day = Some(p.to_path_buf());
            st.restore = Some(RestoreDay::new(day));
            st.restore_prompt = None;
            // Live env → bare-metal is FORCED at day load (the running
            // system's disks ARE the targets; a normal restore into the
            // live root is meaningless). E remains the override both ways —
            // the reason string is shown so field reports stay diagnosable.
            let reason = force_baremetal_if_live(st, live_probe);
            st.msg = if let Some(reason) = reason {
                format!(
                    "day loaded: {n} source(s), {restorable} restorable — LIVE ENVIRONMENT ({reason}) → bare-metal mode FORCED; press Enter to pick the target disk · E = normal mode (bars need normal mode)"
                )
            } else if let Some(_r) = reason.as_ref() {
                format!(
                    "day loaded: {n} source(s), {restorable} restorable — live environment ({_r}) but bare-metal mode already OFF (E override) — space include · t target"
                )
            } else {
                format!(
                    "day loaded: {n} source(s), {restorable} restorable — d another day · space include · t target"
                )
            };
            true
        }
        Err(e) => {
            // load_day's context chain names the parse failure — keep it.
            st.msg = format!("{e:#}");
            false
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
        RestorePurpose::DayDir => {
            restore_load_day(st, &input);
        }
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
        RestorePurpose::Erase => {
            // Stage (g): the explicit wipe arming. The disk lives on the
            // state (picked via the disk picker); anything but the exact
            // word ERASE keeps the prompt open — no accidental wipe.
            let Some(disk) = st.restore_baremetal_disk.clone() else {
                st.restore_prompt = None;
                st.msg = "no target disk picked — press Enter to start over".into();
                return;
            };
            if input.trim() != "ERASE" {
                st.msg = "type ERASE in capital letters — the prompt stays open".into();
                return;
            }
            st.restore_prompt = None;
            st.msg = format!("ERASE accepted — target {disk:?}; confirm the wipe below");
            restore_begin_confirm(st);
        }
    }
}

/// Force bare-metal mode ON when the environment is live/rescue
/// (`probe` = live_env_reason: root fs squashfs/iso9660/overlay/erofs/
/// cramfs, or a live-media marker like /run/archiso). Returns the reason
/// when the force APPLIED (None = not live, or already on — e.g. E was
/// pressed earlier; the caller shows it in the day-loaded message).
/// The picked disk is reset so the flow restarts at the picker. The E
/// toggle stays the override both ways (live env → normal mode for the
/// hermetic test walks; installed env → bare-metal opt-in).
fn force_baremetal_if_live(
    st: &mut State,
    probe: impl Fn() -> Option<String>,
) -> Option<String> {
    let reason = probe()?;
    if st.restore_baremetal {
        return None;
    }
    st.restore_baremetal = true;
    st.restore_baremetal_disk = None;
    Some(reason)
}

/// `E`: toggle bare-metal mode (stage g). Bare-metal restores a WHOLE
/// disk — provision (GPT + filesystems + subvols) → content → boot —
/// via `keel restore --native --baremetal <DISK>`. In a live/rescue
/// environment the mode was already FORCED at day load (see
/// [`force_baremetal_if_live`]); this toggle remains the override both
/// ways (live → E turns it OFF for hermetic/CLI-style walks; installed →
/// E opts in). Toggling clears the picked disk (the flow restarts at the
/// picker).
pub(crate) fn restore_toggle_baremetal(st: &mut State) {
    if st.restore_running {
        st.msg = "restore already running — Ctrl+C (or q) twice to interrupt".into();
        return;
    }
    if st.restore_baremetal {
        st.restore_baremetal = false;
        st.restore_baremetal_disk = None;
        st.msg = "bare-metal mode OFF — normal restore (targets = live paths)".into();
        return;
    }
    st.restore_baremetal = true;
    st.restore_baremetal_disk = None;
    if let Some(reason) = disks::live_env_reason() {
        st.msg = format!(
            "bare-metal mode ON — live environment ({reason}); press Enter to pick the target disk"
        );
    } else {
        st.msg = "bare-metal mode ON — press Enter to pick the target disk (it will be WIPED)".into();
    }
}

/// `t`: open the target-path prompt for the source under the cursor,
/// prefilled with the effective target (override else captured path).
pub(crate) fn restore_begin_target_edit(st: &mut State) {
    if st.restore_baremetal {
        st.msg =
            "bare-metal mode: targets are the FRESH disk mounts — no target editing".into();
        return;
    }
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

/// space/x: on a METHOD row — RADIO pick: make that method the source's
/// active one (only restorable methods can be picked; the old `m` cycle
/// key is retired — ③). On a SOURCE row — flip the source's inclusion.
/// Bare-metal and sources without a restorable method refuse — there is
/// nothing to include.
pub(crate) fn restore_toggle(st: &mut State) {
    let Some(rd) = st.restore.as_mut() else { return; };
    // Method row first: the radio pick.
    if let Some((idx, engine)) = rd.method_at_sel() {
        if rd.day.sources[idx].bare_metal {
            st.msg =
                "bare-metal (gpt/efi) — the bare-metal pipeline places it from the capture (fixed)"
                    .into();
            return;
        }
        let restorable = rd
            .day
            .sources[idx]
            .methods
            .iter()
            .find(|m| m.engine == engine)
            .map(|m| m.restorable())
            .unwrap_or(false);
        if !restorable {
            st.msg = format!(
                "'{engine}' is not restorable — the method failed or its payload is gone"
            );
            return;
        }
        if rd.srcs[idx].method == engine {
            st.msg = format!("'{engine}' is already the active method");
            return;
        }
        rd.srcs[idx].method = engine.clone();
        st.msg = format!("method: {engine}");
        clamp_sel(rd);
        return;
    }
    let Some(idx) = rd.source_at_sel() else {
        st.msg = "move the cursor onto a source row first".into();
        return;
    };
    let src = &rd.day.sources[idx];
    if src.bare_metal {
        st.msg = if st.restore_baremetal {
            format!(
                "'{}' is bare-metal (gpt/efi) — the bare-metal pipeline places it from the capture (fixed)",
                src.name
            )
        } else {
            format!(
                "'{}' is bare-metal (gpt/efi) — RESTORE.sh territory, nothing to restore here",
                src.name
            )
        };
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

pub(crate) fn render_restore(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    // Kyo 16:30: restore mode is SELF-CONTAINED — the shared log tab is
    // out of the restore scope, so a live restore run grows an output
    // strip at the bottom of THIS tab. The full log still lands in
    // keel-restore-run.log (named in the strip title).
    let strip_h = if st.running && st.log_restore {
        (10).min(area.height.saturating_sub(6))
    } else {
        0
    };
    let (main_area, strip_area) = if strip_h > 0 {
        let c = ratatui::layout::Layout::default()
            .direction(ratatui::layout::Direction::Vertical)
            .constraints([
                ratatui::layout::Constraint::Min(0),
                ratatui::layout::Constraint::Length(strip_h),
            ])
            .split(area);
        (c[0], Some(c[1]))
    } else {
        (area, None)
    };

    // No day loaded (or the day-less placeholder) → guidance panel
    // (inc ④: the "connect + mount" screen when discovery came up empty).
    let Some(rd) = st.restore.as_ref().filter(|rd| !rd.day.day_dir.as_os_str().is_empty()) else {
        render_restore_guidance(f, st, main_area);
        return;
    };

    let d = &rd.day;
    let restorable = d.sources.iter().filter(|s| s.restorable()).count();
    let bm_badge = if st.restore_baremetal {
        match &st.restore_baremetal_disk {
            Some(p) => format!("  ·  BARE-METAL → {} ", p.display()),
            None => "  ·  BARE-METAL (no disk picked — Enter) ".to_string(),
        }
    } else {
        String::new()
    };
    let title = format!(
        " restore — {}  ·  {}  ·  {}{}{}  ·  {} restorable ",
        d.day_dir.display(),
        d.host,
        d.completed_utc,
        if d.complete { "" } else { "  ·  INCOMPLETE DAY " },
        bm_badge,
        restorable,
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
                // Stage (g): in bare-metal mode the gpt/efi rows render
                // FIXED-included — the --baremetal pipeline places them
                // from the capture; the toggle refuses them.
                let fixed_in = src.bare_metal && st.restore_baremetal;
                let shown_in = *included || fixed_in;
                let box_ = if shown_in { "[x]" } else { "[ ]" };
                let target = match &stt.target {
                    Some(t) => format!("{}  (edited)", t.display()),
                    None => src.captured.clone(),
                };
                let note = if src.bare_metal {
                    if st.restore_baremetal {
                        "   — bare-metal (gpt/efi): placed by the pipeline (fixed)"
                    } else {
                        "   — bare-metal (gpt/efi): RESTORE.sh territory"
                    }
                } else if !src.restorable() {
                    "   — no restorable method (failed or payload pruned)"
                } else {
                    ""
                };
                let base = if shown_in {
                    Style::default()
                } else {
                    dim
                };
                vec![
                    Span::styled(format!(" {box_} "), base),
                    Span::styled(
                        format!("{} ", src.name),
                        if shown_in { base.add_modifier(Modifier::BOLD) } else { base },
                    ),
                    Span::styled(
                        format!("· {} · {} → {}", src.kind, src.category, target),
                        if shown_in {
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
                // ③: radio checkbox — space/x on the row picks it.
                let marker = if *active { "[x]" } else { "[ ]" };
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
                        format!("    {marker} "),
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

    // Capture the scroll offset BEFORE the mutable bar-split borrow.
    let scroll = rd.scroll;
    // Kyo 17:05: BUTTONS EVERYWHERE — the old text hint line becomes a
    // real button bar (the keys keep working in parallel; "Another day"
    // is a first-class button now). Row-level keys (↑↓/space/t) stay
    // keyboard-only, like every other list in the app.
    let btns = vec![
        buttons::BtnSpec::new("rst:back", "Back (ESC)", None),
        buttons::BtnSpec::new("rst:another", "Another day", Some('d')),
        buttons::BtnSpec::new("rst:browse", "Browse", Some('b')),
        buttons::BtnSpec::new("rst:bm", "Bare-metal", Some('E')),
        // Kyo 17:46: the start action is Enter — the button must say so
        // (`key: Option<char>` can't express Enter → the literal hint).
        buttons::BtnSpec::new("rst:start", "Start restore", None).with_hint(" (enter)"),
    ];
    let (rows_area, _bar_area) = split_off_button_bar(f, st, main_area, &btns);

    let inner_h = (rows_area.height as usize).saturating_sub(4);
    let n = lines.len();
    let offset = scroll
        .min(n.saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
            .wrap(ratatui::widgets::Wrap { trim: false })
            .scroll((offset as u16, 0)),
        rows_area,
    );

    // The live tail (Kyo 16:30): the same event lines the log tab would
    // show, titled for the restore run + the log file that keeps
    // everything.
    if let Some(sa) = strip_area {
        let n = sa.height.saturating_sub(2) as usize;
        let tail: Vec<Line> = st
            .events
            .iter()
            .skip(st.events.len().saturating_sub(n))
            .cloned()
            .collect();
        f.render_widget(
            Paragraph::new(tail)
                .block(
                    Block::default()
                        .borders(ratatui::widgets::Borders::ALL)
                        .title(" restore — live run output · full log: keel-restore-run.log "),
                )
                .wrap(ratatui::widgets::Wrap { trim: false }),
            sa,
        );
    }
}

/// Split `area` into [content][button bar]: computes the bar's wrapped
/// height from the button widths (the planview idiom), carves the bar off
/// the bottom (clamped so at least 4 rows stay for content), draws the
/// bar and registers its hits. Returns (content_area, bar_area) — the bar
/// area is empty when the terminal is too short for one.
fn split_off_button_bar(
    f: &mut Frame,
    st: &mut State,
    area: ratatui::layout::Rect,
    btns: &[buttons::BtnSpec],
) -> (ratatui::layout::Rect, ratatui::layout::Rect) {
    let widths: Vec<u16> = btns
        .iter()
        .map(|b| buttons::button_width(&b.text()))
        .collect();
    let bar_rows = buttons::wrap_buttons(&widths, area.width).len().max(1);
    let bar_h = ((bar_rows as u16) * 3 + bar_rows.saturating_sub(1) as u16)
        .min(area.height.saturating_sub(4));
    if bar_h < 3 {
        return (area, ratatui::layout::Rect::default());
    }
    let c = ratatui::layout::Layout::default()
        .direction(ratatui::layout::Direction::Vertical)
        .constraints([
            ratatui::layout::Constraint::Min(0),
            ratatui::layout::Constraint::Length(bar_h),
        ])
        .split(area);
    let pressed = st.hits.pressed.clone();
    let hover = st.hits.hover.clone();
    buttons::draw_button_bar(f, &mut st.hits, c[1], btns, pressed.as_deref(), hover.as_deref());
    (c[0], c[1])
}

/// Guidance panel — no day loaded yet (inc ④: day-first restore). Two
/// faces: the friendly "connect + mount the backup source" screen when
/// discovery ran and found nothing, and the resume screen when the picker
/// or prompt was closed without a selection. Kyo 17:05: the panel's
/// actions ([r]/[d]) are REAL BUTTONS below it, not just text.
fn render_restore_guidance(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    let title = if st.restore_no_source {
        " restore — no backup source found "
    } else {
        " restore — pick a backup day "
    };
    let mut lines = Vec::new();
    if st.restore_no_source {
        lines.push(Line::styled(
            "   No backup source found — keel searched every mounted device",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            "   (and auto-mounted backup partitions, when root) for keel backup days.",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "   To continue:",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::from(Span::styled(
            "     1.  connect the backup drive (SSD / HDD / USB) or the rescue medium",
            Style::default(),
        )));
        lines.push(Line::from(Span::styled(
            "     2.  [r]  search again — keel re-runs discovery (auto-mounts as root)",
            Style::default().fg(Color::Green),
        )));
        lines.push(Line::from(Span::styled(
            "     3.  [d]  or type a day dir / backup root manually",
            Style::default().fg(Color::Green),
        )));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "   (a day dir is what `keel run` wrote under the destination — or a",
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::styled(
            "    copied one from a rescue medium)",
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        lines.push(Line::styled(
            "   No backup day loaded yet — pick a day to browse a day dir for",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            "   a NATIVE restore.",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "   [r]  search for backup roots again (mounted probe + auto-mount)",
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::styled(
            "   [d]  or type a day dir / backup root manually",
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "   (a day dir is what `keel run` wrote under the destination — or a",
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::styled(
            "    copied one from a rescue medium)",
            Style::default().fg(Color::DarkGray),
        ));
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        "   CLI equivalent: keel restore --discover · keel restore --day <dir> --native",
        Style::default().fg(Color::DarkGray),
    ));
    // The panel's actions as buttons (Kyo 17:05) — below the panel,
    // planview idiom.
    let btns = vec![
        buttons::BtnSpec::new("rst:back", "Back (ESC)", None),
        buttons::BtnSpec::new("rst:find", "Search again", Some('r')),
        buttons::BtnSpec::new("rst:day", "Type a path", Some('d')),
    ];
    let (panel_area, _bar) = split_off_button_bar(f, st, area, &btns);
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
            .wrap(ratatui::widgets::Wrap { trim: false }),
        panel_area,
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
    // The hint wraps (Kyo 2026-12-17: nothing gets cut off) and the box
    // sizes itself to it.
    let hint = match p.purpose {
        RestorePurpose::DayDir => "a day dir (holds manifest.yaml) — or a backup root, which gets scanned for day dirs; ~ expands to $HOME",
        RestorePurpose::Target(_) => {
            "empty input resets to the captured path — ~ expands to $HOME"
        }
        RestorePurpose::Erase => {
            "type the word ERASE in capital letters — anything else keeps the prompt open (the disk is NOT touched yet)"
        }
    };
    let hint_l = crate::tui::render::hint_lines_white(hint, w);
    let h = (hint_l.len() as u16 + 5)
        .min(area.height.saturating_sub(2))
        .max(7);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let verb = match p.purpose {
        RestorePurpose::DayDir => "Enter loads the day (or scans a root) · Esc keeps the current day",
        RestorePurpose::Target(_) => "Enter sets the override · empty resets · Esc keeps",
        RestorePurpose::Erase => "Enter arms the wipe (exact word ERASE) · Esc cancels",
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

    lines.extend(hint_l);

    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(format!(" {} ", p.title))
            .border_style(Style::default().fg(Color::Yellow)),
        lines,
        true,
        (0, 0),
    );
}

// ---- 8e.2: execution — confirm overlay + selection handoff -------------------

/// The confirm overlay's content. `included`: (name, engine, target) of
/// every selected source — the user consents to exactly this list. `skipped`:
/// (name, engine, reason) triples `prepare` refused because the target
/// isn't writable for the current uid (Kyo's root-skip requirement: warn
/// BEFORE consent). `offer_root`: skips exist AND we're not root — `[s]`
/// (start without root) is on the table. `sudo_note`: not root AND a borg
/// source is in the selection — elevating via `sudo --` strips
/// BORG_PASSPHRASE unless the sudoers keeps it, so the elevated run may
/// fail the borg step (the note names the `[s]` escape hatch).
#[derive(Debug, Clone)]
pub(crate) struct RestoreConfirm {
    pub(crate) included: Vec<(String, String, String)>,
    pub(crate) skipped: Vec<(String, String, String)>,
    pub(crate) offer_root: bool,
    pub(crate) sudo_note: bool,
    /// Stage (g): bare-metal flow — the render shows the wipe warning and
    /// `[s]` (run without root) is refused: the wipe NEEDS root.
    pub(crate) baremetal: bool,
}

/// What one confirm-overlay keypress decided. Spawning/elevation is
/// run.rs's job (it owns `shared` + `LoopAction`) — this is the pure
/// state decision.
pub(crate) enum ConfirmKeyResult {
    /// `[y]` with root on the table: run.rs writes the selection file,
    /// stashes `pending_restore_elevated` and leaves for `sudo -v`.
    Elevate,
    /// Start now (unprivileged): run.rs writes the selection file and
    /// spawns the child.
    Spawn,
    /// Overlay stays (or was cleared by a cancel — run.rs continues).
    Stay,
}

/// One keypress on the open confirm overlay (8e.2).
///
/// * `[y]` → Elevate when root is on the table, Spawn otherwise
/// * `[s]` → Spawn, but ONLY when root is on the table (otherwise a
///   message — there is no "root" to run without)
/// * `[n]`/Esc → cancel: overlay cleared, "nothing was restored" (the
///   consent-abort exit-0 principle — prepare only probed/created dirs)
pub(crate) fn restore_confirm_key(st: &mut State, key: KeyCode) -> ConfirmKeyResult {
    let offer_root = st
        .restore_confirm
        .as_ref()
        .map(|c| c.offer_root)
        .unwrap_or(false);
    match key {
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            if offer_root {
                ConfirmKeyResult::Elevate
            } else {
                ConfirmKeyResult::Spawn
            }
        }
        KeyCode::Char('s') | KeyCode::Char('S') => {
            if offer_root {
                if st
                    .restore_confirm
                    .as_ref()
                    .map(|c| c.baremetal)
                    .unwrap_or(false)
                {
                    st.msg = "a bare-metal restore NEEDS root (the wipe is root-only) — [y] elevate · [n] cancel".into();
                    ConfirmKeyResult::Stay
                } else {
                    ConfirmKeyResult::Spawn
                }
            } else {
                st.msg = "no root option here — [y] start, [n] cancel".into();
                ConfirmKeyResult::Stay
            }
        }
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
            st.restore_confirm = None;
            st.msg = "restore cancelled — nothing was restored".into();
            ConfirmKeyResult::Stay
        }
        _ => {
            st.msg = "confirm open — see the overlay (y / s / n)".into();
            ConfirmKeyResult::Stay
        }
    }
}

/// The selection the child gets: one entry per INCLUDED source — its
/// active method + target override (None = the captured path).
///
/// Stage (g), `baremetal = true`: gpt/efi sources are DROPPED (the
/// --baremetal pipeline places them from the capture — they are not
/// selection entries) and every entry carries `target: None` — a
/// captured/live-system target path would break the re-pointing onto
/// the fresh disk mounts (the CLI re-derives targets from the capture).
pub(crate) fn selection_from_day(rd: &RestoreDay, baremetal: bool) -> Vec<SelectedSource> {
    rd.day
        .sources
        .iter()
        .enumerate()
        .filter(|(i, s)| rd.srcs[*i].included && !(baremetal && s.bare_metal))
        .map(|(i, s)| SelectedSource {
            name: s.name.clone(),
            method: rd.srcs[i].method.clone(),
            target: if baremetal {
                None
            } else {
                rd.srcs[i].target.clone()
            },
        })
        .collect()
}

/// What the spawn needs from the state: the day dir + the selection
/// entries. The selection FILE is written at spawn time (one-shot handoff
/// — the child reads it once and deletes it).
pub(crate) fn restore_spawn_inputs(st: &State) -> Option<(PathBuf, Vec<SelectedSource>)> {
    let rd = st.restore.as_ref()?;
    let day_dir = if rd.day.day_dir.as_os_str().is_empty() {
        st.last_restore_day.clone()? // prompt-only state: no day loaded yet
    } else {
        rd.day.day_dir.clone()
    };
    Some((day_dir, selection_from_day(rd, st.restore_baremetal)))
}

/// Write the selection handoff file (JSON) for the child: temp dir, unique
/// name (pid + nanoseconds), pretty-printed — if the child fails to parse
/// it, the error names the path and the file stays for inspection (the
/// child only deletes it AFTER a successful parse).
pub(crate) fn write_selection_file(sources: Vec<SelectedSource>) -> anyhow::Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir()
        .join(format!("keel-restore-sel-{}-{nanos}.json", std::process::id()));
    let json = serde_json::to_string_pretty(&SelectionFile { sources })?;
    std::fs::write(&path, json).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// `Enter` on the restore tab (8e.2): prepare the selection and open the
/// confirm overlay. `prepare` probes every target as the CURRENT uid (side
/// effect: it creates the target dirs — same as the CLI path); its skip
/// list is what the overlay shows, so the user consents knowing exactly
/// what runs and what gets skipped for lack of root (Kyo, 2026-12-15).
pub(crate) fn restore_begin_confirm(st: &mut State) {
    if st.restore_running {
        st.msg = "restore already running — Ctrl+C (or q) twice to interrupt".into();
        return;
    }
    let Some(rd) = st.restore.clone() else {
        st.msg = "no day loaded — press d for the day-dir prompt".into();
        return;
    };
    let sel = selection_from_day(&rd, st.restore_baremetal);
    if sel.is_empty() {
        st.msg = "nothing selected — include at least one source (space)".into();
        return;
    }
    // Stage (g): bare-metal flow — the targets are the FRESH disk mounts,
    // so `exec::prepare` probing LIVE paths would be meaningless (the dirs
    // do not exist yet; the wipe creates them). The confirm shows the plan
    // + the wipe warning; root is ALWAYS required (the CLI validates the
    // selection again before the wipe — belt and braces).
    if st.restore_baremetal {
        let disk = st
            .restore_baremetal_disk
            .clone()
            .unwrap_or_else(|| PathBuf::from("<no disk picked>"));
        let sudo_note = sel.iter().any(|s| s.method == "borg");
        st.restore_confirm = Some(RestoreConfirm {
            included: sel
                .iter()
                .map(|s| {
                    let captured = rd
                        .day
                        .sources
                        .iter()
                        .find(|x| x.name == s.name)
                        .map(|x| x.captured.clone())
                        .unwrap_or_else(|| "?".to_string());
                    (s.name.clone(), s.method.clone(), format!("{disk:?} → {captured}"))
                })
                .collect(),
            skipped: vec![],
            offer_root: !st.is_root,
            sudo_note,
            baremetal: true,
        });
        st.msg = format!(
            "confirm the BARE-METAL restore — {disk:?} WILL BE WIPED — [y] elevate · [n] cancel"
        );
        return;
    }
    let opts = NativeOpts {
        selection: Some(sel.clone()),
        ..NativeOpts::default()
    };
    match exec::prepare(&rd.day, &opts) {
        Ok(prepared) => {
            let skipped: Vec<(String, String, String)> = prepared
                .skipped()
                .iter()
                .map(|s| (s.name.clone(), s.engine.clone(), s.reason.clone()))
                .collect();
            let offer_root = !st.is_root && !skipped.is_empty();
            let sudo_note = !st.is_root && sel.iter().any(|s| s.method == "borg");
            st.restore_confirm = Some(RestoreConfirm {
                included: sel
                    .iter()
                    .map(|s| {
                        let target = s
                            .target
                            .as_ref()
                            .map(|t| t.display().to_string())
                            .or_else(|| {
                                rd.day
                                    .sources
                                    .iter()
                                    .find(|x| x.name == s.name)
                                    .map(|x| x.captured.clone())
                            })
                            .unwrap_or_else(|| "?".to_string());
                        (s.name.clone(), s.method.clone(), target)
                    })
                    .collect(),
                skipped,
                offer_root,
                sudo_note,
                baremetal: false,
            });
            st.msg = if offer_root {
                "confirm the restore — [y] elevate · [s] run without root · [n] cancel".into()
            } else {
                "confirm the restore — [y] start · [n] cancel".into()
            };
        }
        Err(e) => st.msg = format!("{e:#}"),
    }
}

/// The confirm overlay (8e.2) — centered CONTENT-SIZED box (house pattern:
/// a full-area box does NOT erase what's underneath — ratatui gotcha).
/// Shows exactly what will run, what `prepare` would SKIP for lack of
/// root, and the keys.
pub(crate) fn render_restore_confirm(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(c) = st.restore_confirm.as_ref() else { return; };
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::raw("")));
    if c.baremetal {
        let red = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
        lines.push(Line::styled(
            " ⚠ BARE-METAL RESTORE — the target disk will be WIPED:",
            red,
        ));
        lines.push(Line::styled(
            "   GPT + filesystems + subvols re-provisioned from the capture,",
            red,
        ));
        lines.push(Line::styled(
            "   then the content restored. Everything on it is GONE.",
            red,
        ));
        lines.push(Line::from(Span::raw("")));
    }
    lines.push(Line::styled(
        format!(" will restore {} source(s):", c.included.len()),
        Style::default().fg(Color::White),
    ));
    for (name, engine, target) in &c.included {
        lines.push(Line::styled(
            format!("   ✔ {name} [{engine}] → {target}"),
            Style::default().fg(Color::Green),
        ));
    }
    if !c.skipped.is_empty() {
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            format!(
                " ⚠ {} source(s) will be SKIPPED (target not writable as you):",
                c.skipped.len()
            ),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
        for (name, engine, reason) in &c.skipped {
            lines.push(Line::styled(
                format!("   ⊘ {name} [{engine}] — {reason}"),
                Style::default().fg(Color::Yellow),
            ));
        }
    }
    lines.push(Line::from(Span::raw("")));
    if c.offer_root {
        lines.push(Line::styled(
            " [y] elevate (sudo) + run everything",
            Style::default().fg(Color::Cyan),
        ));
        lines.push(Line::styled(
            " [s] run without root (skips stay skipped)",
            Style::default().fg(Color::Cyan),
        ));
    } else {
        lines.push(Line::styled(
            " [y] start",
            Style::default().fg(Color::Cyan),
        ));
    }
    lines.push(Line::styled(
        " [n] cancel — nothing was restored",
        Style::default().fg(Color::Cyan),
    ));
    if c.sudo_note {
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            " note: sudo strips BORG_PASSPHRASE unless your sudoers keeps it —",
            Style::default().fg(Color::White),
        ));
        lines.push(Line::styled(
            "       the borg source may fail elevated; [s] avoids sudo entirely",
            Style::default().fg(Color::White),
        ));
    }
    // Size the box to the content (width capped, height clamped to the
    // area), centered — same idiom as the name/restore prompts.
    let content_w = lines.iter().map(|l| l.width()).max().unwrap_or(40).max(40);
    let w = area.width.saturating_sub(4).min(content_w as u16 + 4).clamp(40, 110);
    let h = (lines.len() as u16 + 2)
        .min(area.height.saturating_sub(2))
        .max(5);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(" confirm restore ")
            .border_style(Style::default().fg(Color::Yellow)),
        lines,
        true,
        (0, 0),
    );
}

#[cfg(test)]
mod tests;