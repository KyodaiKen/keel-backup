//! The flex-wrap 3D button engine (TUI concept 2026-12-21 — "THE big
//! directive": every keyboard shortcut becomes a clickable button, in all
//! modes; keys keep working in parallel).
//!
//! ratatui's `Layout` is fixed — so this module computes the button widths
//! (label + padding + borders) and packs them into rows that WRAP at the
//! available width (HTML5 flex-wrap semantics), then draws oldschool 3D
//! bevel buttons and records their screen rectangles for mouse hit-testing.
//!
//! Interaction contract (Kyo 13:14/13:20):
//! * single click on a list ROW selects; a button CONTINUES;
//! * a button SINKS while the mouse is held inside it (Down → Up) and
//!   RAISES again when the mouse leaves — leaving cancels the click;
//! * the action fires on click-RELEASE inside the button (standard GUI).
//!
//! Label conventions: plain letter = plain key `(x)`; SHIFT = `(⬆x)`;
//! ALT/CTRL are avoided entirely (terminals mangle them).
//!
//! The hit registry ([`FrameHits`]) is rebuilt EVERY frame by `render()` —
//! mouse events are dispatched against the rectangles of the frame that is
//! currently on screen. Topmost layer wins (hits are tested in reverse
//! registration order, because overlays draw last).

use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

/// One button's description — what the engine lays out and draws.
#[derive(Debug, Clone)]
pub(crate) struct BtnSpec {
    /// Command id the click fires (dispatched by `commands.rs`).
    pub(crate) cmd: String,
    /// Visible label, e.g. "Run backup".
    pub(crate) label: String,
    /// The keyboard shortcut this button mirrors — shown as `(x)` or
    /// `(⬆x)` for shift letters. None = no key hint.
    pub(crate) key: Option<char>,
    /// A LITERAL key-hint suffix for keys that are not a single character
    /// (Kyo 2026-12-21: the restore "Start restore" button mirrors Enter,
    /// which `key: Option<char>` cannot express). When present it REPLACES
    /// the char-based `key` suffix — e.g. `" (enter)"`. None = use `key`.
    pub(crate) hint: Option<String>,
    /// Disabled buttons render greyed and never hit-test.
    pub(crate) enabled: bool,
}

impl BtnSpec {
    pub(crate) fn new(cmd: &str, label: &str, key: Option<char>) -> Self {
        BtnSpec { cmd: cmd.into(), label: label.into(), key, hint: None, enabled: true }
    }

    pub(crate) fn disabled(mut self) -> Self {
        self.enabled = false;
        self
    }

    /// Attach a literal key-hint suffix (e.g. `" (enter)"`) for a non-char
    /// key. Overrides the char-based `key` when both are set.
    pub(crate) fn with_hint(mut self, hint: &str) -> Self {
        self.hint = Some(hint.to_string());
        self
    }

    /// The button's full visible text: label + key hint. The literal
    /// `hint` wins when present; otherwise the char-based `key` suffix.
    /// This is the single source of truth for both drawing AND the width
    /// the flex-wrap packer uses — they must never disagree (a mismatch is
    /// exactly the "label pushes the border" overflow bug).
    pub(crate) fn text(&self) -> String {
        match &self.hint {
            Some(h) => format!("{}{}", self.label, h),
            None => button_text(&self.label, self.key),
        }
    }
}

/// The visual state of one button (per frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BtnState {
    /// Raised, normal colors.
    Normal,
    /// Raised + hovered (the mouse is over it) — brighter border.
    Hover,
    /// SUNK — the mouse is held down inside this button.
    Pressed,
    /// Greyed out — not clickable.
    Disabled,
}

/// A button's screen rectangle + the command it fires — the hit registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlacedBtn {
    pub(crate) cmd: String,
    pub(crate) rect: Rect,
}

