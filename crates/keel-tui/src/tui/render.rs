//! The root `render` — one frame: status bar, tab bar, the tab content
//! (+ every overlay on top), progress bars, status message. Split
//! 2026-12-21 (1027 → ~360): the caps/bars, the log view and the
//! text helpers moved to submodules and are re-exported so every
//! `crate::tui::render::*` call site keeps working.

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use crate::tui::modals::{render_field_editor, render_name_prompt, render_picker, render_switcher};
use crate::tui::state::{State, TABS};

mod helpers;
mod log;
mod panels;

pub(crate) use helpers::{hint_lines, hint_lines_white, wrap};
pub(crate) use log::{render_log, wrapped_rows};
pub(crate) use panels::{render_bars, render_caps};

/// Status-message tone (#7b): the message inherits the run outcome —
/// red after a failed run, green after a clean one, plain bold otherwise
/// (e.g. while running, or for profile-edit messages).
pub(crate) fn msg_style(running: bool, run_done: Option<bool>) -> Style {
    let fg = match (running, run_done) {
        (false, Some(false)) => Color::Red,
        (false, Some(true)) => Color::Green,
        _ => Color::Reset,
    };
    Style::default().fg(fg).add_modifier(Modifier::BOLD)
}

pub(crate) fn render(f: &mut Frame, st: &mut State) {
    // Rebuild the per-frame hit registry: buttons + rows are re-registered
    // by every list/bar renderer below. Pressed/hover survive — they are
    // INPUT state (the held button must stay sunk across frames), not frame
    // geometry.
    st.hits.btns.clear();
    st.hits.rows.clear();
    st.hits.overlay_rects.clear();

    // TUI rework 2026-12-21 (Kyo 14:14 field report): with the greeting
    // menu open the screen behind it must be EMPTY — we don't know what
    // the user will pick yet, so no tabs/content/footer bleed through.
    // The menu (and any dialog over it) IS the whole screen.
    if st.menu.is_some() {
        f.render_widget(Clear, f.area());
        crate::tui::menu::render_menu(f, st, f.area());
        if st.dialog.is_some() {
            crate::tui::dialogs::render_dialog(f, st, f.area());
        }
        return;
    }

    // Kyo 14:14: only the tabs RELEVANT to the menu selection show — the
    // bar renders the scope's tabs; `st.tab` stays an absolute index.
    let vis = crate::tui::state::scope_tabs(st.tab_scope);
    // Kyo 16:30: a single-tab scope (restore/browse) shows NO tab bar at
    // all — the flow is self-contained (run output streams into the
    // restore tab's live strip + the log file). The status bar stays as
    // the identity/run-state strip.
    let tabs_h = u16::from(vis.len() > 1);
    let labels: Vec<&str> = vis.iter().map(|&i| TABS[i]).collect();
    let sel_pos = vis.iter().position(|&i| i == st.tab).unwrap_or(0);
    // Status messages (picker stamp, save results, errors) get their own
    // line on EVERY tab — they used to render only inside the backup panel,
    // so stamping the destination from the plan tab showed nothing
    // (Kyo, 2026-12-13: "I thought it would show the mount point").
    let msg_h = u16::from(!st.msg.is_empty());
    // Two-tier progress bars (keel #9): one line per streaming source plus
    // the run-total line at the bottom — visible on EVERY tab while a run is
    // going (or while bars linger), zero height otherwise so the tabs keep
    // the full screen at rest. Bounded at 12 lines: more active sources than
    // that is pathological, and the tab content must not collapse.
    let bars_h = if st.running || !st.bars.is_empty() {
        (st.bars.len().saturating_add(1)).min(12) as u16
    } else {
        0
    };
    // Kyo 16:37: the STATUS bar is the first row now, the (beveled) tab
    // bar sits directly below it, then the content. Kyo 15:57 had already
    // pulled the status up; the swap puts the identity strip on top and
    // the tabs against the content they switch.
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),      // status bar (Kyo 16:37: FIRST)
            Constraint::Length(tabs_h), // beveled tab bar (0 = single-tab scope: hidden)
            Constraint::Min(8),         // content (+ every overlay)
            Constraint::Length(bars_h),
            Constraint::Length(msg_h),
        ])
        .split(f.area());

    if tabs_h > 0 {
        render_tab_bar(f, st, chunks[1], &labels, sel_pos);
    }

    // #05 (Kyo): the profile tab is gone — 4 tabs now (capabilities,
    // plan, backup, restore); profile editing lives in the `e` field editor
    // and the plan tab shows the profile's effects.
    match st.tab {
        0 => render_caps(f, st, chunks[2]),
        1 => crate::tui::planview::render_plan_view(f, st, chunks[2]),
        2 => render_log(f, st, chunks[2]),
        3 => crate::tui::restoretab::render_restore(f, st, chunks[2]),
        _ => {}
    }

    if bars_h > 0 {
        render_bars(f, st, chunks[3]);
    }

    if msg_h > 0 {
        let w = chunks[4].width.saturating_sub(3) as usize;
        let text: String = st.msg.chars().take(w).collect();
        f.render_widget(
            Paragraph::new(Line::styled(
                format!("   {text}"),
                msg_style(st.running, st.run_done),
            )),
            chunks[4],
        );
    }

    if st.picker.is_some() {
        render_picker(f, st, chunks[2]);
    }

    if st.switcher.is_some() {
        render_switcher(f, st, chunks[2]);
    }

    // Field editor: on top of the picker/switcher family. The NAME PROMPT
    // moved further down (after the offline picker) — it can open while
    // the field editor is still up (save-as from the editor asks for a
    // name) AND, defensively, must never sit under a later-drawn overlay
    // (Kyo 12-22: a click-through opened it under the source picker, so it
    // rendered blind — the picker draws after this block).
    if st.field_editor.is_some() {
        render_field_editor(f, st, chunks[2]);
    }

    if st.restore_prompt.is_some() {
        crate::tui::restoretab::render_restore_prompt(f, st, chunks[2]);
    }

    // P9: the day-scan picker (backup-root scan results) — sits with the
    // prompt layer; only one of the two is ever open.
    if st.restore_scan.is_some() {
        crate::tui::restoretab::scanpicker::render_scan_picker(f, st, chunks[2]);
    }

    // Stage (g): the bare-metal disk picker — same layer family; it only
    // ever opens from the restore tab's Enter in bare-metal mode.
    if st.restore_disks.is_some() {
        crate::tui::restoretab::disks::render_disk_picker(f, st, chunks[2]);
    }

    // P8 8e.2: the restore confirm overlay (what will run / what gets
    // skipped for lack of root / y·s·n keys) — on top of the prompt.
    if st.restore_confirm.is_some() {
        crate::tui::restoretab::render_restore_confirm(f, st, chunks[2]);
    }

    // Bug 3b1e608-2: the offline source picker — on top of the confirm
    // overlay (it only ever opens FROM the confirm in a live env).
    if st.offline_picker.is_some() {
        crate::tui::offline::render_offline_picker(f, st, chunks[2]);
    }

    // Name prompt on top of EVERY overlay above (field editor, pickers,
    // confirm, offline picker) — it must never render blind under one
    // (Kyo 12-22). The click-through that could open it under the source
    // picker is now swallowed by the overlay-rect guard in mouse.rs.
    if st.name_prompt.is_some() {
        render_name_prompt(f, st, chunks[2]);
    }

    // TUI rework 2026-12-21: the generic dialog sits on TOP of everything
    // (the menu early-returns above — this is the dialog-over-mode-screen
    // path).
    if st.dialog.is_some() {
        crate::tui::dialogs::render_dialog(f, st, f.area());
    }

    // P8 8e.3: the borg browse overlay (drillable FUSE-mount listing) —
    // topmost layer; its key block in `run.rs` owns q/Esc/^C so closing
    // always unmounts.
    if st.browse.is_some() {
        crate::tui::restoretab::browse::render_browse(f, st, chunks[2]);
    }

    // Kyo 17:20 (lab-pc live-USB test): the status bar must NOT show the
    // backup-PLAN profile in restore mode — a restore reads from the
    // backup medium, the plan is irrelevant there. In restore scope the
    // bar names the RESTORE context instead (the loaded day, or that no
    // day is loaded yet).
    let run_s = if st.running {
        " RUNNING… "
    } else if let Some(d) = st.run_done {
        if d { " DONE " } else { " FAILED " }
    } else {
        ""
    };
    let status = if st.tab_scope == crate::tui::state::TabScope::Restore {
        let day_s = match st.restore.as_ref().filter(|rd| !rd.day.day_dir.as_os_str().is_empty()) {
            Some(rd) => format!("day: {}", rd.day.day_dir.display()),
            None => "no backup day loaded".to_string(),
        };
        format!(
            " keel {}  ·  restore  ·  {day_s}{run_s} ",
            env!("CARGO_PKG_VERSION")
        )
    } else {
        let profile_s = match &st.profile {
            Some((pp, p)) => format!("{} ({})", p.name, pp.display()),
            None => "— no profile —".to_string(),
        };
        // Kyo 2026-12-19: the badge follows the quit guard — UNSAVED means
        // unsaved USER EDITS. A seeded-but-untouched profile (regenerates from
        // detection) shows nothing: nothing to save, nothing to nag about.
        let dirty = if st.profile_dirty && st.profile_edited { " · UNSAVED " } else { "" };
        // Kyo 15:13: the key legend is GONE from the status bar — every key
        // is a button now (with its key hint on the button itself); the bar
        // keeps only the identity + profile + run state.
        format!(
            " keel {}  ·  profile: {profile_s}{run_s}{dirty} ",
            env!("CARGO_PKG_VERSION")
        )
    };
    let status_line = Paragraph::new(Line::from(vec![Span::styled(
        status,
        Style::default().fg(Color::White).bg(Color::Black).add_modifier(Modifier::BOLD),
    )]))
    .style(Style::default().bg(Color::DarkGray).fg(Color::White));
    // Kyo 16:37: rendered LAST but placed at the TOP (chunks[0]) — the
    // status bar is the FIRST row, the tab bar below it.
    f.render_widget(status_line, chunks[0]);
}

