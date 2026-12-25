//! Stage (g): bare-metal mode support — disk enumeration (`lsblk`),
//! live-environment detection (root fs squashfs/iso9660/overlay → the TUI
//! runs from a rescue medium), and the disk-picker overlay.
//!
//! House pattern: the picker is a centered, content-sized overlay that
//! owns its key block in run.rs — ↑↓ move · Enter picks · Esc/q closes.
//! Picking a disk does NOT start anything: it opens the ERASE text prompt
//! (the explicit "type ERASE" warning step), which then feeds the normal
//! restore confirm overlay.

use std::path::PathBuf;

use anyhow::Context;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;

use crate::tui::buttons::{self, BtnSpec};
use crate::tui::modals::overlay;
use crate::tui::state::State;

use super::{RestorePrompt, RestorePurpose};

/// One physical disk from `lsblk` (TYPE=disk rows only — partitions, loop
/// devices, readers and zram swap are NOT restorable targets and never
/// listed).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DiskInfo {
    pub(crate) name: String, // "nvme0n1"
    pub(crate) path: PathBuf, // /dev/nvme0n1
    pub(crate) size_bytes: u64,
    pub(crate) rm: bool, // removable
    pub(crate) ro: bool, // read-only
    pub(crate) model: String,
}

/// Parse `lsblk -b -P -o NAME,PATH,SIZE,TYPE,RM,RO,MODEL` output; keep
/// TYPE="disk" rows only. Pure — tests feed captured fixtures. Malformed
/// lines are skipped (a stray line must never kill the picker).
pub(crate) fn parse_lsblk_p(out: &str) -> Vec<DiskInfo> {
    let mut disks = Vec::new();
    for line in out.lines() {
        let pairs = parse_pairs(line);
        let get = |k: &str| {
            pairs
                .iter()
                .find(|(kk, _)| kk == k)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        if get("TYPE") != "disk" {
            continue;
        }
        let name = get("NAME");
        let path = get("PATH");
        if name.is_empty() || path.is_empty() {
            continue;
        }
        // zram devices report TYPE=disk but are compressed-RAM swap —
        // never a restore target, and listing them is noise (Fedora/KDE
        // boxes have zram0). Loop devices are already out via TYPE=loop.
        if name.starts_with("zram") {
            continue;
        }
        disks.push(DiskInfo {
            name,
            path: PathBuf::from(path),
            size_bytes: get("SIZE").parse().unwrap_or(0),
            rm: get("RM") == "1",
            ro: get("RO") == "1",
            model: get("MODEL"),
        });
    }
    disks
}

/// One `KEY="value"` pair per entry — the lsblk `-P` format. Quotes bound
/// every value (MODEL may contain spaces); anything else is ignored.
fn parse_pairs(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(pos) = rest.find('=') {
        let key = rest[..pos].trim();
        let after = &rest[pos + 1..];
        let Some(after) = after.strip_prefix('"') else {
            break; // not a KEY="value" shape — stop on this line
        };
        // Key must be identifier-ish (uppercase + underscore) — guards
        // against values that merely contain `="`.
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
            break;
        }
        let Some(end) = after.find('"') else {
            break; // unterminated quote — malformed line
        };
        out.push((key.to_string(), after[..end].to_string()));
        rest = &after[end + 1..];
    }
    out
}

