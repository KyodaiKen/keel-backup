//! P9: backup-root day scan — find keel day dirs under a backup root.
//!
//! The ISO front door: on a live image there is no cwd day dir — keel has
//! to scan the backup SSD for day dirs and offer them for selection. The
//! walk is layout-agnostic (a day dir is *any* dir carrying a
//! `manifest.yaml`, at any depth up to `MAX_DEPTH`), because the backup
//! root may be the SSD root (`<root>/backups/<date>/<host>`) or the
//! `backups/` dir itself (`<root>/<date>/<host>`).
//!
//! Walk rules:
//! - a dir with `manifest.yaml` IS a day dir: recorded, never descended
//!   into (a day dir copied inside another must not double-report);
//! - hidden dirs (`.foo`) are skipped — day dirs are never hidden;
//! - symlinked dirs are skipped (never followed — no loops);
//! - borg repos are pruned without descending (`archivedir/` + `config`:
//!   the repo root signature — their chunk forests hold no day dirs and
//!   walking them would be slow);
//! - unreadable dirs are skipped silently (the ISO flow runs as root;
//!   a permission error on one subtree must not kill the scan).

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::model::MManifest;

/// Max depth below the scan root at which a dir still counts as a day
/// dir. Real layout: `<root>/backups/<date>/<host>/manifest.yaml` = the
/// host dir sits at depth 3; the cap leaves slack for reorganizations
/// without letting a scan wander a whole disk.
pub(crate) const MAX_DEPTH: usize = 5;

/// One day dir found by the scan, with its manifest metadata.
#[derive(Debug, Clone)]
pub(crate) struct FoundDay {
    pub(crate) day_dir: PathBuf,
    /// Manifest metadata — all `None` when the manifest is unreadable or
    /// does not parse (the dir still counts as a day-dir candidate: a
    /// damaged day may be exactly what the user needs to inspect).
    pub(crate) host: Option<String>,
    pub(crate) completed_utc: Option<String>,
    pub(crate) complete: Option<bool>,
    pub(crate) source_count: Option<usize>,
}

/// Scan `root` for keel day dirs, newest first.
pub(crate) fn scan_backups(root: &Path) -> Result<Vec<FoundDay>> {
    let meta = std::fs::metadata(root)
        .with_context(|| format!("scanning {}", root.display()))?;
    if !meta.is_dir() {
        bail!("{} is not a directory — point --scan at the backup root", root.display());
    }
    let mut out = Vec::new();
    walk(root, 0, &mut out);
    // Newest completed_utc first (ISO-8601 strings sort lexicographically);
    // unparseable manifests last; ties by path for a deterministic list.
    out.sort_by(|a, b| {
        let ka = a.completed_utc.as_deref().unwrap_or("");
        let kb = b.completed_utc.as_deref().unwrap_or("");
        kb.cmp(ka).then_with(|| a.day_dir.cmp(&b.day_dir))
    });
    Ok(out)
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<FoundDay>) {
    if dir.join("manifest.yaml").is_file() {
        out.push(read_found(dir));
        return;
    }
    if depth >= MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for e in entries.flatten() {
        // file_type() on a symlink reports the symlink, not the target —
        // symlinked dirs fall through here and are never followed.
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let name = e.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        if is_borg_repo(&e.path()) {
            continue;
        }
        subdirs.push(e.path());
    }
    subdirs.sort(); // deterministic visit order
    for s in &subdirs {
        walk(s, depth + 1, out);
    }
}

/// Borg repo root signature (borg init layout): an `archivedir/` dir plus
/// a `config` file. Pruned — the chunk forest beneath holds no day dirs.
fn is_borg_repo(dir: &Path) -> bool {
    dir.join("archivedir").is_dir() && dir.join("config").is_file()
}