/// A selectable LIST row's screen rectangle (menu entries, profile lists,
/// plan/restore rows, …). Click = select (the screen's cursor moves);
/// the "continue" is Enter or a button (the click contract).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HitRow {
    /// Which list the row belongs to (dispatch knows the cursor field).
    pub(crate) kind: RowKind,
    /// Row index inside that list.
    pub(crate) idx: usize,
    pub(crate) rect: Rect,
}

/// The list families that register clickable rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowKind {
    /// Greeting menu entry.
    MenuEntry,
    /// The open dialog's choice list (confirm modals, ESC guard, …).
    DialogChoice,
    /// A destination-picker device row.
    PickDevice,
    /// A profile-switcher entry.
    ProfileEntry,
    /// A day-scan picker day entry.
    ScanDay,
    /// A bare-metal disk-picker entry.
    DiskEntry,
    /// A borg browse listing entry.
    BrowseEntry,
    /// A consolidated plan+options view row (planview.rs) — click selects.
    PlanRow,
    /// The CHECKBOX sub-area of a planview source/method row — a click
    /// there selects AND flips the checkbox (Kyo 15:13).
    PlanToggle,
    /// A restore-tab list row (bug 3b1e608-3) — click selects.
    RestoreRow,
    /// The CHECKBOX sub-area of a restore-tab source/method row — a click
    /// there selects AND flips the checkbox (planview idiom).
    RestoreToggle,
    /// An offline source-picker partition row (bug 3b1e608-2) — click
    /// selects (two lines per partition hit-test together).
    OfflineDisk,
    /// A candidate-builder list row (eb158ad#B5) — click selects.
    CandRow,
    /// The tab bar (render.rs) — click switches tab (Kyo 15:57). The idx is
    /// the position WITHIN the scoped bar; the handler maps it back through
    /// `scope_tabs`.
    Tab,
}

/// The per-frame hit registry: buttons + rows drawn this frame, plus the
/// pressed-button tracking for the sink/raise semantics. Rebuilt every
/// frame by `render()`; mouse events dispatch against it.
#[derive(Debug, Clone, Default)]
pub(crate) struct FrameHits {
    /// Buttons in draw order (topmost = last).
    pub(crate) btns: Vec<PlacedBtn>,
    /// Clickable rows in draw order (topmost = last).
    pub(crate) rows: Vec<HitRow>,
    /// The command of the button currently held down (sunk), if any.
    pub(crate) pressed: Option<String>,
    /// Its rectangle — the mouse-out cancel check.
    pub(crate) press_rect: Option<Rect>,
    /// The command of the button under the cursor (Moved events) — the
    /// hover highlight. Input state, survives frame rebuilds.
    pub(crate) hover: Option<String>,
    /// Rects of the modal overlays drawn THIS frame (offline source picker,
    /// name prompt, dialogs…). While non-empty, clicks outside ALL of them
    /// are swallowed — the modal contract (Kyo 12-22 field report: "New"
    /// was clickable THROUGH the open source picker, so the name prompt
    /// opened buried under it and every later key went to the picker).
    /// Frame geometry, cleared with btns/rows every frame.
    pub(crate) overlay_rects: Vec<Rect>,
}

impl FrameHits {
    /// Topmost hit wins: scan in REVERSE draw order. A button hit returns
    /// the command; only ENABLED buttons hit-test (greyed = inert).
    pub(crate) fn button_at(&self, x: u16, y: u16) -> Option<&str> {
        self.btns
            .iter()
            .rev()
            .find(|b| b.rect.contains(Position { x, y }))
            .map(|b| b.cmd.as_str())
    }

    /// Topmost row hit (x, y) — regardless of z-order siblings below.
    pub(crate) fn row_at(&self, x: u16, y: u16) -> Option<&HitRow> {
        self.rows
            .iter()
            .rev()
            .find(|r| r.rect.contains(Position { x, y }))
    }

    /// True when (x, y) is inside the currently pressed button — the
    /// click-release-inside test.
    pub(crate) fn press_contains(&self, x: u16, y: u16) -> bool {
        self.press_rect
            .map(|r| r.contains(Position { x, y }))
            .unwrap_or(false)
    }

