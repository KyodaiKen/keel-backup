//! P8 Inc 8e.3: borg mount / browse — a drillable overlay over a mounted
//! borg archive, opened with `b` on a SOURCE row of the restore tab.
//!
//! Flow: the ACTIVE method of the source must be a restorable borg method
//! (repo + archive resolved) → env-only passphrase gate (same posture as
//! restore, Kyo 2026-12-15) → `borg mount <repo>::<archive>` at a fresh
//! temp mount point → the overlay lists the archive tree.
//!
//! Keys (the overlay layer consumes ALL of them, so no quit path can ever
//! leave a mount behind): ↑↓ move · Enter descend · Backspace ascend (at
//! the archive root = close) · r refresh · q/Esc/Ctrl+C close + unmount.
//! A keel CRASH can still leave a mount — the close message names the
//! mount point for manual cleanup (`fusermount3 -u <mnt>`).
//!
//! Symlinks are listed as plain files (v1: no symlink following). One
//! browse at a time; the mount blocks ~1-3 s (same tolerance as prepare).

use std::path::{Path, PathBuf};

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use keel_core::borg;
use keel_core::engine::{human, ts_utc};
use crate::tui::buttons::{self, button_width, wrap_buttons, BtnSpec};
use crate::tui::modals::overlay;
use crate::tui::state::State;

/// One entry of the current directory inside the mounted archive.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BrowseEntry {
    pub(crate) name: String,
    pub(crate) is_dir: bool,
    /// File size in bytes (0 for directories — dirs have no meaningful
    /// size on a FUSE mount).
    pub(crate) size: u64,
}

/// The open overlay's state. `cwd` is RELATIVE to `mnt` (empty = archive
/// root); `depth` counts directory levels below the root (0 = root, where
/// Backspace closes instead of ascending).
#[derive(Debug, Clone)]
pub(crate) struct BrowseState {
    /// Source name (title + nothing else — display only).
    pub(crate) source: String,
    /// The mount point (cleanup hint lives with it).
    pub(crate) mnt: PathBuf,
    /// Current directory, relative to `mnt`.
    pub(crate) cwd: PathBuf,
    pub(crate) entries: Vec<BrowseEntry>,
    pub(crate) sel: usize,
    pub(crate) depth: usize,
}

/// Directory listing for the overlay: DIRECTORIES FIRST, then files, each
/// group alphabetical. Symlinks count as files (v1 — no following).
pub(crate) fn list_dir(p: &Path) -> std::io::Result<Vec<BrowseEntry>> {
    let mut entries: Vec<BrowseEntry> = std::fs::read_dir(p)?
        .filter_map(|e| e.ok())
        .map(|e| {
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let size = if is_dir {
                0
            } else {
                e.metadata().map(|m| m.len()).unwrap_or(0)
            };
            BrowseEntry {
                name: e.file_name().to_string_lossy().into_owned(),
                is_dir,
                size,
            }
        })
        .collect();
    entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(entries)
}

pub(crate) fn browse_up(st: &mut BrowseState) {
    st.sel = st.sel.saturating_sub(1);
}

pub(crate) fn browse_down(st: &mut BrowseState) {
    if !st.entries.is_empty() {
        st.sel = (st.sel + 1).min(st.entries.len() - 1);
    }
}

/// Descend into the selected directory (no-op on files and on empty dirs).
pub(crate) fn browse_enter(st: &mut BrowseState) {
    let Some(e) = st.entries.get(st.sel) else { return };
    if !e.is_dir {
        return;
    }
    st.cwd = st.cwd.join(&e.name);
    st.entries = list_dir(&st.mnt.join(&st.cwd)).unwrap_or_default();
    st.sel = 0;
    st.depth += 1;
}

/// Ascend one level. Returns `false` at the archive root — the caller then
/// CLOSES (the layer treats a root Backspace as close).
pub(crate) fn browse_back(st: &mut BrowseState) -> bool {
    if st.depth == 0 {
        return false;
    }
    let mut cwd = std::mem::take(&mut st.cwd);
    cwd.pop();
    st.cwd = cwd;
    st.entries = list_dir(&st.mnt.join(&st.cwd)).unwrap_or_default();
    st.sel = 0;
    st.depth -= 1;
    true
}

/// Re-read the current directory (the archive can change under us — borg
/// mount is a live view of the repo). Clamps the cursor.
pub(crate) fn browse_refresh(st: &mut BrowseState) {
    st.entries = list_dir(&st.mnt.join(&st.cwd)).unwrap_or_default();
    if st.entries.is_empty() {
        st.sel = 0;
    } else {
        st.sel = st.sel.min(st.entries.len() - 1);
    }
}

