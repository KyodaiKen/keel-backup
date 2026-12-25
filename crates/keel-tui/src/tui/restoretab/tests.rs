//! Restore-tab tests (P8 Inc 8e): the flat-row model, the selection state
//! (include / method / target), and the day-load path. Hermetic — synth
//! day dirs in temp, no binaries run.

use super::*;
use super::confirm::{baremetal_capacity_block, payload_bytes, selection_from_day};
use super::day::{force_baremetal_if_live, restore_load_day_with_probe};
use keel_core::restore::native::dryrun::{SelectedSource, SelectionFile};
use crossterm::event::KeyCode;
use ratatui::text::Line;
use std::path::Path;

use crate::tui::state::State;

/// Synth day dir: manifest + payload files. Returns the day dir.
fn synth(tag: &str, manifest: &str, files: &[&str]) -> PathBuf {
    let day = std::env::temp_dir().join(format!("keel-8e-test-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&day);
    std::fs::create_dir_all(&day).unwrap();
    std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
    for f in files {
        let p = day.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![0u8; 32]).unwrap();
    }
    day
}

fn st() -> State {
    State::new(None)
}

/// root: btrfs-send✔ + tar✔ + borg✘ (failed at backup) · home: tar✔ ·
/// creds: plain✔ · gpt: bare-metal. Payloads present except none pruned.
const MANIFEST: &str = "\
host: testbox
completed_utc: 2026-12-14T22:00:00Z
complete: true
entries:
- name: root
  source: /
  category: os
  kind: tree
  subvol: root
  methods:
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
    raw_bytes: 4096
  - engine: tar
    ok: true
    stream_rel: os/rootfs.tar.zst
    raw_bytes: 4096
  - engine: borg
    ok: false
    error: repo unreachable
    stream_rel: null
- name: home
  source: /home
  category: home
  kind: tree
  methods:
  - engine: tar
    ok: true
    stream_rel: home/home.tar.zst
    raw_bytes: 2048
- name: creds
  source: creds
  category: extra
  kind: creds
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: extra/creds
- name: gpt
  source: /dev/nvme0n1
  category: os
  kind: gpt
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: boot/gpt-test
";

const FILES: &[&str] = &[
    "os/rootfs.zst",
    "os/rootfs.tar.zst",
    "home/home.tar.zst",
    "extra/creds/shadow",
    "boot/gpt-test/gpt.txt",
];

fn loaded(s: &mut State, day: &Path) {
    // Installed-env probe: the devenv container root is an OVERLAY, which
    // the live detection classifies as live — tests must not inherit that.
    restore_load_day_with_probe(s, &day.to_string_lossy(), || None);
}

/// Move the cursor down until it sits on source `idx`'s row.
fn cursor_to_source(s: &mut State, idx: usize) {
    let mut guard = 0;
    loop {
        let rd = s.restore.as_ref().unwrap();
        if rd.source_at_sel() == Some(idx) {
            return;
        }
        restore_down(s);
        guard += 1;
        assert!(guard < 100, "cursor never reached source {idx}");
    }
}

/// Move the cursor until it sits on method `engine`'s row under source
/// `idx` — down normally, but back up if it overshot (the flat row list
/// interleaves sources; a pick can sit ABOVE the current cursor).
fn cursor_to_method(s: &mut State, idx: usize, engine: &str) {
    let mut guard = 0;
    loop {
        let (cur, target) = {
            let rd = s.restore.as_ref().unwrap();
            let target = restore_rows(rd).iter().position(|r| {
                matches!(r, RestoreRow::Method { idx: i, engine: e, .. }
                    if *i == idx && e == engine)
            });
            (rd.sel, target)
        };
        if let Some(p) = target {
            if p == cur {
                return;
            }
            if p < cur {
                restore_up(s);
            } else {
                restore_down(s);
            }
        } else {
            // No such method row (source out / method absent): walking
            // down surfaces the mismatch via the guard.
            restore_down(s);
        }
        guard += 1;
        assert!(guard < 100, "cursor never reached method {engine} of source {idx}");
    }
}

/// Defaults: restorable sources included (CLI full-day mirror), method rows
/// only under included sources, bare-metal carries no method rows, and the
/// preselected method is the preferred pick (btrfs-send over tar).
#[test]
fn rows_defaults_and_preferred_method() {
    let day = synth("rows", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    let rd = s.restore.as_ref().unwrap();
    let rows = restore_rows(rd);
    // root (3 method rows) + home (1) + creds (1) + gpt (bare-metal, 0)
    // = 4 source rows + 5 method rows = 9.
    assert_eq!(rows.len(), 9);
    assert_eq!(rows[0], RestoreRow::Source { idx: 0, included: true });
    assert_eq!(rows[1], RestoreRow::Method { idx: 0, engine: "btrfs-send".into(), active: true });
    assert_eq!(rows[2], RestoreRow::Method { idx: 0, engine: "tar".into(), active: false });
    assert_eq!(rows[3], RestoreRow::Method { idx: 0, engine: "borg".into(), active: false });
    assert_eq!(rows[4], RestoreRow::Source { idx: 1, included: true });
    // gpt: source row present, not included, no method rows after it
    assert!(rows.contains(&RestoreRow::Source { idx: 3, included: false }));
    assert!(!rows[8..].iter().any(|r| matches!(r, RestoreRow::Method { .. })));
    assert_eq!(rd.srcs[0].method, "btrfs-send", "preferred pick preselected");
    assert!(!rd.srcs[3].included, "bare-metal starts out");
    std::fs::remove_dir_all(&day).ok();
}

/// space flips inclusion; an included source's method rows vanish when it
/// goes out (row count shrinks) and come back when it returns.
#[test]
fn toggle_flips_inclusion_and_shrinks_rows() {
    let day = synth("toggle", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    let n0 = restore_row_count(s.restore.as_ref().unwrap());
    restore_toggle(&mut s); // cursor starts on source row 0 (root)
    let rd = s.restore.as_ref().unwrap();
    assert!(!rd.srcs[0].included);
    assert_eq!(restore_row_count(rd), n0 - 3, "root's 3 method rows gone");
    restore_toggle(&mut s);
    assert!(s.restore.as_ref().unwrap().srcs[0].included);
    assert_eq!(restore_row_count(s.restore.as_ref().unwrap()), n0);
    std::fs::remove_dir_all(&day).ok();
}

/// Bare-metal sources REFUSE the toggle (RESTORE.sh territory).
#[test]
fn toggle_refuses_bare_metal() {
    let day = synth("refuse", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    cursor_to_source(&mut s, 3); // gpt
    restore_toggle(&mut s);
    assert!(s.msg.contains("bare-metal"), "{}", s.msg);
    assert!(!s.restore.as_ref().unwrap().srcs[3].included);
    std::fs::remove_dir_all(&day).ok();
}

/// A source whose methods all failed / were pruned has nothing to include.
#[test]
fn toggle_refuses_unrestorable_source() {
    let manifest = MANIFEST.replace(
        "  - engine: tar\n    ok: true\n    stream_rel: home/home.tar.zst\n    raw_bytes: 2048\n",
        "  - engine: tar\n    ok: false\n    error: disk full\n    stream_rel: home/home.tar.zst\n",
    );
    let day = synth("dead", &manifest, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    assert!(!s.restore.as_ref().unwrap().srcs[1].included, "dead source starts out");
    cursor_to_source(&mut s, 1);
    restore_toggle(&mut s);
    assert!(s.msg.contains("no restorable method"), "{}", s.msg);
    assert!(!s.restore.as_ref().unwrap().srcs[1].included);
    std::fs::remove_dir_all(&day).ok();
}

/// space/x on a METHOD row is a RADIO pick (③ — the old `m` cycle key is
/// retired): it makes that method the source's active one. The failed
/// borg method is refused; re-picking the active method no-ops with a
/// message.
#[test]
fn method_pick_radio_restorable_only() {
    let day = synth("radio", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    // root: restorable = [btrfs-send, tar] (borg failed at backup);
    // the preferred pick (btrfs-send) starts active.
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].method, "btrfs-send");
    cursor_to_method(&mut s, 0, "tar");
    restore_toggle(&mut s);
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].method, "tar");
    assert!(s.msg.contains("method: tar"), "{}", s.msg);
    // The failed borg method is refused — the pick stays.
    cursor_to_method(&mut s, 0, "borg");
    restore_toggle(&mut s);
    assert!(s.msg.contains("not restorable"), "{}", s.msg);
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].method, "tar");
    // Re-picking the active method: no-op with a message.
    cursor_to_method(&mut s, 0, "tar");
    restore_toggle(&mut s);
    assert!(s.msg.contains("already the active"), "{}", s.msg);
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].method, "tar");
    // Back to the preferred pick.
    cursor_to_method(&mut s, 0, "btrfs-send");
    restore_toggle(&mut s);
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].method, "btrfs-send");
    std::fs::remove_dir_all(&day).ok();
}