/// `lsblk` the machine — the picker's data source.
pub(crate) fn fetch_disks() -> anyhow::Result<Vec<DiskInfo>> {
    let out = std::process::Command::new("lsblk")
        .args(["-b", "-P", "-o", "NAME,PATH,SIZE,TYPE,RM,RO,MODEL"])
        .output()
        .context("running lsblk")?;
    if !out.status.success() {
        anyhow::bail!(
            "lsblk failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_lsblk_p(&String::from_utf8_lossy(&out.stdout)))
}

/// Filesystem types that mean "this TUI runs from a live/rescue medium" —
/// in a live env bare-metal mode is FORCED (the running system's disks
/// ARE the restore targets; a normal restore into the live root is
/// meaningless). erofs/cramfs: newer/older live-media roots — none of
/// these ever appear as `/` on an installed system, so the list is safe.
pub(crate) fn root_fstype_live(fstype: &str) -> bool {
    matches!(fstype, "squashfs" | "iso9660" | "overlay" | "erofs" | "cramfs")
}

/// Pure: parse /proc/self/mounts text → the live reason from the `/` row
/// ("root fs is overlay" …). None = the root row is missing or not live.
pub(crate) fn live_reason_from_mounts(mounts: &str) -> Option<String> {
    for line in mounts.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() >= 3 && f[1] == "/" && root_fstype_live(f[2]) {
            return Some(format!("root fs is {}", f[2]));
        }
    }
    None
}

/// Why this environment is live (None = installed). Fallback after the
/// fstype check: distro live-media markers for roots the fstype can't
/// classify (field report 2026-12-19: a live env slipped through) —
/// /run/archiso (archiso/CachyOS) and /run/initramfs/live (dracut-family
/// Fedora live) exist only inside a live session, never on installed
/// systems.
pub(crate) fn live_env_reason() -> Option<String> {
    if let Ok(mounts) = std::fs::read_to_string("/proc/self/mounts") {
        if let Some(r) = live_reason_from_mounts(&mounts) {
            return Some(r);
        }
    }
    if std::path::Path::new("/run/archiso").exists() {
        return Some("/run/archiso marker".into());
    }
    if std::path::Path::new("/run/initramfs/live").exists() {
        return Some("/run/initramfs/live marker".into());
    }
    None
}

// ---- the disk picker ---------------------------------------------------------

/// The open disk picker: candidate disks (lsblk order) + the cursor.
#[derive(Debug, Clone)]
pub(crate) struct RestoreDiskPicker {
    pub(crate) disks: Vec<DiskInfo>,
    pub(crate) sel: usize,
    /// Kyo 12-22#B3: did the START path open this picker? A pick from a
    /// start-path picker opens the ERASE prompt RIGHT AWAY; a pick from
    /// "Change disk" just applies the disk (the arming then happens on
    /// the next Start).
    pub(crate) from_start: bool,
}

/// `Enter` in bare-metal mode with no disk picked yet: enumerate and open
/// the picker. Zero disks / a failed lsblk keeps the flow closed with the
/// reason in the message.
pub(crate) fn open_disk_picker(st: &mut State, from_start: bool) {
    match fetch_disks() {
        Ok(disks) if !disks.is_empty() => {
            let n = disks.len();
            st.restore_disks = Some(RestoreDiskPicker { disks, sel: 0, from_start });
            st.msg = format!(
                "bare-metal: {n} disk(s) — pick the TARGET (it will be WIPED) · Enter picks · Esc cancels"
            );
        }
        Ok(_) => st.msg = "lsblk found no disks — bare-metal restore needs a physical disk".into(),
        Err(e) => st.msg = format!("disk scan failed: {e:#}"),
    }
}

/// ↑ on the open picker.
pub(crate) fn disk_up(st: &mut State) {
    if let Some(p) = st.restore_disks.as_mut() {
        p.sel = p.sel.saturating_sub(1);
    }
}

/// ↓ on the open picker (clamped to the last disk).
pub(crate) fn disk_down(st: &mut State) {
    if let Some(p) = st.restore_disks.as_mut() {
        if p.sel + 1 < p.disks.len() {
            p.sel += 1;
        }
    }
}

/// Enter on the open picker: remember the picked disk and close the picker.
///
/// Kyo df2315e#B5: the "Change disk" pick must never look like "start
/// backup" — it just applies the disk. Kyo 12-22#B3 refined the START
/// path: a pick from a start-path picker opens the ERASE prompt RIGHT
/// AWAY (`from_start`), so the arming never needs a second "press Start"
/// step. Start with a disk ALREADY picked still arms via `open_erase_prompt`
/// when not yet armed.
pub(crate) fn disk_enter(st: &mut State) {
    let Some(disk) = st
        .restore_disks
        .as_ref()
        .and_then(|p| p.disks.get(p.sel))
        .map(|d| d.path.clone())
    else {
        return;
    };
    let from_start = st
        .restore_disks
        .as_ref()
        .map(|p| p.from_start)
        .unwrap_or(false);
    st.restore_baremetal_disk = Some(disk.clone());
    st.restore_baremetal_armed = false;
    st.restore_disks = None;
    if from_start {
        // Kyo 12-22#B3: the START path leads straight into the ERASE
        // arming — no second "press Start" step.
        open_erase_prompt(st);
        return;
    }
    st.msg = format!(
        "{disk:?} is the target — Start restore to continue (the ERASE arming happens there)"
    );
}

/// Open the ERASE arming prompt (Kyo df2315e#B5 — moved out of
/// `disk_enter` into the start path): typing the exact word ERASE arms
/// the wipe, then the confirm overlay opens. Buttons on the prompt
/// (df2315e#B4) fire the same keys.
pub(crate) fn open_erase_prompt(st: &mut State) {
    let Some(disk) = st.restore_baremetal_disk.clone() else {
        st.msg = "no target disk picked — press Enter to pick one".into();
        return;
    };
    let title = format!("type ERASE to wipe {disk:?} and bare-metal restore it");
    st.restore_prompt = Some(RestorePrompt {
        title,
        chars: vec![],
        cursor: 0,
        purpose: RestorePurpose::Erase,
    });
    st.msg = format!(
        "{disk:?} is the target — type ERASE in capitals to continue (anything else keeps the prompt open)"
    );
}

/// Esc/q on the open picker: close it (the mode stays on; Enter re-opens).
pub(crate) fn disk_close(st: &mut State) {
    st.restore_disks = None;
    st.msg = "disk picker closed — Enter re-opens it (bare-metal mode stays on)".into();
}

// ---- rendering ---------------------------------------------------------------

/// Size as a human string (GB for the picker — disk sizes only).
fn gib(bytes: u64) -> String {
    let gb = bytes as f64 / 1_000_000_000.0;
    if gb >= 1000.0 {
        format!("{:.1} TB", gb / 1000.0)
    } else {
        format!("{gb:.0} GB")
    }
}

/// Truncate to `max` chars with an ellipsis (display-only — the picker's
/// disk rows must stay ONE display line: the scroll-window math and the
/// row hit rects assume 1:1, and a wrapped line would break both).
fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let t: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{t}\u{2026}")
}