/// One row of tab plaques (Kyo 16:37 wanted them "more like tabs").
/// Glyph shoulders went through three rounds and died (Kyo 16:54): the
/// ▙▟ blocks rendered backward and the ◤◥ triangles NOT full-height on
/// his terminal — no decorative glyph is font-safe enough, so the tabs
/// are plain padded labels now. The PALETTE carries the look (Kyo 16:54:
/// "the new colors are nice"): every tab is white on an EXPLICIT black bg
/// (the status bar's black-plaque idiom — Kyo 16:42: DarkGray-on-Reset
/// vanished on his terminal); the selected tab takes the house highlight
/// (cyan bg + black bold). One space between tabs.
///
/// Also registers the per-tab mouse hits — the geometry is ours now, no
/// more mirroring ratatui's Tabs layout. Hits only exist while no
/// modal/overlay is up (clicking through a dialog must never switch
/// tabs).
fn render_tab_bar(f: &mut Frame, st: &mut State, area: Rect, labels: &[&str], sel: usize) {
    if area.is_empty() {
        return;
    }
    // The bar owns its row (transparency rule — no bleed-through).
    f.render_widget(Clear, area);
    let hi = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::White).bg(Color::Black);
    let mut x = area.x;
    for (i, label) in labels.iter().enumerate() {
        if i > 0 {
            x += 1; // one space between tabs
        }
        let seg_w = label.chars().count() as u16; // labels carry their own padding
        let w = seg_w.min(area.right().saturating_sub(x));
        if w < 4 {
            break; // no room for even a character + padding
        }
        let style = if i == sel { hi } else { dim };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!("{label}"),
                style,
            ))),
            Rect {
                x,
                y: area.y,
                width: w,
                height: 1,
            },
        );
        if !overlays_open(st) {
            crate::tui::mouse::register(
                &mut st.hits,
                crate::tui::buttons::RowKind::Tab,
                i,
                Rect {
                    x,
                    y: area.y,
                    width: w,
                    height: 1,
                },
            );
        }
        x += seg_w;
    }
}