/// Fresh mount-point path: `<tmp>/keel-browse-<sanitized-source>-<UTC ts>`.
/// The timestamp makes collisions near-impossible; the busy check in
/// [`borg::mount_for_browse`] still guards the (impossible) reuse.
pub(crate) fn browse_mount_point(source: &str) -> PathBuf {
    let safe: String = source
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    std::env::temp_dir().join(format!("keel-browse-{safe}-{}", ts_utc()))
}

/// `b` on the restore tab: mount the source's borg archive and open the
/// overlay. Bug 3b1e608-4 (Kyo): the source is IMPLIED from the cursor —
/// a METHOD row browses through its PARENT source using THAT method (not
/// the active one); a source row uses its active method. Every refusal
/// lands in `st.msg` — nothing is mounted on a refusal, and an existing
/// browse is never stacked.
pub(crate) fn restore_begin_browse(st: &mut State) {
    if st.browse.is_some() {
        st.msg = "already browsing — close it first (q)".into();
        return;
    }
    let Some(rd) = st.restore.as_ref() else {
        st.msg = "no day loaded — press d first".into();
        return;
    };
    // The cursor row decides: a method row carries its parent source idx
    // + the clicked engine; a source row falls back to its active method.
    let (idx, active) = match rd.method_at_sel() {
        Some((idx, engine)) => (idx, engine),
        None => match rd.source_at_sel() {
            Some(idx) => (idx, rd.srcs[idx].method.clone()),
            None => {
                st.msg = "b needs a loaded day".into();
                return;
            }
        },
    };
    let src = &rd.day.sources[idx];
    let Some(m) = src.methods.iter().find(|m| m.engine == active && m.restorable()) else {
        st.msg = format!("source '{}' has no restorable '{active}' method to browse", src.name);
        return;
    };
    if m.engine != "borg" {
        st.msg = format!("browse needs the borg method — '{}' uses '{active}'", src.name);
        return;
    }
    let (Some(repo), Some(archive)) = (m.repo.as_deref(), m.archive.as_deref()) else {
        st.msg = format!("borg method of '{}' has no repo/archive — cannot browse", src.name);
        return;
    };
    // Env-only passphrase gate (Kyo 2026-12-15): same posture as restore —
    // keel never prompts; the borg child inherits the env. The full help
    // text is for the CLI path; the status bar gets the short version.
    if borg::require_restore_passphrase().is_err() {
        st.msg = "no borg passphrase in env — export BORG_PASSPHRASE (or BORG_PASSCOMMAND) and retry".into();
        return;
    }
    let mnt = browse_mount_point(&src.name);
    if let Err(e) = borg::mount_for_browse(repo, archive, &mnt) {
        st.msg = format!("browse mount failed: {e:#}");
        return;
    }
    let entries = match list_dir(&mnt) {
        Ok(e) => e,
        Err(e) => {
            // Mounted but unreadable — clean up again, never strand it.
            let _ = borg::unmount_for_browse(&mnt);
            st.msg = format!("cannot list the mounted archive: {e:#}");
            return;
        }
    };
    st.msg = format!("browsing {} — q closes (unmounts)", src.name);
    st.browse = Some(BrowseState {
        source: src.name.clone(),
        mnt,
        cwd: PathBuf::new(),
        entries,
        sel: 0,
        depth: 0,
    });
}

/// Close the overlay: unmount + drop the mount-point dir. An unmount
/// failure still closes (keel never spins on a stuck FUSE mount) — the
/// message then names the mount point for manual cleanup.
pub(crate) fn restore_browse_close(st: &mut State) {
    let Some(b) = st.browse.take() else { return };
    match borg::unmount_for_browse(&b.mnt) {
        Ok(()) => st.msg = format!("browse closed — {} unmounted", b.mnt.display()),
        Err(e) => st.msg = format!(
            "unmount failed ({e:#}) — clean up manually: fusermount3 -u {}",
            b.mnt.display()
        ),
    }
}

// ---------------------------------------------------------------------------
// Render
// ---------------------------------------------------------------------------

/// eb158ad#B1: open the system's file manager at the CURRENT browse path
/// (the mounted archive's directory). Best-effort: the spawn failure
/// lands in `st.msg`; the mount is never touched.
pub(crate) fn browse_open_files(st: &mut State) {
    let Some(b) = st.browse.as_ref() else { return };
    let path = b.mnt.join(&b.cwd);
    match std::process::Command::new("xdg-open")
        .arg(&path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => st.msg = format!("opened {} in the file manager", path.display()),
        Err(e) => st.msg = format!("xdg-open failed ({e}) — no file manager available"),
    }
}

