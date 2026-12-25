//! Rendering / responsive layout / mouse wiring / toggle engine / guard
//! tests (split pass 2026-12-21).

use super::*;
use crossterm::event::KeyCode;
use crate::tui::plantab::kind_canonical_name;
use crate::tui::srcfields::methods_of;
use crate::tui::state::State;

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

/// eb158ad#C1: the inline edit renders INSIDE its row — the buffer with
/// its block cursor sits at the row, the old bottom prompt line is gone,
/// and the mode hint becomes the editing hint while the buffer is open.
#[test]
fn inline_edit_renders_inside_the_row() {
    let dir = tmp_dir("prompt");
    let pp = fixture(&dir);
    let mut st = State::new(Some(pp.display().to_string()));
    st.plan_sel = row_idx(&st, |r| matches!(r, PvRow::Field { id: FieldId::Name })).unwrap();
    pv_enter(&mut st);
    // Tall enough that the whole panel (incl. the hint line) is visible —
    // at 30 rows the panel scrolls and the hint sits below the viewport.
    let all = render_text(&mut st, 100, 60);
    assert!(all.contains("pvtest"), "the prefilled value renders inline, got:\n{all}");
    assert!(
        !all.contains("name ›"),
        "the bottom prompt line is retired, got:\n{all}"
    );
    assert!(all.contains("editing"), "the editing hint shows, got:\n{all}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// eb158ad#C2: a double-click on a plan row fires that row's Enter —
/// the row opens its edit. The checkbox sub-rect (PlanToggle) must NOT
/// re-fire (the first click already toggled it).
#[test]
fn double_click_opens_the_row_edit() {
    let dir = tmp_dir("dblclick");
    let pp = fixture(&dir);
    let mut st = State::new(Some(pp.display().to_string()));
    let all = render_text(&mut st, 120, 40); // registers the hit rects
    assert!(all.contains("SOURCES"), "render failed, got:\n{all}");
    let idx = row_idx(&st, |r| matches!(r, PvRow::Field { id: FieldId::Name })).unwrap();
    let hit = st
        .hits
        .rows
        .iter()
        .rev()
        .find(|r| r.kind == crate::tui::buttons::RowKind::PlanRow && r.idx == idx)
        .expect("the Name row registered a hit");
    let (cx, cy) = (hit.rect.x + 6, hit.rect.y); // row BODY (no checkbox)
    crate::tui::mouse::mouse_down(&mut st, cx, cy); // first press: select
    crate::tui::mouse::mouse_double_click(&mut st, cx, cy); // second press
    assert!(st.pv_edit.is_some(), "double-click opens the row's edit");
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
    let on_disk: keel_core::profile::Profile = serde_yaml::from_str(&text).unwrap();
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
    let on_disk: keel_core::profile::Profile =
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