/// True while any modal/overlay owns the screen — the tab bar's mouse hits
/// must not exist then (clicking through a dialog must not switch tabs),
/// and `rst:` button commands must not fire underneath (Kyo 17:05).
pub(crate) fn overlays_open(st: &State) -> bool {
    st.dialog.is_some()
        || st.picker.is_some()
        || st.switcher.is_some()
        || st.field_editor.is_some()
        || st.name_prompt.is_some()
        || st.restore_prompt.is_some()
        || st.restore_scan.is_some()
        || st.restore_disks.is_some()
        || st.restore_confirm.is_some()
        || st.browse.is_some()
        || st.offline_picker.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::log::log_view_offset;

    /// Bottom-follow: content shorter than the view shows from the top
    /// (offset 0 — the old `n-1` pinned the LAST line to the window top
    /// with padding below, the 8e.2 smoke find); longer content shows the
    /// last full page, not a mid-slice.
    #[test]
    fn log_view_offset_follow_bottom() {
        assert_eq!(log_view_offset(usize::MAX, 10, 44), (0, 0));
        assert_eq!(log_view_offset(usize::MAX, 100, 44), (56, 56));
        assert_eq!(log_view_offset(usize::MAX, 44, 44), (0, 0));
        assert_eq!(log_view_offset(usize::MAX, 45, 44), (1, 1));
    }

    /// Manual scroll passes through below the bottom page and clamps at it.
    #[test]
    fn log_view_offset_manual_clamps_at_bottom() {
        assert_eq!(log_view_offset(10, 100, 44), (10, 56));
        assert_eq!(log_view_offset(56, 100, 44), (56, 56));
        assert_eq!(log_view_offset(99, 100, 44), (56, 56));
        assert_eq!(log_view_offset(5, 10, 44), (0, 0)); // short content: bottom=0, everything pinned visible
    }

    /// The core #7a bug: `plan::run` returned Err before emitting any event
    /// (e.g. the root check). The Err used to be dropped, leaving an EMPTY
    /// log under "run finished with errors ✘ — see log". Now the full
    /// context chain lands in the log, in red, and the status is FAILED.
    #[test]
    fn msg_style_tone_matches_run_outcome() {
        // #7b: status-message color tracks the run outcome.
        assert_eq!(msg_style(false, Some(false)).fg, Some(Color::Red));
        assert_eq!(msg_style(false, Some(true)).fg, Some(Color::Green));
        // running (or no run yet) stays plain bold.
        assert_eq!(msg_style(true, None).fg, Some(Color::Reset));
        assert_eq!(msg_style(false, None).fg, Some(Color::Reset));
        assert_eq!(msg_style(true, Some(true)).fg, Some(Color::Reset));
        // bold in every case.
        assert_eq!(msg_style(false, Some(false)).add_modifier, Modifier::BOLD);
    }

    /// Hint wrapping (Kyo 2026-12-17): hints word-wrap to the box inner
    /// width (never cut off) in white, and always yield at least one line.
    #[test]
    fn hint_lines_wraps_to_inner_width_and_never_empty() {
        let long = "profile-level KEY/VALUE secrets file — NOT per-method (borg reads its passphrase from it)";
        let lines = hint_lines_white(long, 60);
        assert!(lines.len() >= 2, "long hint must wrap, got {}", lines.len());
        for l in &lines {
            assert!(l.width() <= 58, "line exceeds inner width ({})", l.width());
            assert_eq!(l.style.fg, Some(Color::White));
        }
        // Empty text still yields exactly one (blank) line.
        assert_eq!(hint_lines_white("", 60).len(), 1);
        // A short hint stays on one line.
        assert_eq!(hint_lines_white("Enter keeps", 60).len(), 1);
    }

    /// Render-ORDER regression (Kyo 2026-12-18, lab-pc): saving an unnamed
    /// profile from the field editor opens the name prompt WHILE the editor
    /// is still up — the prompt must render ON TOP. The draw order used to
    /// put the editor last, burying the prompt underneath (Kyo typed the
    /// name blind and it "worked").
    #[test]
    fn name_prompt_renders_on_top_of_field_editor() {
        use crate::tui::field_editor::open_field_editor;
        use crate::tui::state::{NamePrompt, NamePurpose};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let dir = std::env::temp_dir().join(format!("keel-tui-zorder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            "name: ZORDertest\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n    name: rootfs\n",
        )
        .unwrap();
        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        // TUI rework 2026-12-21: the greeting menu is the root screen and
        // opens with State::new — close it so this test exercises the
        // editor/prompt z-order it was written for (the menu now covers
        // everything by design).
        st.menu = None;

        open_field_editor(&mut st);
        assert!(st.field_editor.is_some(), "editor must open with a profile loaded");
        // The save-as flow: the prompt opens, the editor stays underneath.
        st.name_prompt = Some(NamePrompt {
            title: "ZORDER-MARKER".into(),
            chars: Vec::new(),
            cursor: 0,
            purpose: NamePurpose::SaveAs,
        });

        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| render(f, &mut st)).unwrap();
        let buf = term.backend().buffer();
        let all: String = buf
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect::<Vec<_>>()
            .concat();
        assert!(
            all.contains("ZORDER-MARKER"),
            "the name prompt must be visible ON TOP of the open field editor"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Log-view geometry regression (Kyo field report 2026-12-19): the
    /// bordered Paragraph's content height is `area.height - 2` (the two
    /// border rows; the title rides the top border). The old -4
    /// (Phase-0 leftover) made follow-bottom scroll 2 rows early and left
    /// 2 phantom blank rows under the last line. Render 20 single-row
    /// events into a 12-row area: content rows are 1..=10, so with
    /// follow-bottom armed the LAST event (L19) must sit on buffer row 10
    /// — the last content row, directly above the bottom border.
    #[test]
    fn log_follow_bottom_last_line_sits_on_bottom_content_row() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use ratatui::text::{Line, Span};

        let mut st = State::new(None);
        st.log_scroll = usize::MAX; // follow-bottom armed
        for i in 0..20 {
            st.events.push(Line::from(Span::raw(format!("L{i:02}"))));
        }
        let mut term = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let area = ratatui::layout::Rect::new(0, 0, 60, 12);
        term.draw(|f| render_log(f, &mut st, area)).unwrap();
        let buf = term.backend().buffer();
        let content = buf.content();
        let row = |y: u16| -> String {
            content[y as usize * 60..(y as usize + 1) * 60]
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        // rows 1..=10 = content (20 events, view shows L10..L19)
        assert!(row(1).contains("L10"), "first visible event on top content row: {}", row(1));
        assert!(row(10).contains("L19"), "LAST event must sit on the bottom content row: {}", row(10));
        // …and nothing bleeds onto the bottom border row (11).
        assert!(!row(11).contains('L'), "bottom border row must stay clean: {}", row(11));
        // st.log_bottom feeds the Up-key step: bottom = 20 - 10 = 10.
        assert_eq!(st.log_bottom, 10);
    }

    /// Wrap math for the log tab's follow-bottom (Kyo 2026-12-17): a line
    /// wider than the content area occupies multiple display rows, and the
    /// scroll offset counts those rows.
    #[test]
    fn wrapped_rows_counts_display_rows() {
        let l = |s: &str| -> ratatui::text::Line<'static> {
            ratatui::text::Line::from(s.to_string())
        };
        assert_eq!(wrapped_rows(&l(""), 10), 1, "empty line = one row");
        assert_eq!(wrapped_rows(&l("0123456789"), 10), 1, "exact fit = one row");
        assert_eq!(wrapped_rows(&l("01234567890"), 10), 2);
        assert_eq!(wrapped_rows(&l("0123456789012"), 10), 2);
        assert_eq!(wrapped_rows(&l("012345678901234567890"), 10), 3);
        assert_eq!(wrapped_rows(&l("abc"), 0), 1, "degenerate width = one row");
    }

    /// Full-screen render helper (Kyo 15:57 regressions): the buffer as
    /// per-row symbol strings. The menu is cleared by design — same as the
    /// user sees after a menu pick.
    fn screen_rows(st: &mut State, w: u16, h: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        st.menu = None;
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render(f, st)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    /// Kyo 16:37: the STATUS bar is the first row, the (beveled) tab bar
    /// sits directly below it, content starts at row 2 — no gap.
    #[test]
    fn status_bar_first_tab_bar_below_it() {
        let mut st = State::new(None);
        let rows = screen_rows(&mut st, 120, 40);
        assert!(rows[0].contains("keel"), "row0 = status bar, got:\n{}", rows[0]);
        assert!(
            rows[1].contains("capabilities"),
            "row1 = tab bar, got:\n{}",
            rows[1]
        );
        assert!(
            !rows[2].trim().is_empty(),
            "row2 = content (no gap), got:\n{}",
            rows[2]
        );
    }

    /// Kyo 17:20 (lab-pc live-USB test): the status bar must NOT carry the
    /// backup-PLAN profile in restore mode — it names the restore context
    /// instead. Non-restore scopes keep the profile.
    #[test]
    fn status_bar_hides_the_profile_in_restore_mode() {
        let mut st = State::new(None);
        st.tab_scope = crate::tui::state::TabScope::Restore;
        let rows = screen_rows(&mut st, 120, 40);
        assert!(
            !rows[0].contains("profile:"),
            "restore status bar must not show the profile, got:\n{}",
            rows[0]
        );
        assert!(
            rows[0].contains("restore"),
            "restore status bar names the mode, got:\n{}",
            rows[0]
        );
        assert!(
            rows[0].contains("no backup day loaded"),
            "restore status bar names the day state, got:\n{}",
            rows[0]
        );
        // And outside restore scope the profile line is still there.
        let mut st2 = State::new(None);
        let rows2 = screen_rows(&mut st2, 120, 40);
        assert!(
            rows2[0].contains("profile:"),
            "non-restore status bar keeps the profile, got:\n{}",
            rows2[0]
        );
    }

    /// Kyo 16:54: plain padded labels (no glyph shoulders — none are
    /// font-safe on his terminal), but the palette stays: explicit black
    /// bg + white fg per tab, cyan bg + black bold on the selected one.
    #[test]
    fn selected_tab_is_highlighted() {
        use ratatui::backend::TestBackend;
        use ratatui::style::Color;
        use ratatui::Terminal;
        let mut st = State::new(None);
        st.menu = None; // st.tab defaults to 1 = plan+options
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term.draw(|f| render(f, &mut st)).unwrap();
        let buf = term.backend().buffer().clone();
        // Row 1 = tabs. Segment 0 " capabilities " = 14 cols at x=0,
        // one space, segment 1 " plan+options " starts at x=15.
        assert_eq!(buf[(1, 1)].symbol(), "c", "label starts after the pad");
        assert_eq!(buf[(16, 1)].symbol(), "p", "selected label starts at 16");
        assert_eq!(
            buf[(15, 1)].bg,
            Color::Cyan,
            "the selected tab is highlighted"
        );
        assert_eq!(
            buf[(0, 1)].bg,
            Color::Black,
            "unselected tabs carry an explicit black bg (Kyo 16:42)"
        );
        assert_eq!(
            buf[(1, 1)].fg,
            Color::White,
            "white labels on the black tab bg"
        );
    }

    /// Kyo 15:57: the tab bar answers the mouse — a click switches tab
    /// (the scoped hit index maps back through `scope_tabs`).
    #[test]
    fn tab_click_switches_tab() {
        let mut st = State::new(None);
        let _ = screen_rows(&mut st, 120, 40); // draws + registers the hits
        // Row 1 = the plaque bar: " capabilities " = 14 cols at x=0,
        // one space → " plan+options " at 15, one space → " backup "
        // at x=30 (8 cols).
        crate::tui::mouse::mouse_down(&mut st, 33, 1);
        assert_eq!(st.tab, 2, "click on the ' backup ' tab");
        crate::tui::mouse::mouse_down(&mut st, 3, 1);
        assert_eq!(st.tab, 0, "click on the first tab");
    }

    /// Kyo 15:57: with a dialog open the tab bar must NOT be clickable —
    /// no switching tabs through the modal.
    #[test]
    fn tabs_dead_while_dialog_open() {
        let mut st = State::new(None);
        crate::tui::dialogs::open(
            &mut st,
            crate::tui::dialogs::DialogState::confirm(
                "Quit?",
                &["A running backup will be aborted."],
                &[("Abort the backup", "abort"), ("Go back", "close")],
            ),
        );
        let _ = screen_rows(&mut st, 120, 40);
        assert!(
            !st.hits
                .rows
                .iter()
                .any(|r| r.kind == crate::tui::buttons::RowKind::Tab),
            "no tab hits may exist behind a dialog"
        );
        let before = st.tab;
        crate::tui::mouse::mouse_down(&mut st, 35, 1);
        assert_eq!(st.tab, before, "tab unchanged while the dialog is open");
    }

    /// Kyo 12-22 field report: "New" was clickable THROUGH the open offline
    /// source picker (the plan-view button bar sits below the centred
    /// picker, outside its rect) — the name prompt then opened BURIED under
    /// the picker and every later key/Enter went to the picker's key layer,
    /// so Mount fired with no profile and "nothing happened". The overlay
    /// rects must swallow clicks outside the picker; its own buttons stay
    /// clickable.
    #[test]
    fn offline_picker_blocks_click_through_to_background() {
        let mut st = State::new(None);
        st.menu = None; // the menu is the root screen — close it to reach the plan view
        st.tab = 1;
        st.offline_picker = Some(crate::tui::offline::OfflineSourcePicker {
            disks: vec![crate::tui::offline::disks::OfflineSource {
                disk: "sda".into(),
                model: String::new(),
                part: keel_core::restore::discover::MountCandidate {
                    dev: "/dev/sda2".into(),
                    name: "sda2".into(),
                    fstype: "ext4".into(),
                    label: String::new(),
                    size_bytes: 1000,
                },
            }],
            sel: 0,
            reason: "test".into(),
        });
        let _ = screen_rows(&mut st, 120, 40);
        // New is registered behind the picker — but its position lies
        // outside the picker rect, so the click must be swallowed.
        let new_rect = st
            .hits
            .btns
            .iter()
            .rev()
            .find(|b| b.cmd == "pv:new")
            .expect("New button registered")
            .rect;
        let (cx, cy) = (new_rect.x + 1, new_rect.y);
        assert!(
            st.hits.click_blocked(cx, cy),
            "New's position must sit outside the picker rect"
        );
        crate::tui::mouse::mouse_down(&mut st, cx, cy);
        assert!(
            st.name_prompt.is_none(),
            "New must not fire through the open picker"
        );
        // The picker's OWN buttons stay clickable (inside its rect).
        let mount_rect = st
            .hits
            .btns
            .iter()
            .rev()
            .find(|b| b.cmd == "off:mount")
            .expect("Mount button registered")
            .rect;
        let (mx, my) = (mount_rect.x + 1, mount_rect.y);
        assert!(!st.hits.click_blocked(mx, my), "Mount must stay clickable");
    }

    /// Kyo 12-22 (defensive z-order): with BOTH open (the click-through
    /// that could produce this is now swallowed, but state can still
    /// stack them), the name prompt must render ON TOP of the offline
    /// picker — its title must stay visible.
    #[test]
    fn name_prompt_renders_on_top_of_offline_picker() {
        let mut st = State::new(None);
        st.menu = None;
        st.tab = 1;
        st.offline_picker = Some(crate::tui::offline::OfflineSourcePicker {
            disks: vec![crate::tui::offline::disks::OfflineSource {
                disk: "sda".into(),
                model: String::new(),
                part: keel_core::restore::discover::MountCandidate {
                    dev: "/dev/sda2".into(),
                    name: "sda2".into(),
                    fstype: "ext4".into(),
                    label: String::new(),
                    size_bytes: 1000,
                },
            }],
            sel: 0,
            reason: "test".into(),
        });
        st.name_prompt = Some(crate::tui::state::NamePrompt {
            title: "ZORDER2-MARKER".into(),
            chars: Vec::new(),
            cursor: 0,
            purpose: crate::tui::state::NamePurpose::NewProfile,
        });
        let rows = screen_rows(&mut st, 120, 40);
        assert!(
            rows.iter().any(|r| r.contains("ZORDER2-MARKER")),
            "the name prompt's title must be visible on top of the picker"
        );
    }

    /// Kyo 15:57 field report: the save-warning's buttons rendered BELOW
    /// the bottom border (the frame-height formula forgot the choice rows
    /// and the bar's padding row). The buttons must sit INSIDE the frame.
    #[test]
    fn save_warning_buttons_fit_inside_frame() {
        let mut st = State::new(None);
        st.tab = 1;
        crate::tui::planview::pv_esc_guard(&mut st, "menu");
        let rows = screen_rows(&mut st, 120, 40);
        let title_y = rows
            .iter()
            .position(|r| r.contains("Unsaved profile changes"))
            .expect("dialog title row");
        let left_x = rows[title_y].chars().position(|c| c == '┌').expect("top-left corner");
        // First row below the title whose left corner is `└` = the dialog's
        // bottom border (the dialog draws OVER the content, so its own
        // corners win at that x).
        let bot_y = rows[title_y + 1..]
            .iter()
            .position(|r| r.chars().nth(left_x) == Some('└'))
            .map(|i| title_y + 1 + i)
            .expect("bottom border");
        // The LAST "Save changes" row is the button (the first is the
        // choice line with the ▸ marker).
        let btn_y = rows.iter().rposition(|r| r.contains("Save changes")).expect("button");
        assert!(
            title_y < btn_y && btn_y < bot_y,
            "button row {btn_y} must sit inside the frame ({title_y}..{bot_y})"
        );
    }

    /// Kyo 12-22 (guard extension): EVERY modal overlay must register a
    /// click-through guard rect — clicks outside an open modal must never
    /// reach buttons underneath (the "New" click-through was just the
    /// first instance). One pass walks every overlay family: each must
    /// register a rect, and the corner (0, 0) — always outside a centred
    /// box — must be swallowed.
    #[test]
    fn every_modal_overlay_registers_guard_rect() {
        use crate::tui::dialogs::DialogState;
        use crate::tui::field_editor::open_field_editor;
        use crate::tui::state::{Pick, Switch};

        let dir = std::env::temp_dir().join(format!("keel-tui-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            "name: GUARDtest\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n    name: rootfs\n",
        )
        .unwrap();

        // Each case: (label, open-the-overlay). A FRESH State per case so
        // nothing from the previous overlay leaks into the next.
        let cases: Vec<(&str, fn(&mut State))> = vec![
            ("dialog", |st| {
                st.dialog = Some(DialogState::confirm("GUARD", &["body"], &[("OK", "dlg:ok")]));
            }),
            ("destination picker", |st| {
                st.picker = Some(Pick { devices: vec![], sel: 0, scroll: 0 });
            }),
            ("profile switcher", |st| {
                st.switcher = Some(Switch { entries: vec![], sel: 0, scroll: 0 });
            }),
            ("field editor", |st| {
                open_field_editor(st);
            }),
            ("candidate builder", |st| {
                crate::tui::cands::open_cand_modal(st);
            }),
            ("restore prompt", |st| {
                st.restore_prompt = Some(crate::tui::restoretab::RestorePrompt {
                    title: "GUARD".into(),
                    chars: Vec::new(),
                    cursor: 0,
                    purpose: crate::tui::restoretab::RestorePurpose::Target(0),
                });
            }),
            ("scan picker", |st| {
                st.restore_scan = Some(crate::tui::restoretab::scanpicker::RestoreScanPicker {
                    roots: Vec::new(),
                    from_discover: false,
                    days: Vec::new(),
                    sel: 0,
                });
            }),
            ("disk picker", |st| {
                st.restore_disks = Some(crate::tui::restoretab::disks::RestoreDiskPicker {
                    disks: Vec::new(),
                    sel: 0,
                    from_start: false,
                });
            }),
            ("restore confirm", |st| {
                st.restore_confirm = Some(crate::tui::restoretab::RestoreConfirm {
                    included: Vec::new(),
                    skipped: Vec::new(),
                    offer_root: false,
                    sudo_note: false,
                    baremetal: false,
                    capacity_note: None,
                });
            }),
            ("browse", |st| {
                st.browse = Some(crate::tui::restoretab::browse::BrowseState {
                    source: "s".into(),
                    mnt: std::path::PathBuf::from("/nonexistent-guard-test"),
                    cwd: std::path::PathBuf::new(),
                    entries: Vec::new(),
                    sel: 0,
                    depth: 0,
                });
            }),
        ];

        for (label, open) in cases {
            let mut st = State::new(Some(pp.display().to_string()));
            assert!(st.profile.is_some(), "{label}: profile must load");
            st.menu = None; // the menu covers everything by design
            open(&mut st);
            st.hits.overlay_rects.clear();
            let _ = screen_rows(&mut st, 120, 40);
            assert!(
                !st.hits.overlay_rects.is_empty(),
                "{label} must register a guard rect"
            );
            assert!(
                st.hits.click_blocked(0, 0),
                "{label}: the corner click must be swallowed behind the modal"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}