/// Truncate to `max` chars with an ellipsis (display-only).
fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let t: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{t}…")
}

pub(crate) fn render_browse(f: &mut Frame, st: &mut State, area: Rect) {
    // Snapshot the layout state FIRST — the button bar at the end needs
    // `&mut st.hits`, and the `st.browse` borrow must be dead by then
    // (scan-picker / cand-builder idiom).
    const MAX_ROWS: usize = 12;
    let (cwd_line, entry_lines, rows, start, shown, w, title) = {
        let Some(b) = st.browse.as_ref() else { return };
        let total = b.entries.len();
        // Window rows around the cursor (same idiom as the prompt buffer):
        // interior lines = cwd, blank, rows, blank.
        let inner_h = area.height.saturating_sub(2) as usize;
        let rows = if total == 0 {
            1 // the "(empty)" placeholder still occupies a row
        } else {
            total.min(MAX_ROWS).min(inner_h.saturating_sub(4).max(1))
        };
        let start = if total == 0 { 0 } else { b.sel.saturating_sub(rows.saturating_sub(1)) };
        let end = (start + rows).min(total);
        let w = area.width.saturating_sub(4).clamp(40, 100);
        let maxw = w.saturating_sub(4) as usize;
        // Current path (full: mount point + cwd) + window indicator.
        let mut cwd_line = format!("  {}", b.mnt.join(&b.cwd).display());
        if total > rows {
            cwd_line.push_str(&format!("   [{}/{}]", end.saturating_sub(start).min(rows), total));
        }
        let cwd_line = Line::styled(
            cut(&cwd_line, maxw),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        );
        let mut entry_lines: Vec<Line> = Vec::new();
        if total == 0 {
            entry_lines.push(Line::styled("  (empty)", Style::default().fg(Color::DarkGray)));
        } else {
            for (i, e) in b.entries[start..end].iter().enumerate() {
                let idx = start + i;
                let sel = idx == b.sel;
                let base = Style::default();
                let mut text = format!("  {}", e.name);
                if e.is_dir {
                    text.push('/');
                } else {
                    text.push_str(&format!("  {}", human(e.size)));
                }
                let mut style = if e.is_dir {
                    base.fg(Color::Cyan)
                } else {
                    base.fg(Color::White)
                };
                if sel {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                entry_lines.push(Line::styled(cut(&text, maxw), style));
            }
        }
        (cwd_line, entry_lines, rows, start, end - start, w, b.source.clone())
    };

    // ---- buttons (eb158ad#B1) --------------------------------------------
    // Every verb of the overlay becomes a real button (the standing
    // "buttons everywhere" directive); the keyboard shortcuts keep
    // working in parallel (Esc/^C still close too).
    let btns = vec![
        BtnSpec::new("browse:open", "Open", None).with_hint(" (enter)"),
        BtnSpec::new("browse:up", "Up", None).with_hint(" (backspace)"),
        BtnSpec::new("browse:refresh", "Refresh", Some('r')),
        BtnSpec::new("browse:files", "Files", Some('f')),
        BtnSpec::new("browse:close", "Close", Some('q')),
    ];
    let widths: Vec<u16> = btns.iter().map(|b| button_width(&b.text())).collect();
    let btn_rows = wrap_buttons(&widths, w.saturating_sub(2)).len().max(1) as u16;
    let bar_h = btn_rows * 3 + btn_rows.saturating_sub(1);
    let h = (rows as u16 + 5 + bar_h).min(area.height);

    let parea = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed.
    st.hits.overlay_rects.push(parea);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(cwd_line);
    lines.push(Line::from(Span::raw("")));
    lines.extend(entry_lines);
    lines.push(Line::from(Span::raw("")));

    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(format!(" browse {title} "))
            .border_style(Style::default().fg(Color::Yellow)),
        lines,
        true,
        (0, 0),
    );

    // ---- clickable rows + button bar (eb158ad#B1) --------------------------
    // Rows register as BrowseEntry (click-to-select — the mouse contract's
    // SELECT half); the bar fires the verbs (click-release inside).
    for ii in start..(start + shown) {
        buttons::register_row(
            &mut st.hits,
            buttons::RowKind::BrowseEntry,
            ii,
            Rect::new(
                parea.x + 1,
                parea.y + 3 + (ii - start) as u16,
                w.saturating_sub(2),
                1,
            ),
        );
    }
    let pressed = st.hits.pressed.clone();
    let hover = st.hits.hover.clone();
    buttons::draw_button_bar(
        f,
        &mut st.hits,
        Rect::new(
            parea.x + 1,
            parea.y + parea.height - 1 - bar_h,
            w.saturating_sub(2),
            bar_h + 1,
        ),
        &btns,
        pressed.as_deref(),
        hover.as_deref(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::restoretab::{restore_down, restore_load_day};

    /// Synth day dir with: `home` (restorable borg: repo dir + archive),
    /// `work` (tar only), `bonly` (borg, repo present, NO archive).
    /// Returns the day dir; the repo lives INSIDE it (`repo/`).
    fn borg_day(tag: &str) -> PathBuf {
        let day = std::env::temp_dir().join(format!("keel-8e3-browse-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&day);
        std::fs::create_dir_all(day.join("repo")).unwrap();
        std::fs::write(day.join("repo").join("config"), b"dummy").unwrap();
        std::fs::create_dir_all(day.join("work")).unwrap();
        std::fs::write(day.join("work").join("work.tar.zst"), vec![0u8; 16]).unwrap();
        let repo = day.join("repo").to_string_lossy().to_string();
        let manifest = format!(
            "\
host: testbox
completed_utc: 2026-12-15T00:00:00Z
complete: true
entries:
- name: home
  source: /home
  category: home
  kind: tree
  methods:
  - engine: borg
    ok: true
    repo: {repo}
    archive: testbox-home-2026-12-15
- name: work
  source: /work
  category: home
  kind: tree
  methods:
  - engine: tar
    ok: true
    stream_rel: work/work.tar.zst
    raw_bytes: 2048
- name: bonly
  source: /bonly
  category: extra
  kind: tree
  methods:
  - engine: borg
    ok: true
    repo: {repo}
"
        );
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        day
    }

    fn st() -> State {
        State::new(None)
    }

    fn load(s: &mut State, day: &Path) {
        restore_load_day(s, &day.to_string_lossy());
    }

    /// Cursor down until it sits on source `idx`'s row.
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

    /// A temp tree (no mount involved) for the navigation tests.
    fn tree(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("keel-8e3-tree-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("bdir")).unwrap();
        std::fs::create_dir_all(base.join("adir")).unwrap();
        std::fs::write(base.join("adir").join("inner.txt"), b"x").unwrap();
        std::fs::write(base.join("zfile"), b"zz").unwrap();
        std::fs::write(base.join("afile"), b"a").unwrap();
        base
    }

    #[test]
    fn list_dir_sorts_dirs_first_alpha() {
        let base = tree("sort");
        let e = list_dir(&base).unwrap();
        let names: Vec<&str> = e.iter().map(|x| x.name.as_str()).collect();
        // dirs first (a < b), then files (a < z)
        assert_eq!(names, vec!["adir", "bdir", "afile", "zfile"]);
        assert!(e[0].is_dir && e[1].is_dir);
        assert!(!e[2].is_dir && !e[3].is_dir);
        assert_eq!(e[2].size, 1); // afile = 1 byte
        assert_eq!(e[3].size, 2); // zfile = 2 bytes
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn browse_navigation_descend_ascend_refresh() {
        let base = tree("nav");
        let mut b = BrowseState {
            source: "x".into(),
            mnt: base.clone(),
            cwd: PathBuf::new(),
            entries: list_dir(&base).unwrap(),
            sel: 0,
            depth: 0,
        };
        // sel 0 = adir (dirs first, alpha); down → bdir, up → adir.
        browse_down(&mut b);
        browse_up(&mut b);
        assert_eq!(b.entries[b.sel].name, "adir");
        browse_enter(&mut b);
        assert_eq!(b.depth, 1);
        assert_eq!(b.cwd, Path::new("adir"));
        assert_eq!(b.entries.len(), 1);
        assert_eq!(b.entries[0].name, "inner.txt");
        // Enter on a FILE is a no-op.
        browse_enter(&mut b);
        assert_eq!(b.depth, 1);
        // Backspace ascends.
        assert!(browse_back(&mut b));
        assert_eq!(b.depth, 0);
        assert_eq!(b.cwd, PathBuf::new());
        // At root, Backspace reports "close me".
        assert!(!browse_back(&mut b));
        // Refresh clamps the cursor (shrink the list under it).
        b.sel = 3;
        browse_refresh(&mut b);
        assert!(b.sel <= b.entries.len().saturating_sub(1));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn browse_close_unmount_fail_keeps_cleanup_hint() {
        // Nothing is mounted at this path → unmount fails → the overlay
        // still closes, and the msg names the manual cleanup.
        let mut s = st();
        s.browse = Some(BrowseState {
            source: "home".into(),
            mnt: std::env::temp_dir().join(format!("keel-8e3-nomount-{}", std::process::id())),
            cwd: PathBuf::new(),
            entries: vec![],
            sel: 0,
            depth: 0,
        });
        restore_browse_close(&mut s);
        assert!(s.browse.is_none());
        assert!(s.msg.contains("unmount failed"), "{}", s.msg);
        assert!(s.msg.contains("fusermount3 -u"), "{}", s.msg);
    }

    #[test]
    fn begin_browse_needs_a_day() {
        let mut s = st();
        restore_begin_browse(&mut s);
        assert!(s.browse.is_none());
        assert!(s.msg.contains("no day loaded"), "{}", s.msg);
    }

    #[test]
    fn begin_browse_refusals() {
        let day = borg_day("refuse");
        let mut s = st();
        load(&mut s, &day);

        // Cursor on a METHOD row → bug 3b1e608-4: the source is IMPLIED
        // from the row (parent source + the clicked method) — the old
        // row-type refusal is gone. Where the flow lands depends on the
        // method state (restorable borg → the passphrase/mount gate;
        // else a later refusal). Either way: nothing opens, and it is
        // NOT the retired refusal.
        restore_down(&mut s); // row 0 = source home, row 1 = method borg
        assert!(s.restore.as_ref().unwrap().source_at_sel().is_none());
        restore_begin_browse(&mut s);
        assert!(s.browse.is_none());
        assert!(!s.msg.contains("source row"), "retired refusal still present: {}", s.msg);

        // `work` = tar source → "needs the borg method".
        cursor_to_source(&mut s, 1);
        restore_begin_browse(&mut s);
        assert!(s.browse.is_none());
        assert!(s.msg.contains("needs the borg method"), "{}", s.msg);

        // `bonly` = borg without archive → "no repo/archive".
        cursor_to_source(&mut s, 2);
        restore_begin_browse(&mut s);
        assert!(s.browse.is_none());
        assert!(s.msg.contains("no repo/archive"), "{}", s.msg);

        let _ = std::fs::remove_dir_all(&day);
    }

    #[test]
    fn begin_browse_borg_gate_or_mount() {
        // The full borg path: either the passphrase gate refuses (no env
        // source — the common case in CI), or the gate passes and the MOUNT
        // fails (fake repo / no borg binary) — either way nothing opens.
        // Env-robust: the assertion holds in both worlds.
        let day = borg_day("gate");
        let mut s = st();
        load(&mut s, &day);
        cursor_to_source(&mut s, 0);
        restore_begin_browse(&mut s);
        assert!(s.browse.is_none(), "browse must not open: {}", s.msg);
        let env_clean = std::env::var("BORG_PASSPHRASE").map(|v| v.is_empty()).unwrap_or(true)
            && std::env::var("BORG_PASSCOMMAND").map(|v| v.is_empty()).unwrap_or(true);
        if env_clean {
            assert!(s.msg.contains("passphrase"), "{}", s.msg);
        }
        let _ = std::fs::remove_dir_all(&day);
    }

    /// eb158ad#B1 render smoke: the browse overlay draws its buttons
    /// (Open/Up/Refresh/Files/Close — the standing "buttons everywhere"
    /// directive) and registers the entries as clickable BrowseEntry rows.
    #[test]
    fn browse_overlay_renders_buttons_and_rows() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let dir =
            std::env::temp_dir().join(format!("keel-browse-render-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("subdir")).unwrap();
        std::fs::write(dir.join("file.txt"), b"hello").unwrap();
        let mut st = State::new(None);
        st.menu = None;
        st.browse = Some(BrowseState {
            source: "test".into(),
            mnt: dir.clone(),
            cwd: PathBuf::new(),
            entries: list_dir(&dir).unwrap(),
            sel: 0,
            depth: 0,
        });
        let mut term = Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let buf = term.backend().buffer().clone();
        let all: String = (0..30)
            .map(|y| (0..100).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("browse test"), "overlay title missing:\n{all}");
        for b in ["Open", "Up", "Refresh", "Files", "Close"] {
            assert!(all.contains(b), "button {b} missing:\n{all}");
        }
        assert!(all.contains("file.txt"), "entries render:\n{all}");
        assert!(
            st
                .hits
                .rows
                .iter()
                .any(|r| r.kind == crate::tui::buttons::RowKind::BrowseEntry),
            "no BrowseEntry hits registered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}