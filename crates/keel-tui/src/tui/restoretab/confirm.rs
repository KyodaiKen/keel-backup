//! The 8e.2 execution handoff (split from the old monolithic mod.rs —
//! pure code movement): confirm-overlay content + keys, the
//! selection-file handoff, and `restore_begin_confirm` (prepare +
//! the overlay build).

use std::path::PathBuf;
use anyhow::Context;
use crossterm::event::KeyCode;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Block;
use ratatui::Frame;
use keel_core::restore::native::{dryrun::{NativeOpts, SelectionFile, SelectedSource}, exec};
use crate::tui::buttons;
use crate::tui::modals::overlay;
use crate::tui::state::State;
use super::RestoreDay;

/// The confirm overlay's content. `included`: (name, engine, target) of
/// every selected source — the user consents to exactly this list. `skipped`:
/// (name, engine, reason) triples `prepare` refused because the target
/// isn't writable for the current uid (Kyo's root-skip requirement: warn
/// BEFORE consent). `offer_root`: skips exist AND we're not root — `[s]`
/// (start without root) is on the table. `sudo_note`: not root AND a borg
/// source is in the selection — elevating via `sudo --` strips
/// BORG_PASSPHRASE unless the sudoers keeps it, so the elevated run may
/// fail the borg step (the note names the `[s]` escape hatch).
#[derive(Debug, Clone)]
pub(crate) struct RestoreConfirm {
    pub(crate) included: Vec<(String, String, String)>,
    pub(crate) skipped: Vec<(String, String, String)>,
    pub(crate) offer_root: bool,
    pub(crate) sudo_note: bool,
    /// Stage (g): bare-metal flow — the render shows the wipe warning and
    /// `[s]` (run without root) is refused: the wipe NEEDS root.
    pub(crate) baremetal: bool,
    /// Kyo 2026-12-21 (space safety net): pre-rendered capacity line shown
    /// before the source list — bare-metal carries the target disk's size
    /// next to the payload total, file restore carries the payload total.
    /// None = nothing known to show (e.g. every raw_bytes missing).
    pub(crate) capacity_note: Option<String>,
}

/// Total payload bytes the current selection will WRITE to the target:
/// the sum of `raw_bytes` (the ORIGINAL, pre-compression size — what
/// actually lands on the target disk, not the stored/stream size) over the
/// active method of every included source. Mirrors `selection_from_day`'s
/// filter exactly (included, and bare-metal items excluded in bare-metal
/// mode). Methods whose manifest carries no `raw_bytes` contribute 0 and
/// are counted in the returned `missing`, so the caller can say "at least".
pub(crate) fn payload_bytes(rd: &RestoreDay, baremetal: bool) -> (u64, usize) {
    let mut total = 0u64;
    let mut missing = 0usize;
    for (i, s) in rd.day.sources.iter().enumerate() {
        if !rd.srcs[i].included || (baremetal && s.bare_metal) {
            continue;
        }
        // The active method = the engine the selection carries; fall back
        // to the source's preferred pick (empty engine string).
        let eng = &rd.srcs[i].method;
        let m = s
            .methods
            .iter()
            .find(|m| m.engine == *eng)
            .or_else(|| s.preferred_method());
        match m.and_then(|m| m.raw_bytes) {
            Some(b) => total += b,
            None => missing += 1,
        }
    }
    (total, missing)
}

/// Bare-metal capacity verdict (Kyo, 2026-12-21): `None` = the payload
/// fits (or the disk size is unknown — the check is skipped rather than
/// guessed); `Some(msg)` = the payload provably does NOT fit, so the
/// restore would wipe the disk and then die mid-stream — refuse before
/// the wipe. Pure so the decision is unit-testable without lsblk.
pub(crate) fn baremetal_capacity_block(payload: u64, disk_size: Option<u64>) -> Option<String> {
    let size = disk_size?;
    if payload > size {
        Some(format!(
            "payload ~{} does not fit on the target disk (~{}) — the restore would fail mid-stream; pick a larger disk",
            keel_core::engine::human(payload),
            keel_core::engine::human(size)
        ))
    } else {
        None
    }
}

/// What one confirm-overlay keypress decided. Spawning/elevation is
/// run.rs's job (it owns `shared` + `LoopAction`) — this is the pure
/// state decision.
pub(crate) enum ConfirmKeyResult {
    /// `[y]` with root on the table: run.rs writes the selection file,
    /// stashes `pending_restore_elevated` and leaves for `sudo -v`.
    Elevate,
    /// Start now (unprivileged): run.rs writes the selection file and
    /// spawns the child.
    Spawn,
    /// Overlay stays (or was cleared by a cancel — run.rs continues).
    Stay,
}

