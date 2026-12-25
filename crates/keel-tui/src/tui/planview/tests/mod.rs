//! Planview tests, split by concern (split pass 2026-12-21): `model` =
//! row model / navigation / inline editing / actions; `layout` =
//! rendering / responsive layout / mouse wiring / toggle engine / guards.

use super::*;
use crate::tui::fields::FieldId;
use crate::tui::srcfields::SrcFieldId;
use crate::tui::state::State;

mod layout;
mod model;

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
