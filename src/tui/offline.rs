//! Bug 3b1e608-2 (Kyo): OFFLINE backup — when a LIVE environment is
//! detected, the plan's tree sources point at the LIVE system's paths,
//! so a "backup" would capture the live session instead of the installed
//! system (Kyo: "I can't start an offline backup"). The source disk
//! picker mounts the installed system's partition read-only and REMAPS
//! every absolute tree source onto the mount point (method (a) — Kyo
//! 2026-12-21: "the engine should use method (a)"). The profile on disk
//! is never touched — the remap lives in the in-memory plan only.
//!
//! eb158ad#B3: a PRISTINE live-host seed (never edited) is RE-SEEDED
//! against the mounted disk instead of remapped — its GPT source
//! auto-resolves to "/" (the live USB's overlay root: the build fails
//! outright, which is why `b` did nothing). The picker also opens at
//! startup in a live environment (on top of the greeting menu) and via
//! the [Source] button / `o`.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use crossterm::event::KeyCode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use crate::engine::human;
use crate::profile::{self, SourceSpec};
use crate::restore::discover::{self, MountCandidate};
use crate::suggest;
use crate::tui::buttons;
use crate::tui::modals::overlay;
use crate::tui::state::State;

/// The open offline source picker: candidate partitions (lsblk order) +
/// the cursor.
#[derive(Debug, Clone)]
pub(crate) struct OfflineSourcePicker {
    pub(crate) disks: Vec<MountCandidate>,
    pub(crate) sel: usize,
    /// The live-env reason that opened the picker (shown in the header).
    pub(crate) reason: String,
}

/// A mounted + remapped offline source (set after a successful pick;
/// the mount guard lives in the discovery held-guards registry — the
/// `/mnt/keel-*` sweep catches uncatchable leaks at the next restore).
#[derive(Debug, Clone)]
pub(crate) struct OfflineMount {
    pub(crate) dev: PathBuf,
    pub(crate) mnt: PathBuf,
}

// ---- key actions ---------------------------------------------------------------

/// `y` on the start confirm in a LIVE env (with no offline source yet):
/// enumerate unmounted filesystem partitions and open the picker.
pub(crate) fn open_source_picker(st: &mut State) {
    match fetch_source_disks() {
        Ok(disks) if !disks.is_empty() => {
            let reason = crate::tui::restoretab::disks::live_env_reason()
                .unwrap_or_else(|| "live environment".into());
            let n = disks.len();
            st.offline_picker = Some(OfflineSourcePicker { disks, sel: 0, reason });
            st.msg = format!(
                "live environment detected — pick the partition to back up ({n} found); Enter mounts + remaps the plan"
            );
        }
        Ok(_) => {
            st.msg = "no unmounted filesystem partitions found — mount the installed system's partition first (or its root is already mounted)".into();
        }
        Err(e) => {
            st.msg = format!("offline source scan failed: {e:#}");
        }
    }
}