/// One keypress on the open confirm overlay (8e.2).
///
/// * `[y]` → Elevate when root is on the table, Spawn otherwise
/// * `[s]` → Spawn, but ONLY when root is on the table (otherwise a
///   message — there is no "root" to run without)
/// * `[n]`/Esc → cancel: overlay cleared, "nothing was restored" (the
///   consent-abort exit-0 principle — prepare only probed/created dirs)
pub(crate) fn restore_confirm_key(st: &mut State, key: KeyCode) -> ConfirmKeyResult {
    let offer_root = st
        .restore_confirm
        .as_ref()
        .map(|c| c.offer_root)
        .unwrap_or(false);
    match key {
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            if offer_root {
                ConfirmKeyResult::Elevate
            } else {
                ConfirmKeyResult::Spawn
            }
        }
        KeyCode::Char('s') | KeyCode::Char('S') => {
            if offer_root {
                if st
                    .restore_confirm
                    .as_ref()
                    .map(|c| c.baremetal)
                    .unwrap_or(false)
                {
                    st.msg = "a bare-metal restore NEEDS root (the wipe is root-only) — [y] elevate · [n] cancel".into();
                    ConfirmKeyResult::Stay
                } else {
                    ConfirmKeyResult::Spawn
                }
            } else {
                st.msg = "no root option here — [y] start, [n] cancel".into();
                ConfirmKeyResult::Stay
            }
        }
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
            st.restore_confirm = None;
            st.msg = "restore cancelled — nothing was restored".into();
            ConfirmKeyResult::Stay
        }
        _ => {
            st.msg = "confirm open — see the overlay (y / s / n)".into();
            ConfirmKeyResult::Stay
        }
    }
}

/// The selection the child gets: one entry per INCLUDED source — its
/// active method + target override (None = the captured path).
///
/// Stage (g), `baremetal = true`: gpt/efi sources are DROPPED (the
/// --baremetal pipeline places them from the capture — they are not
/// selection entries) and every entry carries `target: None` — a
/// captured/live-system target path would break the re-pointing onto
/// the fresh disk mounts (the CLI re-derives targets from the capture).
pub(crate) fn selection_from_day(rd: &RestoreDay, baremetal: bool) -> Vec<SelectedSource> {
    rd.day
        .sources
        .iter()
        .enumerate()
        .filter(|(i, s)| rd.srcs[*i].included && !(baremetal && s.bare_metal))
        .map(|(i, s)| SelectedSource {
            name: s.name.clone(),
            method: rd.srcs[i].method.clone(),
            target: if baremetal {
                None
            } else {
                rd.srcs[i].target.clone()
            },
        })
        .collect()
}

/// What the spawn needs from the state: the day dir + the selection
/// entries. The selection FILE is written at spawn time (one-shot handoff
/// — the child reads it once and deletes it).
pub(crate) fn restore_spawn_inputs(st: &State) -> Option<(PathBuf, Vec<SelectedSource>)> {
    let rd = st.restore.as_ref()?;
    let day_dir = if rd.day.day_dir.as_os_str().is_empty() {
        st.last_restore_day.clone()? // prompt-only state: no day loaded yet
    } else {
        rd.day.day_dir.clone()
    };
    Some((day_dir, selection_from_day(rd, st.restore_baremetal)))
}

/// Write the selection handoff file (JSON) for the child: temp dir, unique
/// name (pid + nanoseconds), pretty-printed — if the child fails to parse
/// it, the error names the path and the file stays for inspection (the
/// child only deletes it AFTER a successful parse).
pub(crate) fn write_selection_file(sources: Vec<SelectedSource>) -> anyhow::Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let path = std::env::temp_dir()
        .join(format!("keel-restore-sel-{}-{nanos}.json", std::process::id()));
    let json = serde_json::to_string_pretty(&SelectionFile { sources })?;
    std::fs::write(&path, json).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// `Enter` on the restore tab (8e.2): prepare the selection and open the