    /// Forget the pressed state (mouse left, or the click resolved).
    pub(crate) fn release(&mut self) {
        self.pressed = None;
        self.press_rect = None;
    }

    /// True when (x, y) must be SWALLOWED: a modal overlay is open and the
    /// point sits outside every overlay rect — a click-through onto the
    /// buttons/rows behind it (Kyo 12-22). No overlay open → nothing is
    /// blocked; an overlay that has not registered its rect yet blocks
    /// nothing (safe incremental pattern).
    pub(crate) fn click_blocked(&self, x: u16, y: u16) -> bool {
        !self.overlay_rects.is_empty()
            && !self.overlay_rects.iter().any(|r| r.contains(Position { x, y }))
    }
}

// ---- the pure layout engine ---------------------------------------------------

/// A button's width: label + 1 space padding each side + 2 border columns
/// (minimum 9 so tiny labels keep a sane bevel).
pub(crate) fn button_width(label: &str) -> u16 {
    let w = label.chars().count() as u16 + 4;
    w.max(9)
}

/// Pure flex-wrap packing: button widths (index order) into rows that fit
/// `row_w`. Greedy left-to-right; a row always takes at least one button
/// (an oversized button gets its own row and may overflow — clamped by the
/// caller's area). Gap between buttons = 2 columns (the visual breathing
/// room; mirrors the oldschool toolbar look). Returns rows of indices.
pub(crate) const BTN_GAP: u16 = 2;