fn read_found(dir: &Path) -> FoundDay {
    let mut found = FoundDay {
        day_dir: dir.to_path_buf(),
        host: None,
        completed_utc: None,
        complete: None,
        source_count: None,
    };
    // A damaged manifest must not lose the candidate — metadata stays None.
    if let Ok(text) = std::fs::read_to_string(dir.join("manifest.yaml")) {
        if let Ok(m) = serde_yaml::from_str::<MManifest>(&text) {
            found.host = Some(m.host);
            found.completed_utc = Some(m.completed_utc);
            found.complete = Some(m.complete);
            found.source_count = Some(m.entries.len());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("keel-scan-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn day(root: &Path, rel: &str, host: &str, completed: &str) -> PathBuf {
        let d = root.join(rel);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("manifest.yaml"),
            format!(
                "host: {host}\ncompleted_utc: {completed}\ncomplete: true\nentries:\n- name: root\n  source: /\n  category: os\n  methods: []\n"
            ),
        )
        .unwrap();
        d
    }

    #[test]
    fn finds_day_dirs_newest_first() {
        let root = fixture("order");
        day(&root, "backups/2026-12-01/box", "box", "2026-12-01T10:00:00Z");
        day(&root, "backups/2026-12-02/other", "other", "2026-12-02T10:00:00Z");
        day(&root, "backups/2026-12-02/box", "box", "2026-12-02T22:00:00Z");
        let out = scan_backups(&root).unwrap();
        assert_eq!(out.len(), 3);
        // newest completed first; same-day tie (box vs other) — wait, box
        // is 22:00 > other 10:00, so box leads regardless.
        assert_eq!(out[0].host.as_deref(), Some("box"));
        assert_eq!(out[0].completed_utc.as_deref(), Some("2026-12-02T22:00:00Z"));
        assert_eq!(out[1].host.as_deref(), Some("other"));
        assert_eq!(out[2].host.as_deref(), Some("box"));
        assert_eq!(out[0].source_count, Some(1));
        assert_eq!(out[0].complete, Some(true));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn same_day_ties_sort_by_path() {
        let root = fixture("ties");
        day(&root, "backups/2026-12-02/zeta", "zeta", "2026-12-02T10:00:00Z");
        day(&root, "backups/2026-12-02/alpha", "alpha", "2026-12-02T10:00:00Z");
        let out = scan_backups(&root).unwrap();
        assert_eq!(out[0].host.as_deref(), Some("alpha"));
        assert_eq!(out[1].host.as_deref(), Some("zeta"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn ignores_non_day_dirs_hidden_and_symlink_loops() {
        let root = fixture("skip");
        day(&root, "backups/2026-12-02/box", "box", "2026-12-02T10:00:00Z");
        // a plain dir without a manifest
        std::fs::create_dir_all(root.join("backups/2026-12-02/notes")).unwrap();
        // a hidden dir carrying a manifest — never a day dir
        let hidden = root.join("backups/.snapshots/2026-12-02");
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("manifest.yaml"), "host: ghost\n").unwrap();
        // a symlinked dir pointing back at the root — must not loop
        std::os::unix::fs::symlink(&root, root.join("backups/2026-12-02/loop")).unwrap();
        let out = scan_backups(&root).unwrap();
        assert_eq!(out.len(), 1, "got: {:?}", out.iter().map(|d| &d.day_dir).collect::<Vec<_>>());
        assert_eq!(out[0].host.as_deref(), Some("box"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn prunes_borg_repos_without_descending() {
        let root = fixture("borg");
        day(&root, "backups/2026-12-02/box", "box", "2026-12-02T10:00:00Z");
        // fake borg repo root: archivedir/ + config, with a chunk forest
        let repo = root.join("borg-test");
        std::fs::create_dir_all(repo.join("archivedir")).unwrap();
        std::fs::write(repo.join("config"), b"[config]").unwrap();
        let mut chunk = repo.join("chunks");
        std::fs::create_dir_all(&chunk).unwrap();
        for a in 0..4u8 {
            chunk = chunk.join(format!("{a:02x}"));
            std::fs::create_dir_all(&chunk).unwrap();
        }
        std::fs::write(chunk.join("deadbeef"), b"x").unwrap();
        let out = scan_backups(&root).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].host.as_deref(), Some("box"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn depth_cap_bounds_the_walk() {
        let root = fixture("depth");
        // exactly at the cap: found
        let mut at_cap = root.clone();
        for i in 0..MAX_DEPTH {
            at_cap = at_cap.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&at_cap).unwrap();
        std::fs::write(at_cap.join("manifest.yaml"), "host: cap\ncompleted_utc: x\ncomplete: true\nentries: []\n").unwrap();
        // one deeper: NOT found
        let mut past = at_cap.join("deeper");
        std::fs::create_dir_all(&past).unwrap();
        std::fs::write(past.join("manifest.yaml"), "host: past\ncompleted_utc: x\ncomplete: true\nentries: []\n").unwrap();
        let out = scan_backups(&root).unwrap();
        assert_eq!(out.len(), 1, "got: {:?}", out.iter().map(|d| &d.day_dir).collect::<Vec<_>>());
        assert_eq!(out[0].host.as_deref(), Some("cap"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn broken_manifest_still_lists_the_candidate() {
        let root = fixture("broken");
        let d = root.join("backups/2026-12-02/box");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("manifest.yaml"), "host: [this is not yaml").unwrap();
        let out = scan_backups(&root).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].day_dir, d);
        assert_eq!(out[0].host, None);
        assert_eq!(out[0].source_count, None);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn root_itself_may_be_the_day_dir() {
        let root = fixture("selfday");
        std::fs::write(
            root.join("manifest.yaml"),
            "host: self\ncompleted_utc: 2026-12-02T10:00:00Z\ncomplete: true\nentries: []\n",
        )
        .unwrap();
        let out = scan_backups(&root).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].day_dir, root);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_or_non_dir_root_is_an_error() {
        let root = fixture("badroot");
        assert!(scan_backups(&root.join("nope")).is_err());
        let f = root.join("file");
        std::fs::write(&f, b"x").unwrap();
        assert!(scan_backups(&f).is_err());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn empty_root_finds_nothing() {
        let root = fixture("empty");
        assert!(scan_backups(&root).unwrap().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }
}