/// confirm overlay. `prepare` probes every target as the CURRENT uid (side
/// effect: it creates the target dirs — same as the CLI path); its skip
/// list is what the overlay shows, so the user consents knowing exactly
/// what runs and what gets skipped for lack of root (Kyo, 2026-12-15).
pub(crate) fn restore_begin_confirm(st: &mut State) {
    if st.restore_running {
        st.msg = "restore already running — Ctrl+C (or q) twice to interrupt".into();
        return;
    }
    let Some(rd) = st.restore.clone() else {
        st.msg = "no day loaded — press d to scan for backup days".into();
        return;
    };
    let sel = selection_from_day(&rd, st.restore_baremetal);
    if sel.is_empty() {
        st.msg = "nothing selected — include at least one source (space)".into();
        return;
    }
    // Stage (g): bare-metal flow — the targets are the FRESH disk mounts,
    // so `exec::prepare` probing LIVE paths would be meaningless (the dirs
    // do not exist yet; the wipe creates them). The confirm shows the plan
    // + the wipe warning; root is ALWAYS required (the CLI validates the
    // selection again before the wipe — belt and braces).
    if st.restore_baremetal {
        let disk = st
            .restore_baremetal_disk
            .clone()
            .unwrap_or_else(|| PathBuf::from("<no disk picked>"));
        let sudo_note = sel.iter().any(|s| s.method == "borg");
        // Kyo 2026-12-21 (space safety net): the target disk is wiped BEFORE
        // the content lands — a payload that provably does not fit must be
        // refused here, not after the wipe. Disk size comes from a fresh
        // lsblk scan; a scan failure or a vanished disk skips the check
        // (fail-open — the picker itself already validated the disk).
        let (payload, missing) = payload_bytes(&rd, true);
        let disk_size = st.restore_baremetal_disk.as_ref().and_then(|d| {
            super::disks::fetch_disks()
                .ok()?
                .iter()
                .find(|x| &x.path == d)
                .map(|x| x.size_bytes)
        });
        if let Some(msg) = baremetal_capacity_block(payload, disk_size) {
            st.msg = format!("/!\\ {msg}");
            return;
        }
        let capacity_note = match disk_size {
            Some(size) => {
                let pct = payload * 100 / size.max(1);
                let unknown = if missing > 0 {
                    format!(" (at least — {missing} size(s) unknown)")
                } else {
                    String::new()
                };
                Some(format!(
                    " payload ~{}{unknown} -> target disk ~{} ({pct}%)",
                    keel_core::engine::human(payload),
                    keel_core::engine::human(size)
                ))
            }
            None => Some(format!(
                " payload ~{} (target disk size unknown)",
                keel_core::engine::human(payload)
            )),
        };
        st.restore_confirm = Some(RestoreConfirm {
            included: sel
                .iter()
                .map(|s| {
                    let captured = rd
                        .day
                        .sources
                        .iter()
                        .find(|x| x.name == s.name)
                        .map(|x| x.captured.clone())
                        .unwrap_or_else(|| "?".to_string());
                    (s.name.clone(), s.method.clone(), format!("{disk:?} -> {captured}"))
                })
                .collect(),
            skipped: vec![],
            offer_root: !st.is_root,
            sudo_note,
            baremetal: true,
            capacity_note,
        });
        st.msg = format!(
            "confirm the BARE-METAL restore — {disk:?} WILL BE WIPED — [y] elevate · [n] cancel"
        );
        return;
    }
    let opts = NativeOpts {
        selection: Some(sel.clone()),
        ..NativeOpts::default()
    };
    match exec::prepare(&rd.day, &opts) {
        Ok(prepared) => {
            let skipped: Vec<(String, String, String)> = prepared
                .skipped()
                .iter()
                .map(|s| (s.name.clone(), s.engine.clone(), s.reason.clone()))
                .collect();
            let offer_root = !st.is_root && !skipped.is_empty();
            let sudo_note = !st.is_root && sel.iter().any(|s| s.method == "borg");
            st.restore_confirm = Some(RestoreConfirm {
                included: sel
                    .iter()
                    .map(|s| {
                        let target = s
                            .target
                            .as_ref()
                            .map(|t| t.display().to_string())
                            .or_else(|| {
                                rd.day
                                    .sources
                                    .iter()
                                    .find(|x| x.name == s.name)
                                    .map(|x| x.captured.clone())
                            })
                            .unwrap_or_else(|| "?".to_string());
                        (s.name.clone(), s.method.clone(), target)
                    })
                    .collect(),
                skipped,
                offer_root,
                sudo_note,
                baremetal: false,
                capacity_note: {
                    // Kyo 2026-12-21: informational payload total for the
                    // file-restore flow too — the targets are existing
                    // filesystems the user chose, so this is context, not
                    // a gate (a live-USB statvfs of captured paths would be
                    // meaningless anyway).
                    let (payload, missing) = payload_bytes(&rd, false);
                    let unknown = if missing > 0 {
                        format!(" (at least — {missing} size(s) unknown)")
                    } else {
                        String::new()
                    };
                    Some(format!(
                        " payload ~{}{unknown} across {} source(s)",
                        keel_core::engine::human(payload),
                        sel.len()
                    ))
                },
            });
            st.msg = if offer_root {
                "confirm the restore — [y] elevate · [s] run without root · [n] cancel".into()
            } else {
                "confirm the restore — [y] start · [n] cancel".into()
            };
        }
        Err(e) => st.msg = format!("{e:#}"),
    }
}