/// lsblk → unmounted real-filesystem partitions (the discovery parser —
/// crypto/LVM/swap/mounted/loop/disk out).
pub(crate) fn fetch_source_disks() -> Result<Vec<MountCandidate>> {
    let out = std::process::Command::new("lsblk")
        .args(["-b", "-P", "-o", "NAME,PATH,FSTYPE,LABEL,SIZE,MOUNTPOINT,TYPE"])
        .output()
        .context("running lsblk")?;
    if !out.status.success() {
        bail!(
            "lsblk failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(discover::parse_unmounted_fs(&String::from_utf8_lossy(&out.stdout)))
}

pub(crate) fn offline_up(st: &mut State) {
    if let Some(p) = st.offline_picker.as_mut() {
        if p.sel > 0 {
            p.sel -= 1;
        }
    }
}

pub(crate) fn offline_down(st: &mut State) {
    if let Some(p) = st.offline_picker.as_mut() {
        p.sel = (p.sel + 1).min(p.disks.len().saturating_sub(1));
    }
}

/// `r`: re-run the partition scan (the cursor clamps to the new list).
pub(crate) fn offline_rescan(st: &mut State) {
    match fetch_source_disks() {
        Ok(disks) if !disks.is_empty() => {
            let n = disks.len();
            if let Some(p) = st.offline_picker.as_mut() {
                p.sel = p.sel.min(n.saturating_sub(1));
                p.disks = disks;
            }
            st.msg = format!("rescanned — {n} partition(s)");
        }
        Ok(_) => st.msg = "rescan found no unmounted partitions — the list is unchanged".into(),
        Err(e) => st.msg = format!("rescan failed: {e:#}"),
    }
}

/// Esc/q: close the picker. The start confirm stays armed — `y` reopens
/// the picker, `n`/Esc cancels the start.
pub(crate) fn offline_close(st: &mut State) {
    st.offline_picker = None;
    st.msg = "offline source picker closed — y reopens it, n cancels the start".into();
}

/// Enter: mount the picked partition read-only, remap the plan's tree
/// sources onto it, rebuild the plan. The mount guard is held ONLY after
/// a successful rebuild — any failure tears the mount down (guard drop)
/// and the picker stays open with the reason in the message.
pub(crate) fn offline_pick_enter(st: &mut State) {
    let Some(c) = st
        .offline_picker
        .as_ref()
        .and_then(|p| p.disks.get(p.sel))
        .cloned()
    else {
        return;
    };
    match mount_and_remap(st, &c) {
        Ok(()) => {
            st.offline_picker = None;
            // Read the record back (the persistent "offline mode is on"
            // state — the fields are what a future status indicator shows).
            if let Some(m) = st.offline_mount.as_ref() {
                st.msg = format!(
                    "offline source {} mounted at {} — plan rebuilt against the offline source (see the plan tab); y starts the backup",
                    m.dev.display(),
                    m.mnt.display()
                );
            }
        }
        Err(e) => {
            st.msg = format!("offline source failed: {e:#} — picker stays open");
        }
    }
}

// ---- mount + remap ---------------------------------------------------------------

/// The mount point for an offline source: `/mnt/keel-offline-<name>` —
/// inside the sweep's `/mnt/keel-*` territory (uncatchable leaks get
/// swept at the next restore run, same posture as the discovery
/// auto-mounts).
fn offline_mountpoint(name: &str) -> PathBuf {
    Path::new("/mnt").join(format!("keel-offline-{name}"))
}

fn mount_and_remap(st: &mut State, c: &MountCandidate) -> Result<()> {
    let mp = offline_mountpoint(&c.name);
    if mp.exists() {
        bail!(
            "{} already exists (leftover mount point?) — clear it or pick another partition",
            mp.display()
        );
    }
    std::fs::create_dir(&mp).with_context(|| format!("creating {}", mp.display()))?;
    let out = std::process::Command::new("mount")
        .arg("-o")
        .arg("ro")
        .arg(&c.dev)
        .arg(&mp)
        .output()
        .context("spawning mount")?;
    if !out.status.success() {
        let _ = std::fs::remove_dir(&mp);
        bail!(
            "mounting {} ro: {}",
            c.dev.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let guard = crate::mounts::MountGuard::new(mp.clone(), true);
    // Re-pick (eb158ad#B3): release the previously held offline guard
    // FIRST — the old source's mount must go before a new one is held
    // (and before the session's teardown pass sees both).
    if let Some(old) = st.offline_mount.as_ref() {
        let old_mnt = old.mnt.clone();
        discover::release_held(&old_mnt);
    }
    // Remap + rebuild BEFORE holding the guard: a failed build must not
    // leave the mount held (dropping the guard tears it down).
    let Some((pp, prof)) = st.profile.as_ref().cloned() else {
        drop(guard);
        bail!("no profile loaded — the plan tab should have one");
    };
    // Re-seed vs remap (eb158ad#B3): a PRISTINE live-host seed (never
    // edited) describes the LIVE root — its GPT source auto-resolves to
    // "/" (the overlay root on a live USB: the build fails outright, which
    // is exactly why `b` did nothing). Re-generate the seed against the
    // offline mount instead: detection roots at the mount, the GPT names
    // the source disk, methods are tar/squashfs (the ro mount forbids
    // btrfs snapshots). A user-edited profile keeps the remap path — its
    // explicit choices must survive.
    let (reseeded_yaml, remapped) = if st.seeded.is_some() && !st.profile_edited {
        let disk = crate::detect::disk_of(&c.dev.display().to_string());
        let seed = suggest::OfflineSeed {
            mount: mp.clone(),
            gpt_disk: disk,
        };
        let sug = suggest::generate_with(None, Some(&seed))
            .map_err(|e| anyhow!("offline re-seed failed: {e:#}"))?;
        let p: profile::Profile = serde_yaml::from_str(&sug.yaml)
            .context("offline re-seed failed to parse")?;
        (Some(sug.yaml), p)
    } else {
        (None, remap_profile_paths(&prof, &mp))
    };
    let plan = crate::plan::build_plan(&pp, &remapped)
        .context("plan rebuild against the mounted source failed")?;
    st.plan = Some(plan);
    // The in-memory profile follows the plan — every edit path rebuilds
    // the plan from `st.profile`, so a stale (live-root) profile here
    // would silently undo the remap on the next edit.
    st.profile = Some((pp.clone(), remapped));
    if let Some(y) = reseeded_yaml {
        st.seeded = Some(y);
        st.profile_dirty = true; // re-seeded — not on disk until saved
        st.profile_edited = false;
        st.needs_name = true; // `s` asks for a name under profiles/
        st.name_set_in_editor = false;
        st.touched.insert("destination");
    } else {
        // Remapped user profile: the sources node now differs from the
        // file — mark it so a targeted save rewrites it consistently.
        st.touched.insert("sources");
    }
    st.offline_mount = Some(OfflineMount {
        dev: c.dev.clone(),
        mnt: mp.clone(),
    });
    // The guard moves into the held registry — it lives for the session.
    discover::hold_guards(vec![guard]);
    Ok(())
}

/// Pure: clone the profile, prepend `mnt` to every ABSOLUTE tree source
/// path (`/` becomes the mount point itself), and give a device-less GPT
/// source the offline disk (eb158ad#B3: auto-detection resolves "/" on the
/// LIVE host — wrong disk, and it fails outright on an overlay root). An
/// EXPLICIT GPT device is a deliberate choice and passes through. Relative
/// creds paths and pg/podman/systemd-state sources pass through untouched —
/// the remap is for the live filesystem trees only.
pub(crate) fn remap_profile_paths(prof: &profile::Profile, mnt: &Path) -> profile::Profile {
    let mut out = prof.clone();
    let offline_disk = crate::detect::disk_for_mountpoint(&mnt.display().to_string());
    for s in out.sources.iter_mut() {
        match s {
            SourceSpec::Tree { path, .. } => {
                if path.is_absolute() {
                    *path = if path == Path::new("/") {
                        mnt.to_path_buf()
                    } else {
                        mnt.join(path.strip_prefix("/").unwrap_or(path.as_path()))
                    };
                }
            }
            SourceSpec::Gpt { device, .. } => {
                if device.is_none() {
                    if let Some(disk) = offline_disk.clone() {
                        *device = Some(PathBuf::from(disk));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

// ---- rendering -------------------------------------------------------------------

/// The open offline source picker — centered, content-sized box (house
/// pattern: NOT a full-area box). Rows: name · fstype · label · size.
/// Buttons: Mount + remap / Rescan / Cancel (keys keep working in
/// parallel — Kyo's buttons-everywhere directive).
pub(crate) fn render_offline_picker(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    let Some(p) = st.offline_picker.as_ref() else { return; };
    let w = area.width.saturating_sub(4).clamp(60, 110);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " LIVE ENVIRONMENT — pick the offline source ",
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::styled(
        format!(" ({})", p.reason),
        Style::default().fg(Color::DarkGray),
    ));
    lines.push(Line::from(Span::raw("")));
    let dim = Style::default().fg(Color::DarkGray);
    let sel_style = Style::default().bg(Color::Blue).fg(Color::White);
    for (i, d) in p.disks.iter().enumerate() {
        let base = if i == p.sel { sel_style } else { Style::default() };
        let label = if d.label.is_empty() {
            String::new()
        } else {
            format!(" · \"{}\"", d.label)
        };
        let size = if d.size_bytes > 0 {
            format!(" · {}", human(d.size_bytes))
        } else {
            String::new()
        };
        lines.push(Line::styled(
            format!(" {} · {}{}{}", d.name, d.fstype, label, size),
            base,
        ));
        lines.push(Line::styled(
            format!("     {}", d.dev.display()),
            if i == p.sel { sel_style } else { dim },
        ));
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        " ↑↓ move · the chosen partition mounts READ-ONLY; tree sources remap onto it",
        dim,
    ));

    // Bug 3b1e608-2: buttons (keys in parallel). One flex row: 18 + 14 +
    // 18 + 2×2 gaps = 54 ≤ 60 min width.
    let btns = vec![
        buttons::BtnSpec::new("off:mount", "Mount (enter)", None).with_hint(" (enter)"),
        buttons::BtnSpec::new("off:rescan", "Rescan", Some('r')),
        buttons::BtnSpec::new("off:cancel", "Cancel", None).with_hint(" (esc/q)"),
    ];
    let bar_h = 3u16;

    let h = (lines.len() as u16 + bar_h + 2)
        .min(area.height.saturating_sub(2))
        .max(7);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    let content_h = h.saturating_sub(2 + bar_h) as usize;
    // Rows sit at 3 + i*2 within the content (header, reason, blank).
    let sel_line = 3 + p.sel.saturating_mul(2);
    let start = sel_line
        .saturating_sub(content_h.saturating_sub(2))
        .min(lines.len().saturating_sub(content_h));
    let visible: Vec<Line> = lines
        .iter()
        .skip(start)
        .take(content_h)
        .cloned()
        .collect();

    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(" offline source ")
            .border_style(Style::default().fg(Color::Yellow)),
        visible,
        true,
        (0, 0),
    );

    // Day-style rows register as OfflineDisk (click-to-select; both lines
    // of a partition hit-test together)…
    for i in 0..p.disks.len() {
        let vis_idx = (3 + i * 2).saturating_sub(start);
        if vis_idx < content_h {
            crate::tui::mouse::register(
                &mut st.hits,
                buttons::RowKind::OfflineDisk,
                i,
                ratatui::layout::Rect {
                    x: parea.x + 1,
                    y: parea.y + 1 + vis_idx as u16,
                    width: w.saturating_sub(2),
                    height: 2,
                },
            );
        }
    }
    // …and the buttons below fire them (click-release inside).
    let pressed = st.hits.pressed.clone();
    let hover = st.hits.hover.clone();
    buttons::draw_button_bar(
        f,
        &mut st.hits,
        ratatui::layout::Rect {
            x: parea.x + 1,
            y: parea.y + parea.height - 1 - bar_h,
            width: w.saturating_sub(2),
            height: bar_h + 1,
        },
        &btns,
        pressed.as_deref(),
        hover.as_deref(),
    );
}

// ---- key layer --------------------------------------------------------------------

/// The offline source picker swallows its own keys — ↑↓ move · Enter
/// mounts + remaps · r rescans · Esc/q closes (house pattern: the overlay
/// owns its key block). Sits above the confirm layer: it only ever opens
/// from the start confirm in a live environment.
pub(crate) fn key_offline(st: &mut State, ev: crossterm::event::KeyEvent) -> bool {
    if st.offline_picker.is_none() {
        return false;
    }
    match ev.code {
        KeyCode::Up => offline_up(st),
        KeyCode::Down => offline_down(st),
        KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => offline_pick_enter(st),
        KeyCode::Char('r') | KeyCode::Char('R') => offline_rescan(st),
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => offline_close(st),
        _ => {}
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::state::State;

    fn tree(path: &str) -> SourceSpec {
        SourceSpec::Tree {
            active: true,
            path: PathBuf::from(path),
            category: "os".into(),
            name: None,
            methods: None,
            excludes: Vec::new(),
            subvolumes: crate::profile::SubvolumeSelection::All,
            per: Vec::new(),
        }
    }

    // Profile/SourceSpec have NO Default impls — construct manually.
    fn prof_with(sources: Vec<SourceSpec>) -> profile::Profile {
        profile::Profile {
            name: "test".into(),
            description: None,
            env_file: None,
            destination: profile::Destination {
                candidates: vec![],
                mount_point: PathBuf::from("/mnt/test-dest"),
                backups_dir: "backups".into(),
                min_free: None,
            },
            sources,
            engines: Default::default(),
            methods: Default::default(),
            retention: Default::default(),
        }
    }

    #[test]
    fn remap_prepends_absolute_tree_paths() {
        let p = prof_with(vec![
            tree("/"),
            tree("/home"),
            tree("/etc"),
            SourceSpec::Creds {
                active: true,
                include: Vec::new(),
                methods: None,
                name: Some("creds".into()),
                category: "creds".into(),
            },
        ]);
        let mnt = Path::new("/mnt/keel-offline-sda2");
        let out = remap_profile_paths(&p, mnt);
        let paths: Vec<String> = out
            .sources
            .iter()
            .filter_map(|s| match s {
                SourceSpec::Tree { path, .. } => Some(path.display().to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(paths, vec!["/mnt/keel-offline-sda2", "/mnt/keel-offline-sda2/home", "/mnt/keel-offline-sda2/etc"]);
    }

    #[test]
    fn remap_leaves_relative_paths_alone() {
        // A relative tree path (not a live-fs absolute) passes through —
        // the remap only rewrites ABSOLUTE paths.
        let p = prof_with(vec![tree("relative/path")]);
        let out = remap_profile_paths(&p, Path::new("/mnt/x"));
        match &out.sources[0] {
            SourceSpec::Tree { path, .. } => assert_eq!(path, Path::new("relative/path")),
            _ => unreachable!(),
        }
    }

    #[test]
    fn picker_open_close_roundtrip() {
        // Hermetic: no lsblk/mount here — the state machine only.
        let mut st = State::new(None);
        assert!(st.offline_picker.is_none());
        st.offline_picker = Some(OfflineSourcePicker {
            disks: vec![MountCandidate {
                dev: "/dev/sda2".into(),
                name: "sda2".into(),
                fstype: "ext4".into(),
                label: "root".into(),
                size_bytes: 1000,
            }],
            sel: 0,
            reason: "test".into(),
        });
        offline_down(&mut st);
        assert_eq!(st.offline_picker.as_ref().unwrap().sel, 0); // clamped: one disk
        // The guarded mouse vocabulary: inert when closed, closes when open.
        crate::tui::mouse::fire_command(&mut st, "off:cancel");
        assert!(st.offline_picker.is_none(), "off:cancel closes the picker");
        crate::tui::mouse::fire_command(&mut st, "off:mount");
        assert!(st.offline_picker.is_none(), "off:mount inert when closed");
    }
}