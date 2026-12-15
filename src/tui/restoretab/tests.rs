//! Restore-tab tests (P8 Inc 8e): the flat-row model, the selection state
//! (include / method / target), and the day-dir prompt. Hermetic — synth
//! day dirs in temp, no binaries run.

use super::*;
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
    restore_load_day(s, &day.to_string_lossy());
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

/// `m` cycles through the RESTORABLE methods only — the failed borg method
/// is never offered, and the cycle wraps. Single-method sources no-op.
#[test]
fn cycle_method_offers_restorable_only() {
    let day = synth("cycle", MANIFEST, FILES);
    let mut s = st();
    loaded(&mut s, &day);
    // root: restorable = [btrfs-send, tar] (borg failed at backup)
    cursor_to_source(&mut s, 0);
    restore_cycle_method(&mut s); // btrfs-send → tar
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].method, "tar");
    restore_cycle_method(&mut s); // tar → btrfs-send (wrap)
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].method, "btrfs-send");
    restore_cycle_method(&mut s);
    assert_eq!(s.restore.as_ref().unwrap().srcs[0].method, "tar");
    // single-method source: no-op with a message
    cursor_to_source(&mut s, 1); // home (tar only)
    restore_cycle_method(&mut s);
    assert!(s.msg.contains("only one restorable method"), "{}", s.msg);
    assert_eq!(s.restore.as_ref().unwrap().srcs[1].method, "tar");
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

/// Day-dir prompt: a bad path keeps the prompt open with the buffer intact;
/// a valid dir loads, clears the prompt, and remembers the dir for prefill.
#[test]
fn day_prompt_loads_and_rejects() {
    let day = synth("prompt", MANIFEST, FILES);
    let mut s = st();
    open_restore_day_prompt(&mut s);
    assert!(s.restore_prompt.is_some());
    // bad path → prompt stays, buffer intact, message explains
    let bad = "no/such/dir";
    s.restore_prompt.as_mut().unwrap().chars = bad.chars().collect();
    s.restore_prompt.as_mut().unwrap().cursor = bad.chars().count();
    restore_prompt_submit(&mut s);
    assert!(s.restore_prompt.is_some(), "bad path keeps the prompt open");
    assert_eq!(s.restore_prompt.as_ref().unwrap().chars.len(), bad.chars().count(), "buffer survives");
    assert!(s.msg.contains("not a directory"), "{}", s.msg);
    // valid path → loads, prompt gone, last-used remembered
    let path_str = day.to_string_lossy().to_string();
    s.restore_prompt.as_mut().unwrap().chars = path_str.chars().collect();
    s.restore_prompt.as_mut().unwrap().cursor = path_str.chars().count();
    restore_prompt_submit(&mut s);
    assert!(s.restore_prompt.is_none());
    assert_eq!(s.restore.as_ref().unwrap().day.host, "testbox");
    assert_eq!(s.last_restore_day, Some(day.clone()));
    // reopening prefills the last-used day dir
    open_restore_day_prompt(&mut s);
    assert_eq!(
        s.restore_prompt.as_ref().unwrap().chars.iter().collect::<String>(),
        day.to_string_lossy()
    );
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
    restore_load_day(&mut s, &dir.to_string_lossy());
    assert!(s.restore.is_none(), "no day loaded on rejection");
    assert!(s.msg.contains("manifest.yaml"), "{}", s.msg);
    std::fs::remove_dir_all(&dir).ok();
}