/// The confirm overlay (8e.2) — centered CONTENT-SIZED box (house pattern:
/// a full-area box does NOT erase what's underneath — ratatui gotcha).
/// Shows exactly what will run and what `prepare` would SKIP for lack of
/// root.
///
/// Kyo 1aaca6d#B3: real BUTTONS (house directive — every action clickable,
/// keys keep working in parallel). The clicks stash their mirrored key
/// (`rstc:` commands → `pending_confirm_click`); the run loop feeds it
/// through the same confirm decision path the keyboard uses.
pub(crate) fn render_restore_confirm(f: &mut Frame, st: &mut State, area: ratatui::layout::Rect) {
    let Some(c) = st.restore_confirm.as_ref() else { return; };
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::raw("")));
    if let Some(note) = &c.capacity_note {
        lines.push(Line::styled(
            note.clone(),
            Style::default().fg(Color::Cyan),
        ));
    }
    if c.baremetal {
        let red = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
        lines.push(Line::styled(
            " /!\\ BARE-METAL RESTORE — the target disk will be WIPED:",
            red,
        ));
        lines.push(Line::styled(
            "   GPT + filesystems + subvols re-provisioned from the capture,",
            red,
        ));
        lines.push(Line::styled(
            "   then the content restored. Everything on it is GONE.",
            red,
        ));
        lines.push(Line::from(Span::raw("")));
    }
    lines.push(Line::styled(
        format!(" will restore {} source(s):", c.included.len()),
        Style::default().fg(Color::White),
    ));
    for (name, engine, target) in &c.included {
        lines.push(Line::styled(
            format!("   {name} [{engine}] -> {target}"),
            Style::default().fg(Color::Green),
        ));
    }
    if !c.skipped.is_empty() {
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            format!(
                " /!\\ {} source(s) will be SKIPPED (target not writable as you):",
                c.skipped.len()
            ),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
        for (name, engine, reason) in &c.skipped {
            lines.push(Line::styled(
                format!("   {name} [{engine}] — {reason}"),
                Style::default().fg(Color::Yellow),
            ));
        }
    }
    // Kyo 1aaca6d#B3: the [y]/[s]/[n] verb lines are gone — the button
    // bar below carries the key hints (house convention: label + (key)).
    if c.sudo_note {
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            " note: sudo strips BORG_PASSPHRASE unless your sudoers keeps it —",
            Style::default().fg(Color::White),
        ));
        lines.push(Line::styled(
            "       the borg source may fail elevated; [s] avoids sudo entirely",
            Style::default().fg(Color::White),
        ));
    }
    // Buttons (Kyo 1aaca6d#B3). The bare-metal case needs root for the
    // wipe — "Run without root" is DISABLED there (the `s` key path
    // refuses it too, with a message).
    let mut btns: Vec<buttons::BtnSpec> = Vec::new();
    if c.offer_root {
        btns.push(buttons::BtnSpec::new("rstc:yes", "Elevate", Some('y')));
        if !c.baremetal {
            btns.push(buttons::BtnSpec::new(
                "rstc:noroot",
                "Run without root",
                Some('s'),
            ));
        }
    } else {
        btns.push(buttons::BtnSpec::new("rstc:yes", "Start", Some('y')));
    }
    btns.push(
        buttons::BtnSpec::new("rstc:cancel", "Cancel", None)
            .with_hint(" (n/esc)"),
    );

    // Size the box to the content (width capped, height clamped to the
    // area), centered — same idiom as the name/restore prompts. The box
    // is at least as wide as the button bar needs, so the buttons never
    // wrap (bar_h = 3 = one button row).
    let content_w = lines.iter().map(|l| l.width()).max().unwrap_or(40).max(40);
    let need: u16 = btns
        .iter()
        .map(|b| buttons::button_width(&b.text()))
        .sum::<u16>()
        + 2 * btns.len().saturating_sub(1) as u16;
    let w = area
        .width
        .saturating_sub(4)
        .min(content_w as u16 + 4)
        .max(need + 4)
        .clamp(40, 110);
    let bar_h = 3u16;
    let h = (lines.len() as u16 + bar_h + 2)
        .min(area.height.saturating_sub(2))
        .max(5);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Modal contract (Kyo 12-22): clicks outside this rect are swallowed.
    st.hits.overlay_rects.push(parea);
    overlay(
        f,
        parea,
        Block::default()
            .borders(ratatui::widgets::Borders::ALL)
            .title(" confirm restore ")
            .border_style(Style::default().fg(Color::Yellow)),
        lines,
        true,
        (0, 0),
    );
    // The button bar rides INSIDE the box (house pattern — scanpicker /
    // disk picker), and the box is sized so the content never bleeds
    // under it.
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