/// The open disk picker — centered, content-sized box (house pattern, same
/// as the day-scan picker). One line per disk: name · size · model · flags;
/// the cursor highlights the row. A red warning sits above the list: the
/// picked disk WILL be wiped. eb158ad#B2: real buttons (Pick/Cancel) +
/// click-to-select rows (the standing "buttons everywhere" directive);
/// the keyboard shortcuts keep working in parallel.
pub(crate) fn render_disk_picker(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    // Snapshot the layout state FIRST — the button bar at the end needs
    // `&mut st.hits`, and the `st.restore_disks`/`st.restore` borrows must
    // be dead by then (scan-picker / cand-builder idiom).
    let (lines, n_disks, sel, w) = {
        let Some(p) = st.restore_disks.as_ref() else { return };
        let w = area.width.saturating_sub(4).clamp(64, 110);
        let maxw = (w.saturating_sub(4)) as usize;

        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::styled(
            " /!\\ BARE-METAL TARGET — the picked disk is WIPED (GPT + filesystems",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            "   re-provisioned from the capture). Everything on it is gone. ",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        let dim = Style::default().fg(Color::DarkGray);
        let sel_style = Style::default().bg(Color::Blue).fg(Color::White);
        for (i, d) in p.disks.iter().enumerate() {
            let is_sel = i == p.sel;
            let base = if is_sel { sel_style } else { Style::default() };
            let mut flags = Vec::new();
            if d.ro {
                flags.push("RO");
            }
            if d.rm {
                flags.push("removable");
            }
            let flag_s = if flags.is_empty() {
                String::new()
            } else {
                format!("  [{}]", flags.join(" "))
            };
            // The model is the only free-form part — it truncates so the
            // row ALWAYS fits one display line (name/size/path stay whole).
            let head = format!(" {:>2}. {:<10} {:>8}", i + 1, d.name, gib(d.size_bytes));
            let path_s = format!("  ({})", d.path.display());
            let tail = flag_s.chars().count() + path_s.chars().count();
            let budget = maxw.saturating_sub(head.chars().count() + tail + 3); // " · "
            let model = if d.model.is_empty() || budget < 4 {
                String::new()
            } else {
                format!(" \u{b7} {}", cut(&d.model, budget))
            };
            let row = format!("{head}{model}{flag_s}{path_s}");
            let row = if row.chars().count() > maxw { cut(&row, maxw) } else { row };
            lines.push(Line::styled(row, base));
        }
        lines.push(Line::from(Span::raw("")));
        // Kyo 2026-12-21 (space safety net): show what the selection will write
        // next to the disk sizes, so an under-sized target is visible BEFORE
        // the pick (the confirm overlay additionally refuses a provably too
        // small disk). After the list — the scroll-window math assumes the 3
        // header lines stay put.
        let payload_line = match &st.restore {
            Some(rd) => {
                let (payload, missing) = super::confirm::payload_bytes(rd, true);
                let unknown = if missing > 0 {
                    format!(" (at least — {missing} size(s) unknown)")
                } else {
                    String::new()
                };
                format!(" payload to restore: ~{}{unknown} — must fit on the target", keel_core::engine::human(payload))
            }
            None => " payload to restore: (no day loaded — unknown)".to_string(),
        };
        lines.push(Line::styled(payload_line, dim));
        lines.push(Line::styled(
            " (the RUNNING system's disk is a valid target — this TUI is",
            dim,
        ));
        lines.push(Line::styled(
            "  about to erase itself if you pick it. Be sure.) ",
            dim,
        ));
        lines.push(Line::from(Span::raw("")));
        // The verb hints live on the BUTTONS now (eb158ad#B2) — the footer
        // keeps only the non-interactive line (scan-picker idiom).
        lines.push(Line::styled(" \u{2191}\u{2193} move · click a disk to select", dim));
        (lines, p.disks.len(), p.sel, w)
    };

    // ---- buttons (eb158ad#B2) --------------------------------------------
    let btns = vec![
        BtnSpec::new("disk:pick", "Pick", None).with_hint(" (enter)"),
        BtnSpec::new("disk:cancel", "Cancel", None).with_hint(" (esc/q)"),
    ];
    let bar_h = 3u16; // both fit one row even at min width: 16+18+2 gap = 36 ≤ 62

    // Window around the cursor when the list is taller than the box (the
    // selection sits after the 3 header lines, one line per disk).
    let h = (lines.len() as u16 + bar_h + 2)
        .min(area.height.saturating_sub(2))
        .max(7);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed.
    st.hits.overlay_rects.push(parea);
    let content_h = h.saturating_sub(2 + bar_h) as usize;
    let sel_line = 3 + sel;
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
            .title(" bare-metal target disk ")
            .border_style(Style::default().fg(Color::Red)),
        visible,
        true,
        (0, 0),
    );

    // ---- clickable rows + button bar (eb158ad#B2) --------------------------
    // Rows register as DiskEntry (click-to-select — the SELECT half of the
    // contract); the bar fires the verbs (click-release inside).
    for i in 0..n_disks {
        let vis_idx = (3 + i).saturating_sub(start);
        if vis_idx < content_h {
            buttons::register_row(
                &mut st.hits,
                buttons::RowKind::DiskEntry,
                i,
                ratatui::layout::Rect {
                    x: parea.x + 1,
                    y: parea.y + 1 + vis_idx as u16,
                    width: w.saturating_sub(2),
                    height: 1,
                },
            );
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured-style lsblk -P fixture: two disks, a partition, a loop,
    /// and a MODEL with spaces.
    const FIXTURE: &str = concat!(
        "NAME=\"sda\" PATH=\"/dev/sda\" SIZE=\"960197124096\" TYPE=\"disk\" RM=\"0\" RO=\"0\" MODEL=\"Samsung SSD 970 EVO Plus\"\n",
        "NAME=\"sda1\" PATH=\"/dev/sda1\" SIZE=\"536870912\" TYPE=\"part\" RM=\"0\" RO=\"0\" MODEL=\"\"\n",
        "NAME=\"nvme0n1\" PATH=\"/dev/nvme0n1\" SIZE=\"500107862016\" TYPE=\"disk\" RM=\"0\" RO=\"0\" MODEL=\"Kingston SUV500\"\n",
        "NAME=\"loop0\" PATH=\"/dev/loop0\" SIZE=\"1073741824\" TYPE=\"loop\" RM=\"0\" RO=\"0\" MODEL=\"\"\n",
        "NAME=\"zram0\" PATH=\"/dev/zram0\" SIZE=\"66751299584\" TYPE=\"disk\" RM=\"0\" RO=\"0\" MODEL=\"\"\n",
    );

    #[test]
    fn parse_keeps_disks_only() {
        let disks = parse_lsblk_p(FIXTURE);
        assert_eq!(disks.len(), 2, "partitions/loops/zram filtered out");
        assert!(!disks.iter().any(|d| d.name.starts_with("zram")), "zram is not a target");
        assert_eq!(disks[0].name, "sda");
        assert_eq!(disks[0].path, PathBuf::from("/dev/sda"));
        assert_eq!(disks[0].size_bytes, 960_197_124_096);
        assert!(!disks[0].rm && !disks[0].ro);
        assert_eq!(disks[0].model, "Samsung SSD 970 EVO Plus");
        assert_eq!(disks[1].name, "nvme0n1");
        assert_eq!(disks[1].model, "Kingston SUV500");
    }

    #[test]
    fn parse_flags_and_malformed_lines() {
        let out = "NAME=\"sdb\" PATH=\"/dev/sdb\" SIZE=\"1000\" TYPE=\"disk\" RM=\"1\" RO=\"1\" MODEL=\"USB\"\n\
                   garbage line\n\
                   NAME=\"\" PATH=\"/dev/x\" TYPE=\"disk\"\n";
        let disks = parse_lsblk_p(out);
        assert_eq!(disks.len(), 1, "malformed/empty-name lines skipped");
        assert!(disks[0].rm && disks[0].ro);
    }

    #[test]
    fn parse_empty_output() {
        assert!(parse_lsblk_p("").is_empty());
    }

    #[test]
    fn live_fstype_detection() {
        assert!(root_fstype_live("squashfs"));
        assert!(root_fstype_live("iso9660"));
        assert!(root_fstype_live("overlay"));
        assert!(root_fstype_live("erofs"), "newer live media use erofs roots");
        assert!(root_fstype_live("cramfs"));
        assert!(!root_fstype_live("ext4"));
        assert!(!root_fstype_live("btrfs"));
        assert!(!root_fstype_live("xfs"));
    }

    #[test]
    fn live_reason_from_mounts_parses_root_row() {
        // Fedora live: overlay root
        let m = "overlay / overlay rw,relatime,lowerdir=/x 0 0\nsysfs /sys sysfs rw 0 0\n";
        assert_eq!(live_reason_from_mounts(m).as_deref(), Some("root fs is overlay"));
        // archiso-style: iso9660 root
        let m2 = "/dev/loop0 / iso9660 ro 0 0\n";
        assert_eq!(live_reason_from_mounts(m2).as_deref(), Some("root fs is iso9660"));
        // installed: btrfs root → None (the markers are the caller's fallback)
        let m3 = "/dev/nvme0n1p2 / btrfs rw,relatime 0 0\n";
        assert_eq!(live_reason_from_mounts(m3), None);
        // no `/` row at all → None
        assert_eq!(live_reason_from_mounts("tmpfs /tmp tmpfs rw 0 0\n"), None);
    }

    #[test]
    fn picker_cursor_moves_and_clamps() {
        let mut st = State::new(None);
        st.restore_disks = Some(RestoreDiskPicker {
            disks: vec![
                DiskInfo { name: "sda".into(), path: "/dev/sda".into(), size_bytes: 1, rm: false, ro: false, model: String::new() },
                DiskInfo { name: "sdb".into(), path: "/dev/sdb".into(), size_bytes: 1, rm: false, ro: false, model: String::new() },
            ],
            sel: 0,
            from_start: false,
        });
        disk_down(&mut st);
        assert_eq!(st.restore_disks.as_ref().unwrap().sel, 1);
        disk_down(&mut st);
        assert_eq!(st.restore_disks.as_ref().unwrap().sel, 1, "clamped");
        disk_up(&mut st);
        disk_up(&mut st);
        assert_eq!(st.restore_disks.as_ref().unwrap().sel, 0, "clamped at start");
    }

    /// Kyo df2315e#B5: picking a disk does NOT open the ERASE prompt —
    /// the arming moved to the start path (`open_erase_prompt`).
    #[test]
    fn picker_enter_picks_disk_without_erase_prompt() {
        let mut st = State::new(None);
        st.restore_disks = Some(RestoreDiskPicker {
            disks: vec![
                DiskInfo { name: "sda".into(), path: "/dev/sda".into(), size_bytes: 1, rm: false, ro: false, model: String::new() },
                DiskInfo { name: "sdb".into(), path: "/dev/sdb".into(), size_bytes: 1, rm: false, ro: false, model: String::new() },
            ],
            sel: 1,
            from_start: false,
        });
        disk_enter(&mut st);
        assert!(st.restore_disks.is_none(), "picker closes");
        assert_eq!(st.restore_baremetal_disk, Some(PathBuf::from("/dev/sdb")));
        assert!(st.restore_prompt.is_none(), "no ERASE prompt on a change-disk pick");
        assert!(!st.restore_baremetal_armed);
    }

    /// Kyo 12-22#B3: a START-path picker leads straight into the ERASE
    /// prompt on pick — no second "press Start" step.
    #[test]
    fn picker_enter_from_start_opens_erase_prompt() {
        let mut st = State::new(None);
        st.restore_baremetal = true;
        st.restore_disks = Some(RestoreDiskPicker {
            disks: vec![DiskInfo { name: "sda".into(), path: "/dev/sda".into(), size_bytes: 1, rm: false, ro: false, model: String::new() }],
            sel: 0,
            from_start: true,
        });
        disk_enter(&mut st);
        assert!(st.restore_disks.is_none(), "picker closes");
        assert_eq!(st.restore_baremetal_disk, Some(PathBuf::from("/dev/sda")));
        let p = st.restore_prompt.as_ref().expect("ERASE prompt opens on a start-path pick");
        assert!(matches!(p.purpose, RestorePurpose::Erase));
        assert!(p.title.contains("/dev/sda"), "{}", p.title);
        assert!(!st.restore_baremetal_armed, "arming still needs the ERASE word");
    }

    #[test]
    fn erase_prompt_opens_from_start_path_only() {
        let mut st = State::new(None);
        // No disk picked yet → guidance, no prompt.
        open_erase_prompt(&mut st);
        assert!(st.restore_prompt.is_none(), "no disk, no prompt");
        st.restore_baremetal_disk = Some(PathBuf::from("/dev/sdb"));
        open_erase_prompt(&mut st);
        let p = st.restore_prompt.as_ref().expect("ERASE prompt open");
        assert!(matches!(p.purpose, RestorePurpose::Erase));
        assert!(p.title.contains("/dev/sdb"), "{}", p.title);
    }

    #[test]
    fn picker_close_keeps_mode_and_clears_picker() {
        let mut st = State::new(None);
        st.restore_baremetal = true;
        st.restore_disks = Some(RestoreDiskPicker {
            disks: vec![DiskInfo { name: "sda".into(), path: "/dev/sda".into(), size_bytes: 1, rm: false, ro: false, model: String::new() }],
            sel: 0,
            from_start: false,
        });
        disk_close(&mut st);
        assert!(st.restore_disks.is_none());
        assert!(st.restore_baremetal, "mode survives a closed picker");
        assert!(st.msg.contains("Enter re-opens"), "{}", st.msg);
    }

    /// eb158ad#B2: the picker has real buttons (Pick/Cancel) and the disk
    /// rows register as clickable DiskEntry hits — the standing "buttons
    /// everywhere" directive, smoke-tested through the real render path.
    #[test]
    fn disk_picker_renders_buttons_and_rows() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let mut st = State::new(None);
        st.menu = None;
        st.restore_disks = Some(RestoreDiskPicker {
            disks: vec![
                DiskInfo { name: "sda".into(), path: "/dev/sda".into(), size_bytes: 960_197_124_096, rm: false, ro: false, model: "Samsung SSD 970 EVO Plus".into() },
                DiskInfo { name: "nvme0n1".into(), path: "/dev/nvme0n1".into(), size_bytes: 500_107_862_016, rm: false, ro: false, model: "Kingston SUV500".into() },
            ],
            sel: 0,
            from_start: false,
        });
        let mut term = Terminal::new(TestBackend::new(110, 30)).unwrap();
        term.draw(|f| crate::tui::render::render(f, &mut st)).unwrap();
        let buf = term.backend().buffer().clone();
        let all: String = (0..30)
            .map(|y| (0..110).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("bare-metal target disk"), "overlay title missing:\n{all}");
        for b in ["Pick", "Cancel"] {
            assert!(all.contains(b), "button {b} missing:\n{all}");
        }
        assert!(all.contains("sda"), "disk row renders:\n{all}");
        assert!(all.contains("nvme0n1"), "disk row renders:\n{all}");
        assert!(
            st
                .hits
                .rows
                .iter()
                .any(|r| r.kind == crate::tui::buttons::RowKind::DiskEntry),
            "no DiskEntry hits registered"
        );
    }
}