/// `t` target edit: the prompt prefills the effective target, an override
/// stores, empty input resets to the captured path.
#[test]
fn target_edit_override_and_reset() {
    let day = synth("target", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    restore_begin_target_edit(&mut s); // cursor on root source row
    let p = s.restore_prompt.as_ref().unwrap();
    assert!(matches!(p.purpose, RestorePurpose::Target(0)));
    assert_eq!(p.chars.iter().collect::<String>(), "/"); // prefilled captured
    // type an override (clear the prefill first, like a user would)
    s.restore_prompt.as_mut().unwrap().chars.clear();
    s.restore_prompt.as_mut().unwrap().cursor = 0;
    for c in "mnt/rescue".chars() {
        let p = s.restore_prompt.as_mut().unwrap();
        p.chars.insert(p.cursor, c);
        p.cursor += 1;
    }
    restore_prompt_submit(&mut s);
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].target, Some(PathBuf::from("mnt/rescue")));
    assert!(s.restore_prompt.is_none(), "submit closes the prompt");
    // reopen (prefilled with the override) + empty → reset to captured
    restore_begin_target_edit(&mut s);
    assert_eq!(
        s.restore_prompt.as_ref().unwrap().chars.iter().collect::<String>(),
        "mnt/rescue"
    );
    s.restore_prompt.as_mut().unwrap().chars.clear();
    s.restore_prompt.as_mut().unwrap().cursor = 0;
    restore_prompt_submit(&mut s);
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].target, None);
    assert!(s.msg.contains("captured path"), "{}", s.msg);
    std::fs::remove_dir_all(&day).ok();
}