pub(crate) fn wrap_buttons(widths: &[u16], row_w: u16) -> Vec<Vec<usize>> {
    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut x = 0u16;
    for (i, &w) in widths.iter().enumerate() {
        let need = if cur.is_empty() { w } else { x + BTN_GAP + w };
        if !cur.is_empty() && need > row_w {
            rows.push(std::mem::take(&mut cur));
            x = w;
            cur.push(i);
        } else {
            if !cur.is_empty() {
                x += BTN_GAP;
            }
            x += w;
            cur.push(i);
        }
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    rows
}

/// The key-hint suffix for a button label: `(x)` for plain keys, `(⬆x)`
/// for shift letters (Kyo 13:20: `(E)` alone is not intuitive for Linux
/// novices — the up-arrow says SHIFT). None = no suffix.
pub(crate) fn key_suffix(key: Option<char>) -> String {
    match key {
        None => String::new(),
        Some(c) if c.is_uppercase() => {
            format!(" (\u{2b06}{})", c.to_lowercase().collect::<String>())
        }
        Some(c) => format!(" ({c})"),
    }
}

/// The button's full visible text: label + key hint.
pub(crate) fn button_text(label: &str, key: Option<char>) -> String {
    format!("{label}{}", key_suffix(key))
}

// ---- drawing -------------------------------------------------------------------

/// Bevel styles per state. Raised: top/left border LIGHT, bottom/right
/// DARK (classic 3D). Pressed: inverted (sunken). Disabled: all dark grey.
fn styles(state: BtnState) -> (Style, Style, Style, Style) {
    // (top/left border, side/bottom border, middle text, middle bg)
    // Kyo 14:14: NO background fill on buttons — they read as coherent
    // outlines (the old DarkGray interior made them look like filled
    // chips). Only the PRESSED state fills (black = the sink cue).
    match state {
        BtnState::Normal => (
            Style::default().fg(Color::White),
            Style::default().fg(Color::DarkGray),
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            Style::default(),
        ),
        BtnState::Hover => (
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            Style::default().fg(Color::Gray),
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            Style::default(),
        ),
        BtnState::Pressed => (
            Style::default().fg(Color::DarkGray),
            Style::default().fg(Color::White),
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            Style::default().bg(Color::Black),
        ),
        BtnState::Disabled => (
            Style::default().fg(Color::DarkGray),
            Style::default().fg(Color::DarkGray),
            Style::default().fg(Color::DarkGray),
            Style::default(),
        ),
    }
}

/// Draw ONE 3-line 3D button with its top-left at (x, y). The middle line
/// carries `label` centered. Registers nothing (the caller does — this is
/// the pure draw primitive; tests use it against a TestBackend).
pub(crate) fn draw_button(f: &mut Frame, x: u16, y: u16, label: &str, state: BtnState) {
    // Same width fn the hit registry uses (draw_button_bar registers
    // `button_width`) — the drawn box and the clickable rect must match.
    let w = button_width(label);
    let (top_st, bot_st, text_st, bg_st) = styles(state);
    let hbar = "─";
    // Kyo 14:14 field report: the top/bottom lines used to carry an EXTRA
    // hbar after ┌/└ (w+1 chars) — the Paragraph area clipped the ┐/┘ off,
    // so the right corners vanished. Exactly `w` chars, no more.
    let top = Line::from(Span::styled(
        format!("┌{}┐", hbar.repeat(w.saturating_sub(2) as usize)),
        top_st,
    ));
    // Center the label inside the inner width (w - 2), 1-space padding.
    let inner = w.saturating_sub(2) as usize;
    let lw = label.chars().count();
    let left_pad = inner.saturating_sub(lw) / 2;
    let right_pad = inner.saturating_sub(lw + left_pad);
    let mid = Line::from(vec![
        Span::styled("│", top_st),
        Span::styled(
            format!("{}{}{}", " ".repeat(left_pad), label, " ".repeat(right_pad)),
            bg_st.patch(text_st),
        ),
        Span::styled("│", top_st),
    ]);
    let bot = Line::from(Span::styled(
        format!("└{}┘", hbar.repeat(w.saturating_sub(2) as usize)),
        bot_st,
    ));
    let area = Rect { x, y, width: w, height: 3 };
    f.render_widget(Paragraph::new(vec![top, mid, bot]), area);
}

/// A flex-wrapped button bar: lays `btns` out starting at `area`'s top-left,
/// wrapping at `area.width`, draws each 3D button, and REGISTERS every
/// button's rectangle into `hits` (only enabled ones — greyed buttons are
/// inert). The bar's bounding rows are CLEARED first (the modal
/// transparency rule — padding cells must never bleed the screen through).
///
/// Returns the total height used (rows × 3 + gaps) so callers can stack
/// content above/below. `pressed`/`hover` name the button states (the
/// caller tracks them from the mouse events).
pub(crate) fn draw_button_bar(
    f: &mut Frame,
    hits: &mut FrameHits,
    area: Rect,
    btns: &[BtnSpec],
    pressed: Option<&str>,
    hover: Option<&str>,
) -> u16 {
    if btns.is_empty() || area.height == 0 || area.width == 0 {
        return 0;
    }
    let widths: Vec<u16> = btns.iter().map(|b| button_width(&b.text())).collect();
    let rows = wrap_buttons(&widths, area.width);
    // The bar owns its rows: clear the bounding box first (transparency
    // rule — never let content bleed through button padding).
    let used_h = (rows.len() as u16) * 3 + (rows.len().saturating_sub(1) as u16);
    let clear_h = used_h.min(area.height);
    let clear_area = Rect { height: clear_h, ..area };
    f.render_widget(Clear, clear_area);

    let mut y = area.y;
    for row in rows {
        if y + 3 > area.y + area.height {
            break; // not enough room for another row — stop (caller clamps)
        }
        let mut x = area.x;
        for (ri, &i) in row.iter().enumerate() {
            if ri > 0 {
                x += BTN_GAP;
            }
            let b = &btns[i];
            let state = if !b.enabled {
                BtnState::Disabled
            } else if pressed.map(|p| p == b.cmd).unwrap_or(false) {
                BtnState::Pressed
            } else if hover.map(|h| h == b.cmd).unwrap_or(false) {
                BtnState::Hover
            } else {
                BtnState::Normal
            };
            draw_button(f, x, y, &b.text(), state);
            if b.enabled {
                hits.btns.push(PlacedBtn {
                    cmd: b.cmd.clone(),
                    rect: Rect { x, y, width: widths[i], height: 3 },
                });
            }
            x += widths[i as usize];
        }
        y += 4; // 3 button rows + 1 gap
    }
    used_h
}

/// Register a clickable list row (the click-to-SELECT half of the contract).
/// Called by each list renderer for every visible row; `hits` dedups by
/// overwriting nothing — render() rebuilds `rows` fresh each frame.
pub(crate) fn register_row(hits: &mut FrameHits, kind: RowKind, idx: usize, rect: Rect) {
    hits.rows.push(HitRow { kind, idx, rect });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// The pure packer: greedy rows, wrap at width, gap included.
    #[test]
    fn wrap_packs_greedily_and_wraps() {
        // widths 10, 10, 10 in a row of 24: 10 + 2 + 10 = 22 fits, next
        // would need +12 → wrap.
        let rows = wrap_buttons(&[10, 10, 10], 24);
        assert_eq!(rows, vec![vec![0, 1], vec![2]]);
        // Everything fits in one row.
        assert_eq!(wrap_buttons(&[5, 5, 5], 100), vec![vec![0, 1, 2]]);
        // A row always takes at least one button (oversize → own row).
        assert_eq!(wrap_buttons(&[50, 50], 20), vec![vec![0], vec![1]]);
        // Empty input → no rows.
        assert_eq!(wrap_buttons(&[], 80), Vec::<Vec<usize>>::new());
        // Exact fit at the boundary (10+2+12 = 24 = row_w) stays one row.
        assert_eq!(wrap_buttons(&[10, 12], 24), vec![vec![0, 1]]);
        // One column over → wrap.
        assert_eq!(wrap_buttons(&[10, 13], 24), vec![vec![0], vec![1]]);
    }

    /// Button width = label + padding + borders, minimum sane bevel.
    #[test]
    fn button_width_includes_padding_and_borders() {
        assert_eq!(button_width("Run"), 9, "3 + 4 padding/border, min 9");
        assert_eq!(button_width("Run backup"), 14, "10 label + 4");
        assert_eq!(button_width(""), 9, "empty label keeps the minimum");
    }

    /// Key-hint conventions (Kyo 13:20): plain `(x)`, shift `(⬆x)`, none.
    #[test]
    fn key_suffix_conventions() {
        assert_eq!(key_suffix(None), "");
        assert_eq!(key_suffix(Some('x')), " (x)");
        assert_eq!(key_suffix(Some('E')), " (\u{2b06}e)");
        assert_eq!(button_text("Bare-metal", Some('E')), "Bare-metal (\u{2b06}e)");
    }

    /// Kyo 17:46: a literal `hint` (for non-char keys like Enter) drives
    /// `text()` — and the width the packer uses must match the drawn text,
    /// or the label overflows the bevel (the "pushes the border" bug).
    #[test]
    fn literal_hint_overrides_the_char_key() {
        let b = BtnSpec::new("rst:start", "Start restore", None).with_hint(" (enter)");
        assert_eq!(b.text(), "Start restore (enter)");
        // The width is computed from the FULL text (label + hint) — the
        // same string draw_button renders — so box and label agree.
        assert_eq!(button_width(&b.text()), ("Start restore (enter)".chars().count() as u16) + 4);
        // A char key still works when no literal hint is set.
        let c = BtnSpec::new("x", "Browse", Some('b'));
        assert_eq!(c.text(), "Browse (b)");
        // hint wins over a char key if both were somehow set.
        let d = BtnSpec::new("y", "Go", Some('g')).with_hint(" (enter)");
        assert_eq!(d.text(), "Go (enter)");
    }

    /// Hit registry: topmost (last registered) wins; disabled buttons are
    /// not in the registry at all (draw_button_bar skips them).
    #[test]
    fn hit_testing_topmost_wins() {
        let mut hits = FrameHits::default();
        hits.btns.push(PlacedBtn { cmd: "under".into(), rect: Rect::new(0, 0, 10, 3) });
        hits.btns.push(PlacedBtn { cmd: "over".into(), rect: Rect::new(5, 0, 10, 3) });
        assert_eq!(hits.button_at(7, 1), Some("over"));
        assert_eq!(hits.button_at(1, 1), Some("under"));
        assert_eq!(hits.button_at(50, 1), None);
        hits.rows.push(HitRow { kind: RowKind::MenuEntry, idx: 0, rect: Rect::new(0, 10, 40, 1) });
        hits.rows.push(HitRow { kind: RowKind::MenuEntry, idx: 1, rect: Rect::new(0, 11, 40, 1) });
        assert_eq!(hits.row_at(5, 11).map(|r| r.idx), Some(1));
        assert_eq!(hits.row_at(5, 12), None);
    }

    /// Press tracking: the release-inside test + the mouse-out cancel.
    #[test]
    fn press_release_and_cancel() {
        let mut hits = FrameHits::default();
        let r = Rect::new(10, 5, 12, 3);
        assert!(!hits.press_contains(11, 6));
        hits.pressed = Some("run".into());
        hits.press_rect = Some(r);
        assert!(hits.press_contains(11, 6));
        assert!(!hits.press_contains(30, 6), "outside = mouse left = cancel");
        hits.release();
        assert!(hits.pressed.is_none() && hits.press_rect.is_none());
    }

    /// A rendered bar: buttons appear on screen, the bounding box is
    /// cleared (no bleed-through), disabled buttons draw greyed and do NOT
    /// register a hit.
    #[test]
    fn bar_renders_and_registers() {
        let btns = vec![
            BtnSpec::new("run", "Run", Some('r')),
            BtnSpec::new("save", "Save", Some('s')),
            BtnSpec::new("quit", "Quit", Some('q')).disabled(),
        ];
        let mut hits = FrameHits::default();
        let mut term = Terminal::new(TestBackend::new(60, 10)).unwrap();
        term.draw(|f| {
            let area = Rect::new(2, 1, 56, 6);
            draw_button_bar(f, &mut hits, area, &btns, None, None);
        })
        .unwrap();
        // Two enabled buttons registered (Quit is disabled → inert).
        let cmds: Vec<&str> = hits.btns.iter().map(|b| b.cmd.as_str()).collect();
        assert_eq!(cmds, vec!["run", "save"]);
        let buf = term.backend().buffer();
        let all: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(all.contains("Run"), "label must render");
        assert!(all.contains("Quit"), "disabled label still renders (greyed)");
        // The bar's rows are cleared around the buttons (no old content):
        // row 1 above the clear box keeps anything drawn there — here the
        // buffer starts empty, so just check the button interior is sane.
        assert!(all.contains('┌') && all.contains('└'), "bevel borders render");
    }

    /// Flex-wrap on a narrow terminal: 3 wide buttons wrap into multiple
    /// rows instead of overflowing.
    #[test]
    fn bar_wraps_on_narrow_width() {
        let btns = vec![
            BtnSpec::new("a", "Install Keel on my system", None),
            BtnSpec::new("b", "Manage backup plans", None),
            BtnSpec::new("c", "Quit", None),
        ];
        let mut hits = FrameHits::default();
        let mut term = Terminal::new(TestBackend::new(40, 20)).unwrap();
        term.draw(|f| {
            let area = Rect::new(0, 0, 40, 20);
            draw_button_bar(f, &mut hits, area, &btns, None, None);
        })
        .unwrap();
        // "Install Keel on my system" = 25 chars → width 29; in 40 columns
        // it gets a row alone (29 + 2 + 22 > 40); "Manage backup plans"
        // (22) + "Quit" (9) fit together on the second row (22+2+9 = 33).
        assert_eq!(hits.btns.len(), 3);
        let ys: Vec<u16> = hits.btns.iter().map(|b| b.rect.y).collect();
        assert!(ys[1] > ys[0], "the wide button wraps to its own row: {ys:?}");
        assert_eq!(ys[1], ys[2], "the two narrower buttons share a row");
    }
}