/// Day load (the scan picker's Enter path; the day-dir TEXT PROMPT is
/// retired — bug 3b1e608-1): a bad path reports and loads nothing; a
/// valid dir loads and remembers the dir.
#[test]
fn day_load_rejects_and_accepts() {
    let day = synth("prompt", MANIFEST, FILES);
    let mut s = st();
    // bad path → nothing loads, message explains
    assert!(!restore_load_day_with_probe(&mut s, "no/such/dir", || None));
    assert!(s.restore.is_none());
    assert!(s.msg.contains("not a directory"), "{}", s.msg);
    // valid path → loads, last-used remembered
    assert!(restore_load_day_with_probe(&mut s, &day.to_string_lossy(), || None));
    assert_eq!(s.restore.as_ref().unwrap().day.host, "testbox");
    assert_eq!(s.last_restore_day, Some(day.clone()));
    std::fs::remove_dir_all(&day).ok();
}

/// Bug 3b1e608-4: browse on a METHOD row implies the parent source +
/// the clicked method — the old "b works on a source row (not a method
/// row)" refusal is gone. Both cases below refuse LATER (hermetic — no
/// mount is attempted on a refusal).
#[test]
fn browse_from_method_row_implies_source() {
    let day = synth("rstbrowse", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    let rows = restore_rows(s.restore.as_ref().unwrap());
    // root's tar method row -> implies source root + engine tar.
    let tar_row = rows
        .iter()
        .position(|r| {
            matches!(r, RestoreRow::Method { idx: 0, engine, .. } if engine.as_str() == "tar")
        })
        .expect("root tar row");
    restore_select(&mut s, tar_row);
    crate::tui::restoretab::browse::restore_begin_browse(&mut s);
    assert!(s.browse.is_none());
    assert!(
        s.msg.contains("browse needs the borg method"),
        "expected the borg-method refusal, got: {}",
        s.msg
    );
    assert!(s.msg.contains("'root' uses 'tar'"), "{}", s.msg);
    // root's borg method row -> implies source root + engine borg; the
    // method FAILED at backup (not restorable) -> the restorable
    // refusal, not a row-type refusal.
    let borg_row = rows
        .iter()
        .position(|r| {
            matches!(r, RestoreRow::Method { idx: 0, engine, .. } if engine.as_str() == "borg")
        })
        .expect("root borg row");
    restore_select(&mut s, borg_row);
    crate::tui::restoretab::browse::restore_begin_browse(&mut s);
    assert!(s.browse.is_none());
    assert!(
        s.msg.contains("no restorable 'borg' method"),
        "expected the restorable refusal, got: {}",
        s.msg
    );
    std::fs::remove_dir_all(&day).ok();
}

/// Bug 3b1e608-3: the mouse click helpers — `restore_select` moves the
/// cursor (out-of-range clicks no-op); `restore_click_toggle` selects
/// AND flips the include (the planview's click-toggle contract).
#[test]
fn click_select_and_toggle_helpers() {
    let day = synth("rstclick", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    let n = restore_row_count(s.restore.as_ref().unwrap());
    // Select a row far from the cursor.
    let target = if s.restore.as_ref().unwrap().sel == n - 1 { 0 } else { n - 1 };
    restore_select(&mut s, target);
    assert_eq!(s.restore.as_ref().unwrap().sel, target);
    // Out-of-range clicks no-op.
    restore_select(&mut s, n + 5);
    assert_eq!(s.restore.as_ref().unwrap().sel, target);
    // Toggle the FIRST source row: cursor lands on it, include flips.
    let rows = restore_rows(s.restore.as_ref().unwrap());
    let src_idx = rows
        .iter()
        .position(|r| matches!(r, RestoreRow::Source { .. }))
        .expect("a source row exists");
    let was_included = match &rows[src_idx] {
        RestoreRow::Source { included, .. } => *included,
        _ => unreachable!(),
    };
    restore_click_toggle(&mut s, src_idx);
    assert_eq!(s.restore.as_ref().unwrap().sel, src_idx);
    let rows2 = restore_rows(s.restore.as_ref().unwrap());
    match &rows2[src_idx] {
        RestoreRow::Source { included, .. } => assert_ne!(*included, was_included),
        _ => unreachable!(),
    }
    std::fs::remove_dir_all(&day).ok();
}

/// Reload (`r`) re-reads the day and RESETS selection + overrides.
#[test]
fn reload_resets_selection() {
    let day = synth("reload", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    restore_toggle(&mut s); // root out
    restore_begin_target_edit(&mut s);
    s.restore_prompt.as_mut().unwrap().chars = vec!['x'];
    restore_prompt_submit(&mut s);
    assert!(!s.restore.as_ref().unwrap().srcs[0].included);
    restore_reload_day(&mut s);
    let rd = s.restore.as_ref().unwrap();
    assert!(rd.srcs[0].included, "reload restores defaults");
    assert_eq!(rd.srcs[0].target, None, "override dropped");
    assert_eq!(rd.sel, 0);
    std::fs::remove_dir_all(&day).ok();
}

/// A directory without a keel manifest is rejected with the reader's own
/// error — the tab never loads a bogus day.
#[test]
fn non_day_dir_rejected() {
    let dir = std::env::temp_dir().join(format!("keel-8e-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = st();
    restore_load_day_with_probe(&mut s, &dir.to_string_lossy(), || None);
    assert!(s.restore.is_none(), "no day loaded on rejection");
    assert!(s.msg.contains("manifest.yaml"), "{}", s.msg);
    std::fs::remove_dir_all(&dir).ok();
}

/// Set the target override for the source under the cursor via the edit
/// prompt (clears the prefill first, like a user would).
fn set_target(s: &mut State, text: &str) {
    restore_begin_target_edit(s);
    let p = s.restore_prompt.as_mut().unwrap();
    p.chars.clear();
    p.cursor = 0;
    for c in text.chars() {
        let p = s.restore_prompt.as_mut().unwrap();
        p.chars.insert(p.cursor, c);
        p.cursor += 1;
    }
    restore_prompt_submit(s);
    assert!(s.restore_prompt.is_none());
}

/// 8e.2: the child's selection — included sources only, active method +
/// target override; bare-metal never appears.
#[test]
fn selection_from_day_covers_included_only() {
    let day = synth("selfrom", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    restore_toggle(&mut s); // root out (cursor starts on its source row)
    let sel = selection_from_day(s.restore.as_ref().unwrap(), false);
    let names: Vec<&str> = sel.iter().map(|x| x.name.as_str()).collect();
    assert_eq!(names, vec!["home", "creds"], "root out, gpt (bare-metal) never in");
    assert_eq!(sel[0].method, "tar");
    assert_eq!(sel[0].target, None, "None = captured path");
    // target override rides along
    cursor_to_source(&mut s, 1); // home
    set_target(&mut s, "mnt/rescue");
    let sel = selection_from_day(s.restore.as_ref().unwrap(), false);
    assert_eq!(sel[0].target, Some(PathBuf::from("mnt/rescue")));
    std::fs::remove_dir_all(&day).ok();
}

/// The handoff file: unique path per write, JSON round trip, pretty.
#[test]
fn write_selection_file_roundtrip() {
    let sel = vec![
        SelectedSource { name: "root".into(), method: "tar".into(), target: Some(PathBuf::from("/mnt/x")) },
        SelectedSource { name: "creds".into(), method: "plain".into(), target: None },
    ];
    let p1 = write_selection_file(sel.clone()).unwrap();
    let p2 = write_selection_file(sel.clone()).unwrap();
    assert_ne!(p1, p2, "unique per write (pid + nanos)");
    let json = std::fs::read_to_string(&p1).unwrap();
    let back: SelectionFile = serde_json::from_str(&json).unwrap();
    assert_eq!(back.sources, sel);
    assert!(json.contains('\n'), "pretty-printed for inspection");
    std::fs::remove_file(&p1).ok();
    std::fs::remove_file(&p2).ok();
}

/// Spawn inputs: None until a day is loaded; then day dir + selection.
#[test]
fn restore_spawn_inputs_needs_a_day() {
    let mut s = st();
    assert!(restore_spawn_inputs(&s).is_none());
    let day = synth("spawn", MANIFEST, FILES);
    loaded(&mut s, &day);
    let (dir, sel) = restore_spawn_inputs(&s).unwrap();
    assert_eq!(dir, day);
    assert_eq!(sel.len(), 3, "root, home, creds included by default");
    std::fs::remove_dir_all(&day).ok();
}

// ---- stage (g): bare-metal mode ---------------------------------------------

/// Bare-metal selection: gpt/efi dropped, EVERY target None — the CLI
/// re-derives targets from the capture (a captured/live target path
/// would break the re-pointing onto the fresh disk mounts).
#[test]
fn selection_from_day_baremetal_drops_gpt_and_targets() {
    let day = synth("selbm", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    // A target override on home — must NOT leak into the bare-metal sel.
    cursor_to_source(&mut s, 1); // home
    set_target(&mut s, "mnt/rescue");
    s.restore_baremetal = true;
    let sel = selection_from_day(s.restore.as_ref().unwrap(), true);
    let names: Vec<&str> = sel.iter().map(|x| x.name.as_str()).collect();
    assert!(!names.contains(&"gpt"), "gpt/efi never in a bare-metal selection");
    assert!(names.contains(&"root") && names.contains(&"home") && names.contains(&"creds"));
    assert!(sel.iter().all(|x| x.target.is_none()), "targets always None (re-pointed)");
    std::fs::remove_dir_all(&day).ok();
}

/// The ERASE prompt: anything but the exact word keeps it open; the exact
/// word closes it and opens the bare-metal confirm (wipe warning, no
/// prepare probe — the targets are fresh mounts that do not exist yet).
#[test]
fn erase_prompt_arms_and_opens_baremetal_confirm() {
    let day = synth("erase", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    // The test host may BE root (containers) — the confirm's root offer
    // keys off `is_root`, so pin it to the unprivileged case.
    s.is_root = false;
    s.restore_baremetal = true;
    s.restore_baremetal_disk = Some(PathBuf::from("/dev/nvme0n1"));
    // Wrong case: prompt stays, no confirm.
    s.restore_prompt = Some(RestorePrompt {
        title: "type ERASE".into(),
        chars: "erase".chars().collect(),
        cursor: 5,
        purpose: RestorePurpose::Erase,
    });
    restore_prompt_submit(&mut s);
    assert!(s.restore_prompt.is_some(), "wrong case keeps the prompt open");
    assert!(s.restore_confirm.is_none());
    // Exact word: prompt closes, bare-metal confirm opens.
    *s.restore_prompt.as_mut().unwrap() = RestorePrompt {
        title: "type ERASE".into(),
        chars: "ERASE".chars().collect(),
        cursor: 5,
        purpose: RestorePurpose::Erase,
    };
    restore_prompt_submit(&mut s);
    assert!(s.restore_prompt.is_none());
    let c = s.restore_confirm.as_ref().expect("bare-metal confirm open");
    assert!(c.baremetal);
    assert!(c.offer_root, "bare-metal offers root (test runs unprivileged)");
    assert!(c.skipped.is_empty(), "no prepare probe in bare-metal mode");
    assert!(c.included.iter().any(|(n, ..)| n == "root"));
    assert!(!c.included.iter().any(|(n, ..)| n == "gpt"), "gpt not a selection entry");
    assert!(
        c.included.iter().any(|(n, _m, t)| n == "root" && t.contains("/dev/nvme0n1")),
        "entries show disk → captured: {:?}",
        c.included
    );
    std::fs::remove_dir_all(&day).ok();
}

/// `[s]` (run without root) is refused on the bare-metal confirm — the
/// wipe is root-only; `[y]` still elevates.
#[test]
fn confirm_key_s_refused_in_baremetal() {
    let mut s = st();
    s.restore_confirm = Some(RestoreConfirm {
        included: vec![],
        skipped: vec![],
        offer_root: true,
        sudo_note: false,
        baremetal: true,
        capacity_note: None,
    });
    assert!(matches!(restore_confirm_key(&mut s, KeyCode::Char('s')), ConfirmKeyResult::Stay));
    assert!(s.msg.contains("NEEDS root"), "{}", s.msg);
    assert!(matches!(restore_confirm_key(&mut s, KeyCode::Char('y')), ConfirmKeyResult::Elevate));
}

/// The E toggle: off clears the picked disk; target editing is refused
/// while bare-metal mode is on.
#[test]
fn baremetal_toggle_and_target_refusal() {
    let day = synth("bmtoggle", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    s.restore_baremetal = true;
    s.restore_baremetal_disk = Some(PathBuf::from("/dev/sda"));
    restore_toggle_baremetal(&mut s);
    assert!(!s.restore_baremetal);
    assert!(s.restore_baremetal_disk.is_none(), "toggling off clears the picked disk");
    restore_toggle_baremetal(&mut s);
    assert!(s.restore_baremetal);
    cursor_to_source(&mut s, 0);
    restore_begin_target_edit(&mut s);
    assert!(s.restore_prompt.is_none(), "target edit refused in bare-metal mode");
    assert!(s.msg.contains("no target editing"), "{}", s.msg);
    std::fs::remove_dir_all(&day).ok();
}

/// Confirm-overlay keys: y/elevate/s/n decisions, with and without root
/// on the table; cancel clears the overlay and says nothing ran.
#[test]
fn restore_confirm_key_decisions() {
    let mut s = st();
    let confirm = |offer_root: bool| RestoreConfirm {
        included: vec![("root".into(), "tar".into(), "/".into())],
        skipped: vec![("home".into(), "tar".into(), "not writable".into())],
        offer_root,
        sudo_note: false,
        baremetal: false,
        capacity_note: None,
    };
    // root on the table (non-root user, something skipped)
    s.restore_confirm = Some(confirm(true));
    assert!(matches!(restore_confirm_key(&mut s, KeyCode::Char('y')), ConfirmKeyResult::Elevate));
    assert!(matches!(restore_confirm_key(&mut s, KeyCode::Char('s')), ConfirmKeyResult::Spawn));
    assert!(matches!(restore_confirm_key(&mut s, KeyCode::Char('n')), ConfirmKeyResult::Stay));
    assert!(s.restore_confirm.is_none(), "cancel clears the overlay");
    assert!(s.msg.contains("cancelled"), "{}", s.msg);
    // no root on the table: y spawns, s is a no-op with a message
    s.restore_confirm = Some(confirm(false));
    assert!(matches!(restore_confirm_key(&mut s, KeyCode::Char('y')), ConfirmKeyResult::Spawn));
    s.restore_confirm = Some(confirm(false));
    assert!(matches!(restore_confirm_key(&mut s, KeyCode::Char('s')), ConfirmKeyResult::Stay));
    assert!(s.msg.contains("no root option"), "{}", s.msg);
    // Esc cancels too
    s.restore_confirm = Some(confirm(true));
    assert!(matches!(restore_confirm_key(&mut s, KeyCode::Esc), ConfirmKeyResult::Stay));
    assert!(s.restore_confirm.is_none());
}

/// Enter guards: no day / nothing selected / already running — each with
/// its own message; the overlay never opens on a guard.
#[test]
fn begin_confirm_guards() {
    let mut s = st();
    restore_begin_confirm(&mut s);
    assert!(s.msg.contains("no day loaded"), "{}", s.msg);
    assert!(s.restore_confirm.is_none());

    let day = synth("guards", MANIFEST, FILES);
    loaded(&mut s, &day);
    // toggle every includable source out (root, home, creds)
    for idx in 0..3 {
        cursor_to_source(&mut s, idx);
        restore_toggle(&mut s);
    }
    restore_begin_confirm(&mut s);
    assert!(s.msg.contains("nothing selected"), "{}", s.msg);
    assert!(s.restore_confirm.is_none());
    // the running guard wins over everything
    s.restore_running = true;
    restore_begin_confirm(&mut s);
    assert!(s.msg.contains("already running"), "{}", s.msg);
    std::fs::remove_dir_all(&day).ok();
}

/// Happy path: Enter prepares the selection (targets probed as the current
/// uid) and the overlay lists included + skipped. `/proc/...` targets are
/// never creatable (even as root) → deterministic skip; a borg source in
/// the selection sets sudo_note when not root.
#[test]
fn begin_confirm_happy_and_skip_listing() {
    let ok_target = std::env::temp_dir().join(format!("keel-8e-ok-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ok_target);
    let repo = std::env::temp_dir().join(format!("keel-8e-borgrepo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&repo);
    std::fs::create_dir_all(&repo).unwrap();
    let manifest = format!(
        "\
host: testbox
completed_utc: 2026-12-14T22:00:00Z
complete: true
entries:
- name: ok
  source: /srv/ok
  category: data
  kind: tree
  methods:
  - engine: tar
    ok: true
    stream_rel: ok.tar.zst
    raw_bytes: 64
- name: locked
  source: /srv/locked
  category: data
  kind: tree
  methods:
  - engine: tar
    ok: true
    stream_rel: locked.tar.zst
    raw_bytes: 64
- name: borgsrc
  source: /srv/borgsrc
  category: data
  kind: tree
  methods:
  - engine: borg
    ok: true
    stream_rel: null
    archive: borgsrc-2026-12-14
    repo: {repo}
",
        repo = repo.display()
    );
    let day = synth("confirm", &manifest, &["ok.tar.zst", "locked.tar.zst"]);
    let mut s = st();
    loaded(&mut s, &day);
    // target overrides: ok → temp (runnable everywhere), locked → /proc
    // (never creatable, even as root), borgsrc keeps its captured path.
    cursor_to_source(&mut s, 0);
    set_target(&mut s, &ok_target.to_string_lossy());
    cursor_to_source(&mut s, 1);
    set_target(&mut s, "/proc/keel-restore-test-skip");
    restore_begin_confirm(&mut s);
    let c = s.restore_confirm.as_ref().expect("overlay open");
    assert_eq!(c.included.len(), 3, "all three included");
    assert!(c.skipped.iter().any(|x| x.0 == "locked"), "proc target skipped: {:?}", c.skipped);
    assert!(!c.skipped.iter().any(|x| x.0 == "ok"), "temp target runnable");
    assert_eq!(c.offer_root, !s.is_root && !c.skipped.is_empty());
    assert_eq!(c.sudo_note, !s.is_root, "borg in selection + not root");
    assert!(s.msg.contains("confirm"), "{}", s.msg);
    std::fs::remove_dir_all(&day).ok();
    std::fs::remove_dir_all(&ok_target).ok();
    std::fs::remove_dir_all(&repo).ok();
}
/// The live-env force (field report 2026-12-19: the E-toggle message said
/// "FORCED" but nothing ever auto-forced). The force fires at day load
/// when the env probe says live; E stays the override both ways.
#[test]
fn force_baremetal_live_and_overrides() {
    let day = synth("forcetest", MANIFEST, FILES);

    // Live env, fresh state → force APPLIES at day load.
    let mut s = st();
    s.restore_baremetal_disk = Some(PathBuf::from("/dev/sda"));
    let reason = force_baremetal_if_live(&mut s, || Some("root fs is squashfs".into()));
    assert_eq!(reason.as_deref(), Some("root fs is squashfs"));
    assert!(s.restore_baremetal);
    assert!(
        s.restore_baremetal_disk.is_none(),
        "force resets the picked disk (flow restarts at the picker)"
    );

    // Installed env → no force.
    let mut s = st();
    assert!(force_baremetal_if_live(&mut s, || None).is_none());
    assert!(!s.restore_baremetal);

    // Live env but bare-metal already ON (E pressed earlier) → force is a
    // no-op and reports None (the day-loaded message keeps the normal
    // wording instead of claiming a fresh force).
    let mut s = st();
    s.restore_baremetal = true;
    assert!(force_baremetal_if_live(&mut s, || Some("root fs is overlay".into())).is_none());
    assert!(s.restore_baremetal);
    std::fs::remove_dir_all(&day).ok();
}

/// End-to-end through the day-load path: with a LIVE probe the loaded day
/// starts in bare-metal mode and the message names the reason; with the
/// installed-env probe nothing is forced (the public `restore_load_day`
/// wires the real probe — this exercises the same inner fn the prompt,
/// browse and scan-picker all funnel through).
#[test]
fn restore_load_day_live_probe_forces_and_installed_does_not() {
    let day = synth("forcee2e", MANIFEST, FILES);

    // Live probe → forced at load, reason in the message.
    let mut s = st();
    let ok = restore_load_day_with_probe(&mut s, &day.to_string_lossy(), || {
        Some("root fs is squashfs".into())
    });
    assert!(ok);
    assert!(s.restore_baremetal, "live env must force bare-metal at day load");
    assert!(s.msg.contains("LIVE ENVIRONMENT"), "{}", s.msg);
    assert!(s.msg.contains("root fs is squashfs"), "{}", s.msg);

    // Installed probe → normal mode, normal message.
    let mut s = st();
    let ok = restore_load_day_with_probe(&mut s, &day.to_string_lossy(), || None);
    assert!(ok);
    assert!(!s.restore_baremetal);
    assert!(s.msg.contains("day loaded"), "{}", s.msg);
    assert!(!s.msg.contains("LIVE ENVIRONMENT"), "{}", s.msg);
    std::fs::remove_dir_all(&day).ok();
}

/// Full-screen render helper (Kyo 16:30 regressions): buffer as per-row
/// symbol strings; the menu is cleared by design.
fn screen_rows(st: &mut State, w: u16, h: u16) -> Vec<String> {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    st.menu = None;
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| crate::tui::render::render(f, st)).unwrap();
    let buf = term.backend().buffer().clone();
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf[(x, y)].symbol())
                .collect()
        })
        .collect()
}

/// Kyo 16:30: restore mode is self-contained — a single-tab scope shows
/// NO tab bar at all (the status bar is the top row) and no tab hits
/// exist to click through.
#[test]
fn restore_scope_hides_the_tab_bar() {
    let mut s = st();
    s.tab_scope = crate::tui::state::TabScope::Restore;
    s.tab = 3;
    let rows = screen_rows(&mut s, 120, 30);
    assert!(rows[0].contains("keel"), "row0 = status bar, got:\n{}", rows[0]);
    assert!(
        !s.hits
            .rows
            .iter()
            .any(|r| r.kind == crate::tui::buttons::RowKind::Tab),
        "no tab hits in a single-tab scope"
    );
}

/// Kyo 16:30: while a restore run streams, the restore tab grows a live
/// output strip — the tail of the run events + the log-file pointer (the
/// shared log tab is out of the restore scope now).
#[test]
fn restore_run_grows_a_live_output_strip() {
    let day = synth("strip", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    s.tab_scope = crate::tui::state::TabScope::Restore;
    s.tab = 3;
    s.running = true;
    s.log_restore = true;
    s.events.push(Line::from("restoring root …"));
    s.events.push(Line::from("restoring home …"));
    let rows = screen_rows(&mut s, 120, 40);
    let all = rows.join("\n");
    assert!(
        all.contains("live run output"),
        "strip title missing:\n{all}"
    );
    assert!(
        all.contains("keel-restore-run.log"),
        "log-file pointer missing:\n{all}"
    );
    assert!(
        all.contains("restoring home …"),
        "tail line missing:\n{all}"
    );
    // And the tab bar stays hidden while the strip runs.
    assert!(rows[0].contains("keel"), "row0 = status bar, got:\n{}", rows[0]);
    std::fs::remove_dir_all(&day).ok();
}


// ---- inc ④ (Kyo 12-21): DAY-FIRST restore ------------------------------------

/// Entering restore mode with a day already loaded must NOT re-scan under
/// the user's feet — the loaded day stays, no picker, no no-source flip.
#[test]
fn enter_mode_keeps_a_loaded_day() {
    let day = synth("enterkeep", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    scanpicker::restore_enter_mode(&mut s);
    let rd = s.restore.as_ref().unwrap();
    assert_eq!(rd.day.day_dir, day, "the loaded day must survive mode entry");
    assert!(!s.restore_no_source);
    assert!(s.restore_scan.is_none(), "no picker over a loaded day");
    std::fs::remove_dir_all(&day).ok();
}

/// Entering restore mode WITHOUT a day runs the discovery — the outcome is
/// either the picker (days found on this machine) or the no-source panel.
/// What must NOT happen is silence (the old guidance-only flow).
#[test]
fn enter_mode_without_a_day_runs_discovery() {
    let mut s = st();
    scanpicker::restore_enter_mode(&mut s);
    assert!(
        s.restore_scan.is_some() || s.restore_no_source,
        "entering restore mode must surface days or the no-source panel"
    );
}

/// The friendly "connect + mount the backup source" screen (Kyo 12-21):
/// title, the steps (Kyo 17:05: [d] at the SAME indent as [r] — numbered
/// 2./3.), and the panel's actions as REAL BUTTONS (Kyo 17:05: "where are
/// the buttons though?").
#[test]
fn no_source_panel_renders_the_connect_prompt() {
    let mut s = st();
    s.tab_scope = crate::tui::state::TabScope::Restore;
    s.tab = 3;
    s.restore_no_source = true;
    let rows = screen_rows(&mut s, 120, 40);
    let all = rows.join("\n");
    assert!(
        all.contains("no backup source found"),
        "panel title missing:\n{all}"
    );
    assert!(
        all.contains("connect the backup drive"),
        "step 1 (connect) missing:\n{all}"
    );
    assert!(all.contains("[r]"), "retry key missing:\n{all}");
    assert!(all.contains("[d]"), "manual-path key missing:\n{all}");
    // The indent fix: [d] sits on its own numbered step, not one level
    // deeper than [r].
    assert!(
        all.contains("3.  [d]"),
        "[d] step not de-indented:\n{all}"
    );
    // The buttons (Kyo 17:05).
    assert!(all.contains("Search again (r)"), "search button missing:\n{all}");
    assert!(all.contains("Scan days (d)"), "scan-days button missing:\n{all}");
    assert!(all.contains("Back (ESC)"), "back button missing:\n{all}");
    let cmds: Vec<&str> = s.hits.btns.iter().map(|b| b.cmd.as_str()).collect();
    for want in ["rst:back", "rst:find", "rst:day"] {
        assert!(cmds.contains(&want), "button hit `{want}` not registered: {cmds:?}");
    }
}

/// The resume face (picker closed without a selection, no day loaded):
/// offers the same two paths, no "no source" accusation.
#[test]
fn resume_panel_offers_r_and_d() {
    let mut s = st();
    s.tab_scope = crate::tui::state::TabScope::Restore;
    s.tab = 3;
    let rows = screen_rows(&mut s, 120, 40);
    let all = rows.join("\n");
    assert!(
        all.contains("pick a backup day"),
        "panel title missing:\n{all}"
    );
    assert!(all.contains("[r]"), "retry key missing:\n{all}");
    assert!(!all.contains("no backup source found"), "not the no-source face:\n{all}");
}

/// With a day loaded, the bottom of the tab is a BUTTON BAR (Kyo 17:05:
/// "replace everything with buttons … everywhere") — "Another day" is a
/// first-class button, and the retired keys (`f` find roots, `m` method)
/// are gone from every surface.
#[test]
fn day_loaded_view_has_a_button_bar() {
    let day = synth("hintday", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    s.tab_scope = crate::tui::state::TabScope::Restore;
    s.tab = 3;
    let rows = screen_rows(&mut s, 120, 40);
    let all = rows.join("\n");
    assert!(all.contains("Another day"), "another-day button missing:\n{all}");
    assert!(all.contains("Browse (b)"), "browse button missing:\n{all}");
    assert!(all.contains("Start restore"), "start button missing:\n{all}");
    assert!(all.contains("Back (ESC)"), "back button missing:\n{all}");
    assert!(all.contains("restorable"), "restorable count moved into the title:\n{all}");
    assert!(!all.contains("f find roots"), "retired f key gone:\n{all}");
    assert!(!all.contains("m method"), "retired m key gone:\n{all}");
    let cmds: Vec<&str> = s.hits.btns.iter().map(|b| b.cmd.as_str()).collect();
    for want in ["rst:back", "rst:another", "rst:browse", "rst:bm", "rst:start"] {
        assert!(cmds.contains(&want), "button hit `{want}` not registered: {cmds:?}");
    }
    std::fs::remove_dir_all(&day).ok();
}

/// The `rst:` button commands mirror the keyboard (Kyo 17:05): `rst:another`
/// runs the AUTOMATIC day scan (bug 3b1e608-1 — the day-dir text prompt is
/// retired); while an overlay owns the screen the buttons underneath must
/// NOT fire.
#[test]
fn rst_button_commands_mirror_the_keyboard() {
    let day = synth("rstbtn", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    s.tab_scope = crate::tui::state::TabScope::Restore;
    s.tab = 3;
    // With an overlay open (target-edit prompt), the buttons underneath
    // are dead — INCLUDING rst:another (bug 3b1e608-1: it now runs the
    // automatic discovery scan; the scan itself is non-hermetic — it
    // probes real mounts — so its wiring is covered by the scanpicker
    // tests + field test, not by firing it here).
    s.restore_prompt = Some(RestorePrompt {
        title: "t".into(),
        chars: vec![],
        cursor: 0,
        purpose: RestorePurpose::Target(0),
    });
    crate::tui::mouse::fire_command(&mut s, "rst:browse");
    assert!(s.browse.is_none(), "rst:browse must not fire under an overlay");
    crate::tui::mouse::fire_command(&mut s, "rst:start");
    assert!(s.restore_confirm.is_none(), "rst:start must not fire under an overlay");
    crate::tui::mouse::fire_command(&mut s, "rst:another");
    assert!(s.restore_scan.is_none(), "rst:another must not fire under an overlay");
    // Closing the prompt re-arms them.
    s.restore_prompt = None;
    crate::tui::mouse::fire_command(&mut s, "rst:bm");
    assert!(s.restore_baremetal, "rst:bm toggles bare-metal");
    std::fs::remove_dir_all(&day).ok();
}

/// Kyo 2026-12-21 (space safety net): payload_bytes sums the ACTIVE
/// method's raw_bytes over the included sources — the original (what lands
/// on disk) size, not the stored/stream size. MANIFEST: root's preferred
/// method is btrfs-send (4096), home is tar (2048), creds is plain with NO
/// raw_bytes (→ counted as unknown, not silently zero), gpt is a bare-metal
/// item (→ excluded in bare-metal mode).
#[test]
fn payload_bytes_sums_active_methods() {
    let day = synth("payload", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    let rd = s.restore.clone().unwrap();
    let (total, missing) = payload_bytes(&rd, true);
    assert_eq!((total, missing), (4096 + 2048, 1), "btrfs-send + tar, creds unknown, gpt excluded");
    // File-restore mode carries the same selection (gpt is never included —
    // restorable() is false for bare-metal items) — same total.
    let (total2, missing2) = payload_bytes(&rd, false);
    assert_eq!((total2, missing2), (4096 + 2048, 1));
    std::fs::remove_dir_all(&day).ok();
}

/// The bare-metal capacity verdict: block only on a KNOWN disk that the
/// payload provably exceeds; an unknown disk size skips the check (fail-
/// open — the picker already validated the disk exists).
#[test]
fn baremetal_capacity_verdict() {
    assert!(
        baremetal_capacity_block(100, Some(50)).is_some(),
        "payload bigger than the disk must block before the wipe"
    );
    assert!(baremetal_capacity_block(50, Some(50)).is_none(), "exact fit passes");
    assert!(baremetal_capacity_block(49, Some(50)).is_none());
    assert!(
        baremetal_capacity_block(100, None).is_none(),
        "unknown disk size skips the check"
    );
    let msg = baremetal_capacity_block(100, Some(50)).unwrap();
    assert!(msg.contains("does not fit"), "{msg}");
}
