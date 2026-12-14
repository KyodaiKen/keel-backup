//! keel TUI — capabilities, plan, profile, live log.
//!
//! Keys:
//!   1-4 / ← →   tabs          i            toggle hidden capabilities
//!   ↑ ↓         select/scroll Enter        start run (log tab — elevates
//!                                           via sudo when unprivileged, #11)
//!                                           / pick device
//!   d           destination device picker (stamps a candidate into the
//!               profile — TODO #5b); s saves the profile to disk
//!   y / n       confirm / cancel  r        reload profile
//!   q or Esc    quit (press twice while a run is going)

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, Read, Stdout};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Tabs};
use ratatui::{Frame, Terminal};

use crate::detect::{self, Capability};
use crate::engine::human;
use crate::plan::{self, EventArc, Plan, RunEvent};
use crate::profile::{self, DestinationCandidate};
use crate::progress;
use crate::suggest;

const TABS: [&str; 4] = [" capabilities ", " plan ", " profile ", " log "];

/// Open destination device picker (TODO #5b): the candidate block devices
/// plus the current selection/scroll.
#[derive(Debug, Clone)]
struct Pick {
    devices: Vec<detect::BlockDev>,
    sel: usize,
    scroll: usize,
}

/// Profile switcher overlay (#18): the profiles available to switch between,
/// plus the cursor/scroll. Opened with `p`; Enter loads the selected profile.
#[derive(Debug, Clone)]
struct Switch {
    entries: Vec<profile::ProfileEntry>,
    sel: usize,
    scroll: usize,
}

/// What a name prompt's submit does (#18): the prompt primitive is shared —
/// `n` seeds a brand-new profile, and saving a profile that has never been
/// on disk asks for a name first (Kyo, 2026-12-14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NamePurpose {
    /// `n` flow: validate the name and seed a profile under `profiles/<name>.yaml`.
    NewProfile,
    /// Save flow: name the current never-on-disk profile, retarget it under
    /// `profiles/<name>.yaml`, and save it there.
    SaveAs,
}

/// New-profile name prompt (#18): a hand-rolled single-line text input —
/// ratatui 0.29 has no input widget and keel adds no deps. Opened with `n`;
/// Enter validates the name and seeds a profile under it, Esc cancels.
/// The same primitive the Inc 4b settings editor reuses.
#[derive(Debug, Clone)]
struct NamePrompt {
    title: String,
    chars: Vec<char>,
    cursor: usize,
    purpose: NamePurpose,
}

/// Settings field editor overlay (#18 Inc 4b): opened with `e`. List mode —
/// ↑↓ move, Enter edits the value under the cursor, Esc/q close. Edit mode —
/// a hand-rolled single-line input (same primitive as the name prompt):
/// Enter validates + applies (errors keep the input open), Esc returns to
/// the list. Applies mark the field's top-level node `touched` + dirty — `s`
/// saves targeted (Inc 4a), `r` reloads discards. Since Inc 4c the list can
/// drill into a single source (`drill`): the rows become that source's
/// fields and their edits mark the `sources` node.
#[derive(Debug, Clone)]
struct FieldEditor {
    sel: usize,
    scroll: usize,
    /// Field being edited (None = list mode).
    editing: Option<FieldId>,
    /// Source being drilled into (None = main field list).
    drill: Option<usize>,
    /// Source field being edited (None = list mode).
    src_editing: Option<SrcFieldId>,
    /// List-mode picker (Inc 4d): the methods/subvolumes checkbox lists and
    /// the category dropdown. Mutually exclusive with the two text-edit
    /// fields above (None = no picker open).
    list_edit: Option<ListEdit>,
    /// Half-configured borg block (Inc 4d-fix): while `methods.borg` is
    /// absent, edits to the borg fields land here; the block materialises
    /// in the profile once repo + passphrase_file are both set. Transient
    /// UI state — discarded when the editor closes.
    borg_stage: Option<profile::BorgMethod>,
    chars: Vec<char>,
    cursor: usize,
}

/// One option of a list-mode picker (Inc 4d). `value` is what gets written
/// on apply; the category dropdown uses the empty string as its `custom…`
/// sentinel (a real category is never empty).
#[derive(Debug, Clone)]
struct ListOption {
    label: String,
    value: String,
    /// Checked when the picker opens — the field's current state.
    checked: bool,
}

/// List-mode edit state (Inc 4d, Kyo's picker specs): methods/subvolumes
/// are checkbox lists (`multi` — space toggles, Enter applies the checked
/// set), the category is a dropdown (Enter/space applies the highlighted
/// row). `hint` explains the picker inside its box.
#[derive(Debug, Clone)]
struct ListEdit {
    field: SrcFieldId,
    multi: bool,
    options: Vec<ListOption>,
    sel: usize,
    hint: String,
}

#[derive(Debug, Clone)]
struct State {
    tab: usize,
    // capabilities
    caps: Vec<Capability>,
    cap_sel: usize,
    cap_show_hidden: bool,
    cap_scroll: usize,
    // profile + plan
    profile: Option<(PathBuf, profile::Profile)>,
    profile_yaml: String,
    profile_err: Option<String>,
    plan: Option<Plan>,
    plan_err: Option<String>,
    profile_scroll: usize,
    // Source-selection cursor on the plan tab (#14; checkbox rework Kyo
    // 2026-12-14): ROW index over ALL sources in profile order
    // (plan.items + plan.skipped interleaved by idx).
    plan_sel: usize,
    // run
    events: Vec<Line<'static>>,
    bars: BTreeMap<usize, (u64, u64)>,
    // per-source finite total estimate (preflight) + start instant (ETA base)
    totals: BTreeMap<usize, u64>,
    starts: BTreeMap<usize, Instant>,
    // sources that have emitted at least one Progress event (keel #9): a
    // source WITH a total but without live signal (borg, or squashfs on a
    // host without stdbuf) renders indeterminate instead of a dead 0% bar.
    live: BTreeSet<usize>,
    // run-total bar (keel #9): Σ SourceTotal (finite estimates only — borg /
    // plain contribute 0 and stay honestly unfilled) vs Σ actual raw bytes
    // moved (SourceDone payload + live streams' current raw).
    run_total: u64,
    run_done_raw: u64,
    run_start: Option<Instant>,
    running: bool,
    run_done: Option<bool>,
    confirm_start: bool,
    quit_confirm: bool,
    log_scroll: usize,
    msg: String,
    // destination picker (#5b) + unsaved-profile flag
    picker: Option<Pick>,
    // profile switcher overlay (#18)
    switcher: Option<Switch>,
    // new-profile name prompt (#18)
    name_prompt: Option<NamePrompt>,
    // settings field editor overlay (#18 Inc 4b)
    field_editor: Option<FieldEditor>,
    // The loaded profile has never been on disk (seeded from detection):
    // `s` asks for a name under profiles/ before writing instead of silently
    // creating whatever path the session started with (Kyo, 2026-12-14).
    // The `n` flow already named its profile up front → false.
    needs_name: bool,
    // Set once the settings editor applied the `name` field: a brand-new
    // profile's internal name then stays as typed instead of following the
    // file name (Kyo, 2026-12-14). Reset by reload() and by seeding.
    name_set_in_editor: bool,
    profile_dirty: bool,
    // Targeted-save tracking (#18 Inc 4a): the top-level YAML nodes edited
    // in memory this session. `s` replaces exactly these nodes in the file
    // as written — every other byte (comments, key order, untouched nodes)
    // survives. Seeding marks `destination` (onboarding stamps it next),
    // source removal marks `sources`; Inc 4b's settings editor marks its
    // own nodes. Empty + dirty → nothing to rewrite targeted → the
    // whole-document re-serialize fallback.
    touched: BTreeSet<&'static str>,
    // Onboarding (#14): the verbatim `keel suggest` YAML this session seeded
    // from, when no profile file existed yet. `s` saves it to disk as-written
    // (comments intact); targeted node replacement takes over once the file
    // exists. None whenever a real profile was loaded from disk.
    seeded: Option<String>,
    // The profile this session works on: a path, or a name under profiles/
    // (None = default lookup). Owned by State so reload, save and the
    // elevated run all key off the SAME profile — switching (#18) is just
    // "set active_ref + reload".
    active_ref: Option<String>,
    // #11 root elevation: is_root cached at startup; pending_elevated is set
    // by run_app after `sudo -v` succeeds — run_loop then auto-starts the
    // elevated run (no second confirmation).
    is_root: bool,
    pending_elevated: bool,
}

impl State {
    fn new(profile_ref: Option<String>) -> Self {
        let mut st = State {
            tab: 0,
            caps: detect::registry(),
            cap_sel: 0,
            cap_show_hidden: false,
            cap_scroll: 0,
            profile: None,
            profile_yaml: String::new(),
            profile_err: None,
            plan: None,
            plan_err: None,
            profile_scroll: 0,
            plan_sel: 0,
            events: Vec::new(),
            bars: BTreeMap::new(),
            totals: BTreeMap::new(),
            starts: BTreeMap::new(),
            live: BTreeSet::new(),
            run_total: 0,
            run_done_raw: 0,
            run_start: None,
            running: false,
            run_done: None,
            confirm_start: false,
            quit_confirm: false,
            log_scroll: 0,
            msg: String::new(),
            picker: None,
            switcher: None,
            name_prompt: None,
            field_editor: None,
            needs_name: false,
            name_set_in_editor: false,
            profile_dirty: false,
            touched: BTreeSet::new(),
            seeded: None,
            active_ref: profile_ref,
            is_root: detect::euid() == 0,
            pending_elevated: false,
        };
        st.reload();
        st
    }

    /// (Re)load the profile + rebuild the plan (from `self.active_ref`).
    fn reload(&mut self) {
        if self.profile_dirty {
            self.msg = "reload discarded unsaved profile changes".into();
        }
        self.profile_dirty = false;
        self.touched.clear();
        self.profile = None;
        self.plan = None;
        self.profile_err = None;
        self.plan_err = None;
        self.profile_yaml = String::new();
        self.seeded = None;
        self.needs_name = false;
        // The editor's fields/values belong to the profile being replaced —
        // including an explicitly typed name (name-sync, Kyo 2026-12-14).
        self.name_set_in_editor = false;
        self.field_editor = None;
        let ref_owned = self.active_ref.clone();
        match profile::load(ref_owned.as_deref()) {
            Ok((pp, prof)) => {
                self.profile_yaml =
                    serde_yaml::to_string(&prof).unwrap_or_else(|_| "<profile>".into());
                match plan::build_plan(&pp, &prof) {
                    Ok(p) => self.plan = Some(p),
                    Err(e) => self.plan_err = Some(format!("{e:#}")),
                }
                self.profile = Some((pp, prof));
            }
            Err(e) => {
                self.profile_err = Some(format!(
                    "{e:#}\n\nHint: `keel suggest > ~/.config/keel/profile.yaml`"
                ));
                // Surface the failure on EVERY tab, not just the profile
                // tab: a broken profile used to show a silent "no plan"
                // wherever the user happened to be (Kyo, 2026-12-14 —
                // the duplicated-sources corruption gave no reason at all).
                let reason = e
                    .chain()
                    .last()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown error".into());
                self.msg =
                    format!("profile failed to load: {reason} — full error on the profile tab (3)");
            }
        }
        self.caps = detect::registry();
        if self.cap_sel >= self.visible_cap_idx().len() {
            self.cap_sel = 0;
        }
        // Keep the source-selection cursor inside the (possibly shorter)
        // plan after a reload / active-toggle.
        let n_items = self
            .plan
            .as_ref()
            .map(|p| p.items.len() + p.skipped.len())
            .unwrap_or(0);
        if self.plan_sel >= n_items {
            self.plan_sel = n_items.saturating_sub(1);
        }
    }

    /// Indices (into `caps`) that are currently visible in the dropdown.
    fn visible_cap_idx(&self) -> Vec<usize> {
        (0..self.caps.len())
            .filter(|&i| self.cap_show_hidden || self.caps[i].applicable)
            .collect()
    }
}

fn apply_event(st: &mut State, e: &RunEvent) {
    match e {
        RunEvent::Note(s) => st
            .events
            .push(Line::styled(format!("   · {s}"), Style::default().fg(Color::DarkGray))),
        RunEvent::Destination(s) => st
            .events
            .push(Line::styled(format!("   ▸ {s}"), Style::default().fg(Color::Cyan))),
        RunEvent::DayDir(s) => st
            .events
            .push(Line::styled(
                format!("   ▸ day dir: {s}"),
                Style::default().fg(Color::Cyan),
            )),
        RunEvent::SourceStart { idx, label, engine, out_rel } => {
            // Multi-stream sources share one bar: don't reset the cumulative
            // bytes when the next stream starts; the start instant spans all
            // streams of the source (ETA rate base).
            st.bars.entry(*idx).or_insert((0, 0));
            st.starts.entry(*idx).or_insert_with(Instant::now);
            st.events.push(Line::styled(
                format!("   ▶ {label}  →  {out_rel}   [{engine}]"),
                Style::default().fg(Color::Yellow),
            ));
        }
        RunEvent::SourceTotal { idx, total } => {
            if let Some(t) = total {
                st.totals.insert(*idx, *t);
                // The run-total denominator grows as each source's preflight
                // lands — honest: the bar weights what has been planned so
                // far, and self-corrects when the next estimate arrives.
                st.run_total = st.run_total.saturating_add(*t);
            }
        }
        RunEvent::Progress { idx, raw, written } => {
            if let Some(v) = st.bars.get_mut(idx) {
                *v = (*raw, *written);
            }
            st.live.insert(*idx);
        }
        // Per-stream completion line; the live bar stays until SourceDone
        // (multi-subvolume sources emit this once per stream).
        RunEvent::SourceOk { engine, note, .. } => {
            st.events.push(Line::styled(
                format!("   ✔ done [{engine}]: {note}"),
                Style::default().fg(Color::Green),
            ));
        }
        RunEvent::SourceFail { idx, err } => {
            st.bars.remove(idx);
            st.totals.remove(idx);
            st.starts.remove(idx);
            st.live.remove(idx);
            st.events.push(Line::styled(format!("   ✘ failed: {err}"), Style::default().fg(Color::Red)));
        }
        RunEvent::SourceDone { idx, raw, .. } => {
            st.bars.remove(idx);
            st.totals.remove(idx);
            st.starts.remove(idx);
            st.live.remove(idx);
            // Actual bytes moved → run-total bar numerator (keel #9).
            st.run_done_raw = st.run_done_raw.saturating_add(*raw);
        }
        RunEvent::Manifest(s) => st
            .events
            .push(Line::styled(format!("   ▸ manifest: {s}"), Style::default().fg(Color::Cyan))),
        RunEvent::Retained(s) => st
            .events
            .push(Line::styled(format!("   ▸ {s}"), Style::default().fg(Color::Cyan))),
        RunEvent::Done => {
            st.events
                .push(Line::styled("   ✔ run complete", Style::default().fg(Color::Green)));
            st.run_done = Some(true);
        }
    }
}

fn spawn_run(shared: Arc<Mutex<State>>) -> Result<()> {
    let (_pp, prof) = {
        let st = shared.lock().expect("state lock");
        st.profile.clone().ok_or_else(|| anyhow!("no profile loaded — see the profile tab"))?
    };
    let p = {
        let st = shared.lock().expect("state lock");
        st.plan.clone().ok_or_else(|| anyhow!("no plan (source check failed) — see the plan tab"))?
    };
    let s2 = shared.clone();
    let ev: EventArc = Arc::new(Mutex::new(move |e: &RunEvent| {
        if let Ok(mut st) = s2.lock() {
            apply_event(&mut st, e);
        }
    }));
    let s3 = shared.clone();
    std::thread::spawn(move || {
        // #7a (2026-12-13): this Err used to be dropped (`let _ =`), so a
        // run failing before the first event (e.g. the root check) ended
        // with "run finished with errors ✘ — see log" over an EMPTY log.
        // Capture it; finish_run renders the full context chain.
        let result = plan::run(&p, &prof, &ev, false);
        if let Ok(mut st) = s3.lock() {
            finish_run(&mut st, &result);
        }
    });
    {
        let mut st = shared.lock().expect("state lock");
        st.running = true;
        st.confirm_start = false;
        st.msg = "run started — streaming…".into();
        // Fresh run-total accounting (keel #9): a re-run must not inherit
        // the previous run's totals/done bytes.
        st.run_total = 0;
        st.run_done_raw = 0;
        st.run_start = Some(Instant::now());
    }
    Ok(())
}

/// End-of-run finalization: #7a (2026-12-13) — surface `plan::run`'s error
/// in the log instead of dropping it. Two failure shapes:
///
/// * **Err before the first event** (root check, destination mount/write
///   failure): the log used to stay EMPTY while the status line claimed
///   "see log". Now the full anyhow context chain lands in the log, red.
/// * **Err after `Done`** (`plan::run` emits Done BEFORE it bails on
///   failed sources): Done set run_done=true, so the status bar said DONE
///   and the message ✔. An Err now overrides that — the run ended WITH
///   failures, and the log gets a red summary line explaining why.
fn finish_run(st: &mut State, result: &anyhow::Result<()>) {
    st.running = false;
    if let Err(e) = result {
        st.events.push(Line::styled(
            format!("   ✘ run failed: {e:#}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
        st.run_done = Some(false);
    }
    if st.run_done.is_none() {
        // Defensive: Ok without a Done event (early return paths).
        st.run_done = Some(result.is_ok());
    }
    st.msg = if st.run_done == Some(true) {
        "run finished ✔ — see log".into()
    } else {
        "run finished with errors ✘ — see log".into()
    };
}

/// #11: red failure note into the log (elevation problems). The TUI redraws
/// after run_app re-enters the loop, so the note is visible on the log tab.
fn fail_log(shared: &Arc<Mutex<State>>, text: &str) {
    if let Ok(mut st) = shared.lock() {
        st.events.push(Line::styled(
            format!("   ✘ {text}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
        st.msg = "elevation failed — see log".into();
    }
}

/// #11: authenticate with `sudo -v` while the terminal is free (run_app has
/// already left raw mode / the alt screen, so the password prompt is clean).
/// Returns true when credentials are cached and the elevated run may start.
fn elevate_auth(shared: &Arc<Mutex<State>>) -> bool {
    match Command::new("sudo").arg("-v").status() {
        Ok(s) if s.success() => true,
        Ok(s) => {
            fail_log(shared, &format!("elevation failed: sudo exited with {s} — no run started"));
            false
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fail_log(shared, "elevation failed: sudo not found — run manually: sudo keel run");
            false
        }
        Err(e) => {
            fail_log(shared, &format!("elevation failed: {e} — no run started"));
            false
        }
    }
}

/// One JSON line → RunEvent (the elevated-run child protocol, #11). Split
/// out for tests; the parser thread feeds it line by line.
fn parse_run_event(line: &str) -> Result<RunEvent> {
    serde_json::from_str(line).context("parsing a RunEvent JSON line")
}

/// #11: start the run as a privileged child (`sudo keel run --json-events`)
/// and pump its JSON event stream through the SAME `apply_event` path an
/// in-process run uses. The TUI itself stays unprivileged — profile saves
/// and UI state keep the user's ownership; only the backup work is root.
///
/// Called from run_loop right after `sudo -v` succeeded (run_app re-entered
/// the loop with `pending_elevated`). The child re-reads the profile from
/// disk, so callers must have guarded against unsaved edits.
fn spawn_elevated_run(shared: Arc<Mutex<State>>) -> Result<()> {
    let exe = std::env::current_exe().context("locating own binary")?;
    let mut cmd = Command::new("sudo");
    cmd.arg("--").arg(&exe);
    // The elevated child re-reads the profile from disk, so it must be told
    // WHICH profile — the active one (possibly a named profile the user
    // switched to), not whatever the default lookup happens to find.
    {
        let st = shared.lock().expect("state lock");
        if let Some(p) = &st.active_ref {
            cmd.args(["--profile", p]);
        }
    }
    cmd.args(["run", "--json-events"]);
    // Auth already happened via `sudo -v`; never prompt mid-run (a prompt
    // in raw mode would be garbled). stdin closed = fail fast instead.
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .context("spawning elevated run (sudo keel run --json-events)")?;

    let stdout = child.stdout.take().context("elevated run: stdout pipe")?;
    let stderr = child.stderr.take().context("elevated run: stderr pipe")?;

    // Mark running BEFORE the pump threads exist — a fast child could
    // otherwise finish (finalizer sets running=false) before this function
    // returns and re-sets it, leaving the UI stuck on RUNNING….
    {
        let mut st = shared.lock().expect("state lock");
        st.running = true;
        st.confirm_start = false;
        st.msg = "elevated run started — streaming…".into();
    }

    // stderr collector: the child's diagnostics (sudo/keel errors) surface
    // in the log if the run fails.
    let err_join = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut s);
        s
    });

    // stdout parser: one JSON RunEvent per line → apply_event. A non-JSON
    // line means a protocol violation — fail loudly (#7a spirit); the
    // finalizer kills the child.
    let s2 = shared.clone();
    let parse_join = std::thread::spawn(move || -> anyhow::Result<()> {
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let e = parse_run_event(&line)
                .with_context(|| format!("elevated run emitted a non-JSON line: {line}"))?;
            if let Ok(mut st) = s2.lock() {
                apply_event(&mut st, &e);
            }
        }
        Ok(())
    });

    let s3 = shared.clone();
    std::thread::spawn(move || {
        let parse = parse_join
            .join()
            .unwrap_or_else(|e| Err(anyhow!("event parser thread died: {e:?}")));
        let stderr_text = err_join.join().unwrap_or_default();
        let result: anyhow::Result<()> = match parse {
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
            Ok(()) => match child.wait() {
                Ok(s) if s.success() => Ok(()),
                Ok(s) => {
                    let mut m = format!("elevated run exited with {s}");
                    if !stderr_text.trim().is_empty() {
                        m.push_str(&format!(" — {}", stderr_text.trim()));
                    }
                    Err(anyhow!(m))
                }
                Err(e) => Err(anyhow!("waiting for the elevated run: {e}")),
            },
        };
        if let Ok(mut st) = s3.lock() {
            finish_run(&mut st, &result);
        }
    });

    Ok(())
}

/// Short human description of a destination candidate (status messages).
fn cand_desc(c: &DestinationCandidate) -> String {
    match c {
        DestinationCandidate::Uuid { uuid } => format!("uuid {uuid}"),
        DestinationCandidate::Path { path } => format!("path {}", path.display()),
        DestinationCandidate::Device { device } => format!("device {}", device.display()),
        DestinationCandidate::Label { label } => format!("label {label}"),
    }
}

/// Stamp the picker selection into the loaded profile (TODO #5b): the
/// chosen candidate REPLACES the candidate list (the picker is "this is my
/// backup destination") and the plan is rebuilt so the plan tab + run see
/// it. The change is **not** written to disk — Kyo (2026-12-13): picking a
/// destination should not auto-save. `profile_dirty` is set, the status bar
/// shows UNSAVED, and the user commits with `s`; the quit guard refuses to
/// discard unsaved changes silently.
fn picker_stamp(st: &mut State) {
    let Some(pick) = st.picker.as_ref() else { return };
    let dev = &pick.devices[pick.sel.min(pick.devices.len().saturating_sub(1))];
    let cand = match detect::candidate_for(dev, &pick.devices) {
        Some(c) => c,
        None => {
            st.msg = if dev.is_disk {
                format!(
                    "{}: partitioned, but no partition carries a fs UUID — \
                     pick a partition with a filesystem, or format the disk first",
                    dev.name
                )
            } else {
                format!(
                    "{} carries no filesystem UUID — nothing stable to stamp (pick another device)",
                    dev.name
                )
            };
            return;
        }
    };
    // Where the chosen device is mounted right now (desktop auto-mounts
    // show up here) — reported in the stamp message so the plan's mount
    // point doesn't look disconnected from reality (Kyo, 2026-12-13).
    let mounted_now = dev.mounted_at.clone();
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded — nothing to stamp".into();
        return;
    };
    prof.destination.candidates = vec![cand.clone()];
    st.profile_dirty = true;
    st.touched.insert("destination");
    match plan::build_plan(pp, prof) {
        Ok(p) => st.plan = Some(p),
        Err(e) => {
            // Don't leave a stale plan on screen — the profile changed, so
            // the old plan no longer describes it.
            st.plan = None;
            st.plan_err = Some(format!("{e:#}"));
        }
    }
    st.profile_yaml = serde_yaml::to_string(prof).unwrap_or_else(|_| "<profile>".into());
    st.picker = None;
    // NOT saved here — the stamp only touches the in-memory profile and sets
    // profile_dirty. The user commits with `s` (save_profile); the quit guard
    // protects the change until then.
    let note = mounted_now
        .map(|m| format!(" (device currently mounted at {m})"))
        .unwrap_or_default();
    st.msg = format!(
        "destination → {}{note}  ·  UNSAVED — press s to save",
        cand_desc(&cand)
    );
}

/// Onboarding (#14): seed a starting profile from this host's detection —
/// the exact `keel suggest` code path the CLI uses, so what lands here is
/// what `keel suggest` prints. In-memory only: the profile is marked dirty
/// and the quit guard protects it; nothing touches disk until `s`. Refuses
/// to clobber an already-loaded profile (delete/reload first).
fn seed_suggested(st: &mut State) {
    seed_suggested_into(st, profile::default_path());
}

/// Generate + parse + plan a suggested profile and load it into `st`,
/// targeting `pp`. Marks the profile dirty (nothing on disk until `s`) and
/// points `active_ref` at `pp`, so save, reload and the elevated run all
/// key off the SAME file (#18). The Err string is the user-facing message.
/// Shared by `o` (seed) and `n` (new named profile).
fn load_suggested_into(st: &mut State, pp: PathBuf) -> Result<(), String> {
    let sug = suggest::generate(None).map_err(|e| format!("onboarding failed: {e:#}"))?;
    let prof: profile::Profile = serde_yaml::from_str(&sug.yaml)
        .map_err(|e| format!("suggested profile failed to parse: {e}"))?;
    match plan::build_plan(&pp, &prof) {
        Ok(p) => st.plan = Some(p),
        Err(e) => st.plan_err = Some(format!("{e:#}")),
    }
    st.profile_yaml = sug.yaml.clone();
    st.profile = Some((pp.clone(), prof));
    st.profile_err = None;
    st.seeded = Some(sug.yaml);
    // Fresh profile: any name set in the editor belonged to the profile
    // being replaced (name-sync, Kyo 2026-12-14).
    st.name_set_in_editor = false;
    st.profile_dirty = true; // seeded — not on disk until saved
    st.active_ref = Some(pp.to_string_lossy().into_owned());
    // Onboarding stamps a destination next, so the seeded profile's save is
    // targeted from the start (the destination node is replaced, everything
    // else — comments included — survives byte-for-byte).
    st.touched.insert("destination");
    Ok(())
}

/// [`seed_suggested`] against an explicit target path — the seam tests use
/// to seed into a temp dir instead of the real `~/.config/keel/profile.yaml`.
fn seed_suggested_into(st: &mut State, pp: PathBuf) {
    if st.profile.is_some() {
        st.msg = "a profile is already loaded — nothing to seed (r reloads)".into();
        return;
    }
    match load_suggested_into(st, pp.clone()) {
        Err(e) => st.msg = e,
        Ok(()) => {
            // Never on disk yet — `s` will ask for a name under profiles/
            // instead of silently creating the default profile.yaml (Kyo,
            // 2026-12-14).
            st.needs_name = true;
            st.msg = "seeded a starting profile from detection (unsaved) — [d] pick a destination, [s] asks for a name and saves".into();
        }
    }
}

/// Write the in-memory profile back to its file. Targeted edit: exactly the
/// top-level nodes in `st.touched` are replaced in the file as written, so
/// the `keel suggest` comments and every untouched field survive byte-for-byte
/// (Kyo, 2026-12-13). Node values come from the in-memory profile as YAML
/// values, so future editing phases need no save-side code — they just mark
/// their nodes. For a freshly seeded onboarding profile (#14) that isn't on
/// disk yet, the verbatim suggested YAML is the base — same comment
/// preservation. Whole-document re-serialization is the fallback when a
/// touched node could not be targeted (missing from the original) — there
/// the header says comments are lost. A node the in-memory profile omits (a
/// cleared Option) is removed from the file. Called by `s` only (a picker
/// stamp never auto-saves — Kyo, 2026-12-13); no-ops when nothing is dirty.
///
/// Save-ask (Kyo, 2026-12-14): a profile that has never been on disk
/// (`needs_name`, set by seeding from detection) is named before it is
/// written — the prompt opens and [`save_profile_named`] retargets it under
/// `profiles/<name>.yaml`. The default `profile.yaml` is only ever created
/// by the CLI (`keel suggest > ~/.config/keel/profile.yaml`).
fn save_profile(st: &mut State) {
    let Some((pp, _)) = st.profile.clone() else {
        st.msg = "no profile loaded".into();
        return;
    };
    if !st.profile_dirty {
        st.msg = "nothing to save — profile unchanged".into();
        return;
    }
    // A profile that has never been on disk (seeded from detection) needs a
    // name first — `s` opens the prompt instead of silently creating whatever
    // path the session started with (Kyo, 2026-12-14). The `n` flow named
    // its profile up front (needs_name=false) and saves straight through.
    if !pp.exists() && st.needs_name {
        st.name_prompt = Some(NamePrompt {
            title: "name this new profile".into(),
            chars: Vec::new(),
            cursor: 0,
            purpose: NamePurpose::SaveAs,
        });
        st.msg = "completely new profile — type a name, Enter saves it under profiles/, Esc cancels".into();
        return;
    }
    write_profile_to_disk(st);
}

/// The write half of [`save_profile`]: guards re-checked, then the targeted
/// node replacement over the file as written (or the seeded suggestion).
fn write_profile_to_disk(st: &mut State) {
    let Some((pp, prof)) = st.profile.clone() else {
        st.msg = "no profile loaded".into();
        return;
    };
    if !st.profile_dirty {
        st.msg = "nothing to save — profile unchanged".into();
        return;
    }
    // Base text for the targeted edit: the file on disk, else the seeded
    // suggestion (onboarding — not on disk yet).
    let original = std::fs::read_to_string(&pp).ok().or_else(|| st.seeded.clone());
    // Targeted node edits preserve the original file's comments: replace
    // every touched node, in sorted order (deterministic). A node the
    // in-memory profile omits (a cleared Option / emptied list —
    // skip_serializing_if) but the file still has is REMOVED: leaving the
    // stale value would silently undo the edit. A touched node missing from
    // the file cannot be targeted — if ANY is, `targeted` stays None and the
    // whole-document fallback kicks in (an edit must never be silently lost).
    let mut targeted = None;
    if let Some(orig) = original.as_deref() {
        if let Ok(prof_val) = serde_yaml::to_value(&prof) {
            let mut cur = orig.to_string();
            let mut replaced_any = false;
            let mut missing_any = false;
            for node in &st.touched {
                if let Some(v) = prof_val.get(*node) {
                    match profile::replace_top_level_node(&cur, node, v) {
                        Some(after) => {
                            cur = after;
                            replaced_any = true;
                        }
                        None => missing_any = true,
                    }
                } else if let Some(after) = profile::remove_top_level_node(&cur, node) {
                    cur = after;
                    replaced_any = true;
                }
                // else: node absent from both — nothing to do.
            }
            if replaced_any && !missing_any {
                targeted = Some(cur);
            }
        }
    }
    let text = match targeted {
        Some(t) => t,
        None => {
            let Ok(yaml) = serde_yaml::to_string(&prof) else {
                st.msg = "save failed: profile does not serialize".into();
                return;
            };
            format!(
                "# keel profile — re-serialized from the TUI (not every edited top-level node\n\
                 # could be targeted in the original file, so comments could not be preserved)\n{yaml}"
            )
        }
    };
    // Onboarding saves to ~/.config/keel/profile.yaml, which may not exist
    // yet — create the parent dir.
    if let Some(parent) = pp.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    match std::fs::write(&pp, text) {
        Ok(()) => {
            st.profile_dirty = false;
            st.touched.clear();
            st.msg = format!("profile saved → {}", pp.display());
        }
        Err(e) => st.msg = format!("save failed: {e}"),
    }
}

/// Save the current never-on-disk profile under a typed name (the save-ask
/// flow, Kyo 2026-12-14): retarget it to `profiles/<name>.yaml`, point
/// `active_ref` at the new file, clear the ask, and write. A taken target is
/// refused — the prompt stays open so the user can pick another name; the
/// profile is not retargeted and nothing is written.
fn save_profile_named(st: &mut State, target: PathBuf) {
    if st.profile.is_none() {
        st.msg = "no profile loaded".into();
        return;
    }
    if target.exists() {
        st.msg = format!("`{}` already exists — pick another name", target.display());
        return;
    }
    st.profile.as_mut().unwrap().0 = target.clone();
    st.active_ref = Some(target.to_string_lossy().into_owned());
    st.needs_name = false;
    st.name_prompt = None;
    // A brand-new profile's internal name follows the file name — unless the
    // settings editor set one explicitly (Kyo, 2026-12-14).
    if let Some(stem) = target.file_stem().map(|s| s.to_string_lossy().into_owned()) {
        sync_new_profile_name(st, &stem);
    }
    write_profile_to_disk(st);
}

/// Give a brand-new profile the name `name` — unless the user set the name
/// explicitly in the settings editor (Kyo, 2026-12-14: sync only when no
/// name was set in the editor). The `name` node is marked touched so the
/// targeted save actually writes the synced name into the file (the seeded
/// suggestion carries the detection hostname otherwise).
fn sync_new_profile_name(st: &mut State, name: &str) {
    if st.name_set_in_editor {
        return;
    }
    if let Some((_, prof)) = st.profile.as_mut() {
        prof.name = name.to_string();
    }
    st.touched.insert("name");
}

/// Open the destination picker: enumerate block devices root-free.
fn open_picker(st: &mut State) {
    let devs = detect::block_devices();
    if devs.is_empty() {
        st.msg = "no block devices visible (/sys/block unreadable — container?)".into();
        return;
    }
    st.picker = Some(Pick { devices: devs, sel: 0, scroll: 0 });
}

/// Open the profile switcher (#18): list the available profiles (default +
/// named) with the cursor on the currently loaded one. The loaded profile is
/// always included, even when it lives outside the standard config dirs (the
/// TUI launched with `--profile /path/to.yaml`).
fn open_switcher(st: &mut State) {
    let mut entries = profile::list_available();
    if let Some((pp, _)) = &st.profile {
        if !entries.iter().any(|e| &e.path == pp) {
            let name = pp
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| pp.display().to_string());
            entries.insert(
                0,
                profile::ProfileEntry {
                    name,
                    path: pp.clone(),
                    is_default: false,
                },
            );
        }
    }
    if entries.is_empty() {
        st.msg = "no profiles to switch to — seed one with `o` first".into();
        return;
    }
    let sel = st
        .profile
        .as_ref()
        .and_then(|(pp, _)| entries.iter().position(|e| &e.path == pp))
        .unwrap_or(0);
    st.switcher = Some(Switch {
        entries,
        sel,
        scroll: 0,
    });
}

/// Load the profile the switcher points at (#18). Refuses while the current
/// profile has unsaved changes — those edits belong to the profile you're
/// leaving, so save (`s`) or discard (`r`) first (same philosophy as the
/// elevate/quit guards). Switching is just "set active_ref + reload": the
/// reloaded profile becomes the save target, and the elevated run passes this
/// profile to the sudo'd child.
fn switch_to_profile(st: &mut State) {
    let Some(sw) = st.switcher.as_ref() else { return };
    if st.profile_dirty {
        st.msg = "save (s) or discard (r) before switching — unsaved changes belong to the current profile".into();
        return;
    }
    let entry = &sw.entries[sw.sel.min(sw.entries.len().saturating_sub(1))];
    let new_ref = entry.path.to_string_lossy().into_owned();
    let name = entry.name.clone();
    let path = entry.path.clone();
    st.switcher = None;
    st.active_ref = Some(new_ref);
    st.reload();
    st.msg = format!("switched to profile `{name}` → {}", path.display());
}

/// Validate a typed profile name (#18): trim, then require a non-empty
/// single path component — ASCII letters, digits, `-` `_` `.` only, and no
/// `..` anywhere (a name must never escape the profiles/ dir). Returns the
/// trimmed name.
fn valid_profile_name(name: &str) -> Result<String, String> {
    let t = name.trim();
    if t.is_empty() {
        return Err("profile name must not be empty".into());
    }
    if t == "." || t.contains("..") {
        return Err("profile name must not be `.` or contain `..`".into());
    }
    if !t
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(
            "profile name: ASCII letters, digits and - _ . only — no spaces, paths or unicode".into(),
        );
    }
    Ok(t.to_string())
}

/// Create a new named profile (#18): seed a detection profile under `name`
/// and make it the session's profile. Refuses to clobber an existing file,
/// and refuses while the current profile is dirty (unsaved edits belong to
/// the profile you're leaving — save `s` / discard `r` first, same
/// philosophy as the switch/elevate/quit guards). The name prompt stays
/// open on every refusal so the user can fix the name; on success it
/// closes, `active_ref` points at the new file, and nothing touches disk
/// until `s`.
fn create_profile_named(st: &mut State, name: &str, target: PathBuf) {
    if target.exists() {
        st.msg = format!(
            "`{}` already exists — pick another name, or switch to it with p",
            target.display()
        );
        return;
    }
    if st.profile_dirty {
        st.msg = "save (s) or discard (r) before creating a new profile — unsaved changes belong to the current one".into();
        return;
    }
    match load_suggested_into(st, target.clone()) {
        Err(e) => st.msg = e,
        Ok(()) => {
            st.name_prompt = None;
            // The name was given up front — `s` saves straight through,
            // no second ask (Kyo, 2026-12-14).
            st.needs_name = false;
            // The typed name IS the profile's name (sync rule of Kyo
            // 2026-12-14; the dirty-guard above makes an editor-set name
            // impossible here, the helper checks anyway).
            sync_new_profile_name(st, &name);
            st.msg = format!(
                "new profile `{name}` seeded from detection (unsaved) — [s] saves to {}",
                target.display()
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Settings field editor (#18 Inc 4b) — edit profile fields in place (`e`).
// ---------------------------------------------------------------------------

/// One editable profile setting. `node` is the top-level YAML node marked
/// `touched` on apply — saves stay targeted (Inc 4a). `optional` fields
/// accept an empty input = unset. `hint` shows in the edit line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldId {
    Name,
    Description,
    EnvFile,
    MountPoint,
    BackupsDir,
    MinFree,
    ZstdLevel,
    ZstdThreads,
    BorgRepo,
    BorgPassphraseFile,
    BorgCompression,
    BorgKeepDaily,
    BorgKeepWeekly,
    BorgKeepMonthly,
    RetentionKeep,
}

struct FieldDef {
    id: FieldId,
    label: &'static str,
    section: &'static str,
    node: &'static str,
    optional: bool,
    hint: &'static str,
}

const FIELDS: &[FieldDef] = &[
    FieldDef { id: FieldId::Name,               label: "name",            section: "profile",      node: "name",        optional: false, hint: "non-empty — shown in logs and the status bar" },
    FieldDef { id: FieldId::Description,        label: "description",     section: "profile",      node: "description", optional: true,  hint: "free text — empty unsets" },
    FieldDef { id: FieldId::EnvFile,            label: "env_file",        section: "profile",      node: "env_file",    optional: true,  hint: "KEY=VALUE secrets file path — empty unsets" },
    FieldDef { id: FieldId::MountPoint,         label: "mount_point",     section: "destination",  node: "destination", optional: false, hint: "non-empty — where the backup drive is mounted" },
    FieldDef { id: FieldId::BackupsDir,         label: "backups_dir",     section: "destination",  node: "destination", optional: false, hint: "non-empty — subdir under the mount point" },
    FieldDef { id: FieldId::MinFree,            label: "min_free",        section: "destination",  node: "destination", optional: true,  hint: "lower bound like 50G — empty unsets" },
    FieldDef { id: FieldId::ZstdLevel,          label: "zstd_level",      section: "engines",      node: "engines",     optional: false, hint: "number 1..=22" },
    FieldDef { id: FieldId::ZstdThreads,        label: "zstd_threads",    section: "engines",      node: "engines",     optional: true,  hint: "number ≥1 — empty = auto (all cores)" },
    FieldDef { id: FieldId::BorgRepo,           label: "repo",            section: "methods.borg", node: "methods",     optional: false, hint: "non-empty — repo dir or ssh:// URL" },
    FieldDef { id: FieldId::BorgPassphraseFile, label: "passphrase_file", section: "methods.borg", node: "methods",     optional: false, hint: "non-empty — file holding the repo passphrase" },
    FieldDef { id: FieldId::BorgCompression,    label: "compression",     section: "methods.borg", node: "methods",     optional: false, hint: "non-empty — borg spec, e.g. zstd,6" },
    FieldDef { id: FieldId::BorgKeepDaily,      label: "keep_daily",      section: "methods.borg", node: "methods",     optional: false, hint: "number ≥0 — 0 = off; all three 0 disables pruning" },
    FieldDef { id: FieldId::BorgKeepWeekly,     label: "keep_weekly",     section: "methods.borg", node: "methods",     optional: false, hint: "number ≥0 — 0 = off; all three 0 disables pruning" },
    FieldDef { id: FieldId::BorgKeepMonthly,    label: "keep_monthly",    section: "methods.borg", node: "methods",     optional: false, hint: "number ≥0 — 0 = off; all three 0 disables pruning" },
    FieldDef { id: FieldId::RetentionKeep,      label: "keep",            section: "retention",    node: "retention",   optional: true,  hint: "number ≥1 — day dirs kept per host — empty unsets" },
];

/// The editable fields for this profile. The borg fields appear once borg
/// is actually in play: the block exists, or any source selects the borg
/// method (Kyo, 2026-12-14: selecting borg with no `methods.borg` block
/// used to dead-end — the fields were hidden AND the plan refused to
/// rebuild). They double as the creation flow: with both required values
/// set, the block materialises (see [`field_apply`]).
fn visible_fields(prof: &profile::Profile) -> Vec<&'static FieldDef> {
    let borg_used = prof
        .sources
        .iter()
        .any(|s| methods_of(s).map(|m| m.iter().any(|m| m == "borg")).unwrap_or(false));
    FIELDS
        .iter()
        .filter(|f| {
            f.section != "methods.borg" || prof.methods.borg.is_some() || borg_used
        })
        .collect()
}

/// The current value of a field as editable text (empty = unset). Borg
/// fields read the live block, else the editor's staged half-block, else
/// the YAML defaults (so the user sees what materialising would produce).
fn field_value(id: FieldId, prof: &profile::Profile, stage: Option<&profile::BorgMethod>) -> String {
    match id {
        FieldId::Name => prof.name.clone(),
        FieldId::Description => prof.description.clone().unwrap_or_default(),
        FieldId::EnvFile => prof
            .env_file
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        FieldId::MountPoint => prof.destination.mount_point.display().to_string(),
        FieldId::BackupsDir => prof.destination.backups_dir.clone(),
        FieldId::MinFree => prof.destination.min_free.clone().unwrap_or_default(),
        FieldId::ZstdLevel => prof.engines.zstd_level.to_string(),
        FieldId::ZstdThreads => prof.engines.zstd_threads.map(|t| t.to_string()).unwrap_or_default(),
        FieldId::BorgRepo => prof
            .methods
            .borg
            .as_ref()
            .or(stage)
            .map(|b| b.repo.display().to_string())
            .unwrap_or_default(),
        FieldId::BorgPassphraseFile => prof
            .methods
            .borg
            .as_ref()
            .or(stage)
            .map(|b| b.passphrase_file.display().to_string())
            .unwrap_or_default(),
        FieldId::BorgCompression => match prof.methods.borg.as_ref().or(stage) {
            Some(b) => b.compression.clone(),
            None => profile::default_borg_compression(),
        },
        FieldId::BorgKeepDaily => match prof.methods.borg.as_ref().or(stage) {
            Some(b) => b.keep_daily.to_string(),
            None => profile::default_keep_daily().to_string(),
        },
        FieldId::BorgKeepWeekly => match prof.methods.borg.as_ref().or(stage) {
            Some(b) => b.keep_weekly.to_string(),
            None => profile::default_keep_weekly().to_string(),
        },
        FieldId::BorgKeepMonthly => match prof.methods.borg.as_ref().or(stage) {
            Some(b) => b.keep_monthly.to_string(),
            None => profile::default_keep_monthly().to_string(),
        },
        FieldId::RetentionKeep => prof.retention.keep.map(|k| k.to_string()).unwrap_or_default(),
    }
}

/// Validate + apply typed text to the in-memory profile. The Err string is
/// the user-facing message (the input stays open on refusal). Empty input
/// unsets the optional fields; everything else is strict.
///
/// Borg fields with no live block edit `stage` instead (a half-configured
/// placeholder); the block materialises in the profile once repo and
/// passphrase_file are both non-empty. Returns whether the PROFILE changed
/// (staging-only borg edits do not — the caller skips dirty/touched/plan).
fn field_apply(
    id: FieldId,
    prof: &mut profile::Profile,
    raw: &str,
    stage: &mut Option<profile::BorgMethod>,
) -> Result<bool, String> {
    let t = raw.trim();
    // Borg fields: edit the live block, or stage it while the block is
    // absent. `completes` = the field is one of the two required paths;
    // after a successful stage-edit of one, a fully-populated stage
    // materialises into the profile.
    let borg = matches!(
        id,
        FieldId::BorgRepo
            | FieldId::BorgPassphraseFile
            | FieldId::BorgCompression
            | FieldId::BorgKeepDaily
            | FieldId::BorgKeepWeekly
            | FieldId::BorgKeepMonthly
    );
    let completes = matches!(id, FieldId::BorgRepo | FieldId::BorgPassphraseFile);
    let had_block = prof.methods.borg.is_some();
    match id {
        FieldId::Name => {
            if t.is_empty() {
                return Err("name must not be empty".into());
            }
            prof.name = t.to_string();
        }
        FieldId::Description => {
            prof.description = if t.is_empty() { None } else { Some(t.to_string()) };
        }
        FieldId::EnvFile => {
            prof.env_file = if t.is_empty() { None } else { Some(PathBuf::from(t)) };
        }
        FieldId::MountPoint => {
            if t.is_empty() {
                return Err("mount_point must not be empty".into());
            }
            prof.destination.mount_point = PathBuf::from(t);
        }
        FieldId::BackupsDir => {
            if t.is_empty() {
                return Err("backups_dir must not be empty".into());
            }
            prof.destination.backups_dir = t.to_string();
        }
        FieldId::MinFree => {
            // Stored raw ("50G", "10%", …) — the run checks it, not the editor.
            prof.destination.min_free = if t.is_empty() { None } else { Some(t.to_string()) };
        }
        FieldId::ZstdLevel => {
            let v: u8 = t
                .parse()
                .map_err(|_| format!("zstd_level must be a number 1..=22 (got {t:?})"))?;
            if !(1..=22).contains(&v) {
                return Err(format!("zstd_level must be 1..=22 (got {v})"));
            }
            prof.engines.zstd_level = v;
        }
        FieldId::ZstdThreads => {
            if t.is_empty() {
                prof.engines.zstd_threads = None;
            } else {
                let v: usize = t.parse().map_err(|_| {
                    format!("zstd_threads must be a number ≥1 or empty for auto (got {t:?})")
                })?;
                if v < 1 {
                    return Err(format!("zstd_threads must be ≥1 or empty for auto (got {v})"));
                }
                prof.engines.zstd_threads = Some(v);
            }
        }
        FieldId::BorgRepo | FieldId::BorgPassphraseFile | FieldId::BorgCompression => {
            // All three refuse empty (repo + passphrase_file are required;
            // compression too — the YAML default only applies when the key
            // is absent).
            if t.is_empty() {
                return Err(format!("borg {} must not be empty", field_label(id)));
            }
            if had_block {
                let b = prof.methods.borg.as_mut().unwrap();
                match id {
                    FieldId::BorgRepo => b.repo = PathBuf::from(t),
                    FieldId::BorgPassphraseFile => b.passphrase_file = PathBuf::from(t),
                    FieldId::BorgCompression => b.compression = t.to_string(),
                    _ => unreachable!(),
                }
            } else {
                let b = stage.get_or_insert_with(profile::BorgMethod::placeholder);
                match id {
                    FieldId::BorgRepo => b.repo = PathBuf::from(t),
                    FieldId::BorgPassphraseFile => b.passphrase_file = PathBuf::from(t),
                    FieldId::BorgCompression => b.compression = t.to_string(),
                    _ => unreachable!(),
                }
            }
        }
        FieldId::BorgKeepDaily | FieldId::BorgKeepWeekly | FieldId::BorgKeepMonthly => {
            let v: u32 = t
                .parse()
                .map_err(|_| format!("{} must be a number ≥0 (got {t:?})", field_label(id)))?;
            if had_block {
                let b = prof.methods.borg.as_mut().unwrap();
                match id {
                    FieldId::BorgKeepDaily => b.keep_daily = v,
                    FieldId::BorgKeepWeekly => b.keep_weekly = v,
                    _ => b.keep_monthly = v,
                }
            } else {
                let b = stage.get_or_insert_with(profile::BorgMethod::placeholder);
                match id {
                    FieldId::BorgKeepDaily => b.keep_daily = v,
                    FieldId::BorgKeepWeekly => b.keep_weekly = v,
                    _ => b.keep_monthly = v,
                }
            }
        }
        FieldId::RetentionKeep => {
            if t.is_empty() {
                prof.retention.keep = None;
            } else {
                let v: u32 = t.parse().map_err(|_| {
                    format!("retention.keep must be a number ≥1 or empty to unset (got {t:?})")
                })?;
                if v < 1 {
                    return Err(format!("retention.keep must be ≥1 or empty to unset (got {v})"));
                }
                prof.retention.keep = Some(v);
            }
        }
        _ => {}
    }
    // Materialise a fully-populated stage into the profile.
    if borg && completes && !had_block {
        if let Some(s) = stage.as_ref() {
            if !s.repo.as_os_str().is_empty() && !s.passphrase_file.as_os_str().is_empty() {
                prof.methods.borg = Some(stage.take().unwrap());
            }
        }
    }
    Ok(!borg || prof.methods.borg.is_some())
}

fn field_label(id: FieldId) -> &'static str {
    FIELDS.iter().find(|f| f.id == id).map(|f| f.label).unwrap_or("field")
}

// ---- #18 Inc 4c: structured per-source editing ---------------------------

/// One editable field of a source. The leading fields are kind-specific
/// (see [`src_fields`]); Name/Category/Methods exist for every kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SrcFieldId {
    // tree
    Path,
    Excludes,
    Subvolumes,
    // pg_dump
    Database,
    User,
    Host,
    Port,
    RunAs,
    // podman_save
    Images,
    Commit,
    // gpt
    Device,
    // creds
    Include,
    // shared by every kind
    Name,
    Category,
    Methods,
}

struct SrcFieldDef {
    id: SrcFieldId,
    label: &'static str,
    optional: bool,
    hint: &'static str,
}

/// Every source field def (a `static` so the drill-down can hand out
/// stable references); [`src_def`] looks one up by id.
static SRC_ALL: [SrcFieldDef; 15] = [
    SrcFieldDef { id: SrcFieldId::Path,       label: "path",       optional: false, hint: "absolute path (starts with /) — the tree to back up" },
    SrcFieldDef { id: SrcFieldId::Excludes,   label: "excludes",   optional: true,  hint: "comma-separated patterns — empty clears (applies to tar/borg/squashfs)" },
    SrcFieldDef { id: SrcFieldId::Subvolumes, label: "subvolumes", optional: true,  hint: "checkbox picker — `all` (default) or specific subvolumes (btrfs trees)" },
    SrcFieldDef { id: SrcFieldId::Database,   label: "database",   optional: false, hint: "non-empty — the database to dump" },
    SrcFieldDef { id: SrcFieldId::User,       label: "user",       optional: true,  hint: "DB user (pg_dump -U) — empty unsets" },
    SrcFieldDef { id: SrcFieldId::Host,       label: "host",       optional: true,  hint: "server host (pg_dump -h) — empty = local socket" },
    SrcFieldDef { id: SrcFieldId::Port,       label: "port",       optional: true,  hint: "number 1..=65535 (pg_dump -p) — empty unsets" },
    SrcFieldDef { id: SrcFieldId::RunAs,      label: "run_as",     optional: true,  hint: "OS user to run the tool as — empty unsets" },
    SrcFieldDef { id: SrcFieldId::Images,     label: "images",     optional: true,  hint: "comma-separated image refs — empty clears" },
    SrcFieldDef { id: SrcFieldId::Commit,     label: "commit",     optional: true,  hint: "container:tag committed before the save — empty unsets" },
    SrcFieldDef { id: SrcFieldId::Device,     label: "device",     optional: true,  hint: "whole disk — `nvme0n1` is saved as `/dev/nvme0n1`; empty = auto (disk of /)" },
    SrcFieldDef { id: SrcFieldId::Include,    label: "include",    optional: true,  hint: "comma-separated absolute paths — empty clears (baseline stays)" },
    SrcFieldDef { id: SrcFieldId::Name,       label: "name",       optional: true,  hint: "free label for logs and the manifest — empty unsets" },
    SrcFieldDef { id: SrcFieldId::Category,   label: "category",   optional: false, hint: "dropdown — os, home, extra, boot, or custom…" },
    SrcFieldDef { id: SrcFieldId::Methods,    label: "methods",    optional: true,  hint: "checkbox picker — none checked = kind default" },
];

fn src_def(id: SrcFieldId) -> &'static SrcFieldDef {
    SRC_ALL.iter().find(|f| f.id == id).expect("every SrcFieldId has a def")
}

/// The valid method names for `methods` lists (same set the engines use).
const SRC_METHODS: [&str; 4] = ["btrfs", "borg", "tar", "squashfs"];

/// The editable fields of one source: the kind-specific ones first, then
/// the shared tail (name, category, methods).
fn src_fields(spec: &profile::SourceSpec) -> Vec<&'static SrcFieldDef> {
    let mut ids: Vec<SrcFieldId> = Vec::new();
    match spec {
        profile::SourceSpec::Tree { .. } => {
            ids.extend([SrcFieldId::Path, SrcFieldId::Excludes, SrcFieldId::Subvolumes]);
        }
        profile::SourceSpec::PgDump { .. } => {
            ids.extend([
                SrcFieldId::Database,
                SrcFieldId::User,
                SrcFieldId::Host,
                SrcFieldId::Port,
                SrcFieldId::RunAs,
            ]);
        }
        profile::SourceSpec::PodmanSave { .. } => {
            ids.extend([SrcFieldId::Images, SrcFieldId::Commit, SrcFieldId::RunAs]);
        }
        profile::SourceSpec::Gpt { .. } => ids.push(SrcFieldId::Device),
        profile::SourceSpec::Creds { .. } => ids.push(SrcFieldId::Include),
        profile::SourceSpec::SystemdState { .. } | profile::SourceSpec::Efi { .. } => {}
    }
    ids.extend([SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]);
    ids.iter().map(|id| src_def(*id)).collect()
}

/// `kind:` name of a source (for labels and the drill-down title).
fn source_kind(spec: &profile::SourceSpec) -> &'static str {
    match spec {
        profile::SourceSpec::Tree { .. } => "tree",
        profile::SourceSpec::PgDump { .. } => "pg_dump",
        profile::SourceSpec::PodmanSave { .. } => "podman_save",
        profile::SourceSpec::SystemdState { .. } => "systemd_state",
        profile::SourceSpec::Gpt { .. } => "gpt",
        profile::SourceSpec::Efi { .. } => "efi",
        profile::SourceSpec::Creds { .. } => "creds",
    }
}

/// Ellipsize to at most `max` chars (the last one being `…`).
fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// One-line identity for the sources section: `[kind] ident · category
/// (name)` — `ident` is the thing that makes this source recognisable
/// (path, database, images, …), ellipsized to 48 chars.
fn source_label(spec: &profile::SourceSpec) -> String {
    let ident = match spec {
        profile::SourceSpec::Tree { path, .. } => path.display().to_string(),
        profile::SourceSpec::PgDump { database, .. } => database.clone(),
        profile::SourceSpec::PodmanSave { images, commit, .. } => {
            let mut parts: Vec<String> = Vec::new();
            if !images.is_empty() {
                parts.push(images.join(", "));
            }
            if let Some(c) = commit {
                parts.push(format!("{}:{}", c.container, c.tag));
            }
            if parts.is_empty() {
                "—".to_string()
            } else {
                parts.join(" + ")
            }
        }
        profile::SourceSpec::SystemdState { .. } | profile::SourceSpec::Efi { .. } => "—".to_string(),
        profile::SourceSpec::Gpt { device, .. } => device
            .as_ref()
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "(auto disk)".to_string()),
        profile::SourceSpec::Creds { include, .. } => {
            if include.is_empty() {
                "baseline".to_string()
            } else {
                format!("{} extra", include.len())
            }
        }
    };
    let ident = ellipsize(&ident, 48);
    let mut out = format!("[{}] {ident}", source_kind(spec));
    let cat = spec.category();
    if !cat.is_empty() {
        out.push_str(&format!(" · {cat}"));
    }
    if let Some(n) = spec.name() {
        out.push_str(&format!(" ({n})"));
    }
    out
}

/// The current value of a source field as editable text (empty = unset).
fn src_field_value(id: SrcFieldId, spec: &profile::SourceSpec) -> String {
    match id {
        SrcFieldId::Path => match spec {
            profile::SourceSpec::Tree { path, .. } => path.display().to_string(),
            _ => String::new(),
        },
        SrcFieldId::Excludes => match spec {
            profile::SourceSpec::Tree { excludes, .. } => excludes.join(", "),
            _ => String::new(),
        },
        SrcFieldId::Subvolumes => match spec {
            profile::SourceSpec::Tree { subvolumes, .. } => match subvolumes {
                profile::SubvolumeSelection::All => "all".to_string(),
                profile::SubvolumeSelection::List(v) => v.join(", "),
            },
            _ => String::new(),
        },
        SrcFieldId::Database => match spec {
            profile::SourceSpec::PgDump { database, .. } => database.clone(),
            _ => String::new(),
        },
        SrcFieldId::User => match spec {
            profile::SourceSpec::PgDump { user, .. } => user.clone().unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Host => match spec {
            profile::SourceSpec::PgDump { host, .. } => host.clone().unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Port => match spec {
            profile::SourceSpec::PgDump { port, .. } => port.map(|p| p.to_string()).unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::RunAs => match spec {
            profile::SourceSpec::PgDump { run_as, .. } => run_as.clone().unwrap_or_default(),
            profile::SourceSpec::PodmanSave { run_as, .. } => run_as.clone().unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Images => match spec {
            profile::SourceSpec::PodmanSave { images, .. } => images.join(", "),
            _ => String::new(),
        },
        SrcFieldId::Commit => match spec {
            profile::SourceSpec::PodmanSave { commit, .. } => commit
                .as_ref()
                .map(|c| format!("{}:{}", c.container, c.tag))
                .unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Device => match spec {
            profile::SourceSpec::Gpt { device, .. } => device
                .as_ref()
                .map(|d| d.display().to_string())
                .unwrap_or_default(),
            _ => String::new(),
        },
        SrcFieldId::Include => match spec {
            profile::SourceSpec::Creds { include, .. } => include
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            _ => String::new(),
        },
        SrcFieldId::Name => spec.name().unwrap_or_default(),
        SrcFieldId::Category => spec.category(),
        SrcFieldId::Methods => methods_of(spec).map(|m| m.join(", ")).unwrap_or_default(),
    }
}

/// The `methods` list of any kind (None = the kind default applies).
fn methods_of(spec: &profile::SourceSpec) -> Option<&Vec<String>> {
    match spec {
        profile::SourceSpec::Tree { methods, .. } => methods.as_ref(),
        profile::SourceSpec::PgDump { methods, .. } => methods.as_ref(),
        profile::SourceSpec::PodmanSave { methods, .. } => methods.as_ref(),
        profile::SourceSpec::SystemdState { methods, .. } => methods.as_ref(),
        profile::SourceSpec::Gpt { methods, .. } => methods.as_ref(),
        profile::SourceSpec::Efi { methods, .. } => methods.as_ref(),
        profile::SourceSpec::Creds { methods, .. } => methods.as_ref(),
    }
}

fn set_name(spec: &mut profile::SourceSpec, v: Option<String>) {
    match spec {
        profile::SourceSpec::Tree { name, .. } => *name = v,
        profile::SourceSpec::PgDump { name, .. } => *name = v,
        profile::SourceSpec::PodmanSave { name, .. } => *name = v,
        profile::SourceSpec::SystemdState { name, .. } => *name = v,
        profile::SourceSpec::Gpt { name, .. } => *name = v,
        profile::SourceSpec::Efi { name, .. } => *name = v,
        profile::SourceSpec::Creds { name, .. } => *name = v,
    }
}

fn set_category(spec: &mut profile::SourceSpec, v: String) {
    match spec {
        profile::SourceSpec::Tree { category, .. } => *category = v,
        profile::SourceSpec::PgDump { category, .. } => *category = v,
        profile::SourceSpec::PodmanSave { category, .. } => *category = v,
        profile::SourceSpec::SystemdState { category, .. } => *category = v,
        profile::SourceSpec::Gpt { category, .. } => *category = v,
        profile::SourceSpec::Efi { category, .. } => *category = v,
        profile::SourceSpec::Creds { category, .. } => *category = v,
    }
}

fn set_methods(spec: &mut profile::SourceSpec, v: Option<Vec<String>>) {
    match spec {
        profile::SourceSpec::Tree { methods, .. } => *methods = v,
        profile::SourceSpec::PgDump { methods, .. } => *methods = v,
        profile::SourceSpec::PodmanSave { methods, .. } => *methods = v,
        profile::SourceSpec::SystemdState { methods, .. } => *methods = v,
        profile::SourceSpec::Gpt { methods, .. } => *methods = v,
        profile::SourceSpec::Efi { methods, .. } => *methods = v,
        profile::SourceSpec::Creds { methods, .. } => *methods = v,
    }
}

/// Comma-split a list field: trim every entry, reject empty ones (a stray
/// comma is a typo, not a silent drop). Empty input = empty list.
fn parse_items(raw: &str) -> Result<Vec<String>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for part in t.split(',') {
        let p = part.trim();
        if p.is_empty() {
            return Err("list entries must not be empty (stray comma?)".into());
        }
        out.push(p.to_string());
    }
    Ok(out)
}

/// Same as [`parse_items`] but every entry must be a known method name;
/// empty input = None (the kind default applies). `allow_plain` is false
/// for trees — `plain` only makes sense for kind sources (plan.rs refuses
/// it on trees too).
fn parse_method_list(raw: &str, allow_plain: bool) -> Result<Option<Vec<String>>, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(None);
    }
    let items = parse_items(t)?;
    let mut valid = SRC_METHODS.to_vec();
    if allow_plain {
        valid.push("plain");
    }
    for it in &items {
        if it == "plain" && !allow_plain {
            return Err(
                "method `plain` only makes sense for kind sources (gpt/efi/creds/…) — a tree's backup must be packaged (btrfs, borg, tar, squashfs)"
                    .into(),
            );
        }
        if !valid.contains(&it.as_str()) {
            return Err(format!("unknown method {it:?} — valid: {}", valid.join(", ")));
        }
    }
    Ok(Some(items))
}

/// Validate + apply typed text to one source field. Err = user-facing
/// message (the input stays open on refusal). Empty input unsets the
/// optional fields; everything else is strict.
fn src_field_apply(id: SrcFieldId, spec: &mut profile::SourceSpec, raw: &str) -> Result<(), String> {
    let t = raw.trim();
    match id {
        SrcFieldId::Path => {
            if t.is_empty() {
                return Err("path must not be empty".into());
            }
            if !t.starts_with('/') {
                return Err(format!("path must be absolute — start with / (got {t:?})"));
            }
            if let profile::SourceSpec::Tree { path, .. } = spec {
                *path = PathBuf::from(t);
            }
        }
        SrcFieldId::Excludes => {
            let items = parse_items(t)?;
            if let profile::SourceSpec::Tree { excludes, .. } = spec {
                *excludes = items;
            }
        }
        SrcFieldId::Subvolumes => {
            let sel = if t.is_empty() || t == "all" {
                profile::SubvolumeSelection::All
            } else {
                profile::SubvolumeSelection::List(parse_items(t)?)
            };
            if let profile::SourceSpec::Tree { subvolumes, .. } = spec {
                *subvolumes = sel;
            }
        }
        SrcFieldId::Database => {
            if t.is_empty() {
                return Err("database must not be empty".into());
            }
            if let profile::SourceSpec::PgDump { database, .. } = spec {
                *database = t.to_string();
            }
        }
        SrcFieldId::User => {
            if let profile::SourceSpec::PgDump { user, .. } = spec {
                *user = if t.is_empty() { None } else { Some(t.to_string()) };
            }
        }
        SrcFieldId::Host => {
            if let profile::SourceSpec::PgDump { host, .. } = spec {
                *host = if t.is_empty() { None } else { Some(t.to_string()) };
            }
        }
        SrcFieldId::Port => {
            if let profile::SourceSpec::PgDump { port, .. } = spec {
                if t.is_empty() {
                    *port = None;
                } else {
                    let v: u16 = t.parse().map_err(|_| {
                        format!("port must be a number 1..=65535 or empty to unset (got {t:?})")
                    })?;
                    if v == 0 {
                        return Err(format!("port must be 1..=65535 or empty to unset (got {v})"));
                    }
                    *port = Some(v);
                }
            }
        }
        SrcFieldId::RunAs => match spec {
            profile::SourceSpec::PgDump { run_as, .. } => {
                *run_as = if t.is_empty() { None } else { Some(t.to_string()) };
            }
            profile::SourceSpec::PodmanSave { run_as, .. } => {
                *run_as = if t.is_empty() { None } else { Some(t.to_string()) };
            }
            _ => {}
        },
        SrcFieldId::Images => {
            let items = parse_items(t)?;
            if let profile::SourceSpec::PodmanSave { images, .. } = spec {
                *images = items;
            }
        }
        SrcFieldId::Commit => {
            if let profile::SourceSpec::PodmanSave { commit, .. } = spec {
                if t.is_empty() {
                    *commit = None;
                } else {
                    let (c, tag) = t
                        .split_once(':')
                        .ok_or_else(|| format!("commit must be container:tag (got {t:?})"))?;
                    let (c, tag) = (c.trim(), tag.trim());
                    if c.is_empty() || tag.is_empty() {
                        return Err(format!(
                            "commit must be container:tag with both sides non-empty (got {t:?})"
                        ));
                    }
                    *commit = Some(profile::PodmanCommit {
                        container: c.to_string(),
                        tag: tag.to_string(),
                    });
                }
            }
        }
        SrcFieldId::Device => {
            if let profile::SourceSpec::Gpt { device, .. } = spec {
                // The YAML form must be absolute — a bare disk name is
                // saved as /dev/<name> so a reload still parses.
                *device = if t.is_empty() {
                    None
                } else if t.starts_with('/') {
                    Some(PathBuf::from(t))
                } else {
                    Some(PathBuf::from(format!("/dev/{t}")))
                };
            }
        }
        SrcFieldId::Include => {
            let items = parse_items(t)?;
            for it in &items {
                if !it.starts_with('/') {
                    return Err(format!("include entries must be absolute paths (got {it:?})"));
                }
            }
            if let profile::SourceSpec::Creds { include, .. } = spec {
                *include = items.into_iter().map(PathBuf::from).collect();
            }
        }
        SrcFieldId::Name => set_name(spec, if t.is_empty() { None } else { Some(t.to_string()) }),
        SrcFieldId::Category => {
            if t.is_empty() {
                return Err("category must not be empty".into());
            }
            set_category(spec, t.to_string());
        }
        SrcFieldId::Methods => {
            // `plain` is a kind-source method; trees must be packaged.
            let allow_plain = !matches!(spec, profile::SourceSpec::Tree { .. });
            set_methods(spec, parse_method_list(t, allow_plain)?)
        }
    }
    Ok(())
}

// ---- #18 Inc 4d: list-mode pickers (methods / subvolumes / category) -----

/// Known category values for the dropdown (the day-dir subdirs keel uses;
/// anything else is a custom entry).
const KNOWN_CATEGORIES: [&str; 4] = ["os", "home", "extra", "boot"];

/// What "nothing checked" means for this kind's `methods` — mirrors the
/// `parse_methods` defaults in plan.rs (btrfs trees default to btrfs).
fn methods_default_hint(spec: &profile::SourceSpec) -> &'static str {
    match spec {
        profile::SourceSpec::Tree { .. } => {
            "none checked = kind default (tar; btrfs on btrfs filesystems)"
        }
        profile::SourceSpec::PgDump { .. }
        | profile::SourceSpec::PodmanSave { .. }
        | profile::SourceSpec::SystemdState { .. } => "none checked = kind default (tar)",
        _ => "none checked = kind default (plain)",
    }
}

/// True when a stored method name (possibly an alias like `btrfs-send` /
/// `tar-zstd` / `squash`) refers to the canonical picker name.
fn method_is(canonical: &str, stored: &str) -> bool {
    canonical == stored
        || (canonical == "btrfs" && stored == "btrfs-send")
        || (canonical == "tar" && stored == "tar-zstd")
        || (canonical == "squashfs" && stored == "squash")
}

/// Checkbox options for `methods`. Trees never offer `plain` (plan.rs
/// refuses it); `btrfs` only for trees actually on a btrfs filesystem (it
/// fails at run time elsewhere). Kind sources get `plain` + the three file
/// packagers — btrfs send/receive needs a subvolume, so it is not offered
/// for them.
fn method_options(spec: &profile::SourceSpec, fs_btrfs: bool) -> Vec<ListOption> {
    let mut names: Vec<&str> = Vec::new();
    match spec {
        profile::SourceSpec::Tree { .. } => {
            if fs_btrfs {
                names.push("btrfs");
            }
            names.extend(["borg", "tar", "squashfs"]);
        }
        _ => names.extend(["plain", "borg", "tar", "squashfs"]),
    }
    let current: Vec<String> = methods_of(spec).cloned().unwrap_or_default();
    names
        .into_iter()
        .map(|n| ListOption {
            label: n.to_string(),
            value: n.to_string(),
            checked: current.iter().any(|c| method_is(n, c)),
        })
        .collect()
}

/// Checkbox options for a tree's `subvolumes`: `all` first, then every
/// nested subvolume found on the filesystem, plus any name already stored
/// that discovery did not return (a configured subvolume is never silently
/// dropped). `discovered` = relativized names.
fn subvolume_options(spec: &profile::SourceSpec, discovered: &[String]) -> Vec<ListOption> {
    let (sel_all, stored): (bool, Vec<String>) = match spec {
        profile::SourceSpec::Tree { subvolumes, .. } => match subvolumes {
            profile::SubvolumeSelection::All => (true, Vec::new()),
            profile::SubvolumeSelection::List(v) => (false, v.clone()),
        },
        _ => (false, Vec::new()),
    };
    let mut names: Vec<String> = Vec::new();
    for d in discovered {
        if !names.contains(d) {
            names.push(d.clone());
        }
    }
    for s in &stored {
        if !names.contains(s) {
            names.push(s.clone()); // stored but not discovered — keep it
        }
    }
    names.sort();
    let mut opts = vec![ListOption {
        label: "all".to_string(),
        value: "all".to_string(),
        checked: sel_all,
    }];
    opts.extend(names.into_iter().map(|n| {
        let checked = stored.contains(&n);
        ListOption {
            label: n.clone(),
            value: n,
            checked,
        }
    }));
    opts
}

/// Dropdown options for `category`: the known day-dir subdirs, the current
/// value prepended when it is not one of them (a custom value stays
/// visible and selectable), and a `custom…` row that falls back to the
/// text box.
fn category_options(spec: &profile::SourceSpec) -> Vec<ListOption> {
    let cur = spec.category();
    let mut opts: Vec<ListOption> = Vec::new();
    if !cur.is_empty() && !KNOWN_CATEGORIES.contains(&cur.as_str()) {
        opts.push(ListOption {
            label: cur.clone(),
            value: cur.clone(),
            checked: true,
        });
    }
    for k in KNOWN_CATEGORIES {
        opts.push(ListOption {
            label: k.to_string(),
            value: k.to_string(),
            checked: !cur.is_empty() && cur == k,
        });
    }
    opts.push(ListOption {
        label: "custom…".to_string(),
        value: String::new(), // sentinel: empty = "open the text box"
        checked: false,
    });
    opts
}

/// The text form a checkbox-list apply writes: `all` wins over the
/// individual names; an empty methods set = the kind default (empty
/// string); an empty subvolume selection refuses.
fn list_apply_raw(field: SrcFieldId, checked: &[String]) -> Result<String, String> {
    match field {
        SrcFieldId::Subvolumes => {
            if checked.iter().any(|c| c == "all") {
                Ok("all".to_string())
            } else if checked.is_empty() {
                Err("check `all` or at least one subvolume".into())
            } else {
                Ok(checked.join(", "))
            }
        }
        _ => Ok(checked.join(", ")),
    }
}

/// Space in a checkbox list: toggle the row. The subvolume picker treats
/// `all` as mutually exclusive with the individual names (checking one
/// clears the others).
fn list_toggle(le: &mut ListEdit, i: usize) {
    let Some(o) = le.options.get_mut(i) else { return };
    let is_all = o.value == "all" && le.field == SrcFieldId::Subvolumes;
    let turning_on = !o.checked;
    o.checked = turning_on;
    if !turning_on {
        return;
    }
    for other in le.options.iter_mut() {
        let other_is_all = other.value == "all" && le.field == SrcFieldId::Subvolumes;
        if is_all && other_is_all {
            continue;
        }
        if (is_all && !other_is_all) || (other_is_all && !is_all) {
            other.checked = false;
        }
    }
}

/// Open the list-mode picker for a source field. Builder refusals (the
/// subvolume picker on a non-btrfs tree) become a `st.msg`; the picker
/// only opens when it has sensible options.
fn open_list_picker(st: &mut State, idx: usize, id: SrcFieldId) {
    let Some((_, prof)) = &st.profile else {
        st.msg = "no profile loaded".into();
        return;
    };
    let Some(spec) = prof.sources.get(idx) else {
        st.msg = "source vanished — back to the field list".into();
        back_from_source(st);
        return;
    };
    let le = match id {
        SrcFieldId::Methods => {
            let fs_btrfs = match spec {
                profile::SourceSpec::Tree { path, .. } => {
                    crate::detect::fs_type(path).as_deref() == Some("btrfs")
                }
                _ => false,
            };
            ListEdit {
                field: id,
                multi: true,
                options: method_options(spec, fs_btrfs),
                sel: 0,
                hint: methods_default_hint(spec).to_string(),
            }
        }
        SrcFieldId::Subvolumes => {
            // Subvolumes only exist on btrfs trees — say so instead of
            // showing an empty picker. Discovery is a `find` over the tree,
            // the same one plan-build/suggest run.
            let empty_path = std::path::PathBuf::new();
            let (path, fs) = match spec {
                profile::SourceSpec::Tree { path, .. } => (path, crate::detect::fs_type(path)),
                _ => (&empty_path, None),
            };
            if fs.as_deref() != Some("btrfs") {
                st.msg = format!(
                    "subvolumes only apply to btrfs trees — {} is on '{}'",
                    path.display(),
                    fs.as_deref().unwrap_or("?")
                );
                return;
            }
            let root = path.display().to_string();
            let mut discovered: Vec<String> = crate::detect::find_nested_subvolumes(&[&root])
                .iter()
                .filter_map(|abs| crate::subvol::relativize(&root, abs))
                .collect();
            discovered.sort();
            ListEdit {
                field: id,
                multi: true,
                options: subvolume_options(spec, &discovered),
                sel: 0,
                hint: "`all` = every subvolume (default); check names to narrow".to_string(),
            }
        }
        SrcFieldId::Category => {
            let options = category_options(spec);
            let sel = options.iter().position(|o| o.checked).unwrap_or(0);
            ListEdit {
                field: id,
                multi: false,
                options,
                sel,
                hint: "day-dir subdirectory — `custom…` opens a text box".to_string(),
            }
        }
        _ => return,
    };
    if let Some(fe) = st.field_editor.as_mut() {
        fe.list_edit = Some(le);
    }
}

/// Post-apply bookkeeping shared by both source editors: rebuild the plan,
/// mark `sources` touched + dirty, report, close the input — the drill-down
/// list stays open (same contract as [`apply_field_edit`]).
fn commit_src_edit(st: &mut State, label: &str, shown: &str) {
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded".into();
        st.field_editor = None;
        return;
    };
    let rebuilt = plan::build_plan(pp, prof);
    match rebuilt {
        Ok(p) => {
            st.plan = Some(p);
            st.plan_err = None;
        }
        Err(e) => st.plan_err = Some(format!("{e:#}")),
    }
    st.profile_dirty = true;
    st.touched.insert("sources");
    st.msg = format!("source {label} = {shown} — [s] saves it, [r] reloads discards");
    if let Some(fe) = st.field_editor.as_mut() {
        fe.src_editing = None;
        fe.list_edit = None;
        fe.chars.clear();
        fe.cursor = 0;
    }
}

/// Shared tail of the text + list editors: apply `raw` to the field, then
/// [`commit_src_edit`]. Refusals keep the input open with its state intact.
fn finish_src_field_apply(
    st: &mut State,
    idx: usize,
    field: SrcFieldId,
    raw: &str,
    label: &str,
    shown: &str,
) {
    {
        let Some((_, prof)) = st.profile.as_mut() else {
            st.msg = "no profile loaded".into();
            st.field_editor = None;
            return;
        };
        let Some(spec) = prof.sources.get_mut(idx) else {
            st.msg = "source vanished — back to the field list".into();
            st.field_editor = None;
            return;
        };
        if let Err(e) = src_field_apply(field, spec, raw) {
            st.msg = e;
            return;
        }
    }
    commit_src_edit(st, label, shown);
    // borg selected but no `methods.borg` block yet → point at the config
    // fields (selecting borg reveals them — Kyo, 2026-12-14).
    if field == SrcFieldId::Methods {
        let needs_cfg = st.profile.as_ref().and_then(|(_, p)| {
            if p.methods.borg.is_some() {
                return None;
            }
            let spec = p.sources.get(idx)?;
            let uses = methods_of(spec)
                .map(|m| m.iter().any(|m| m == "borg"))
                .unwrap_or(false);
            if uses {
                Some(
                    " — borg needs methods.borg: set repo + passphrase_file in the editor \
                     (the fields just appeared under methods.borg)"
                        .to_string(),
                )
            } else {
                None
            }
        });
        if let Some(h) = needs_cfg {
            st.msg.push_str(&h);
        }
    }
}

/// Enter in the list-mode picker (Inc 4d): apply the checked set (multi)
/// or the highlighted row (single). Errors keep the picker open.
fn apply_src_list_edit(st: &mut State) {
    // Owned snapshot first (the plan-borrow pattern): which source, which
    // field, the options + cursor — then the profile can be borrowed.
    let Some((idx, field, opts, sel, multi)) = st.field_editor.as_ref().and_then(|fe| {
        let idx = fe.drill?;
        let le = fe.list_edit.as_ref()?;
        Some((idx, le.field, le.options.clone(), le.sel, le.multi))
    }) else {
        return;
    };
    let Some(prof) = st.profile.as_ref().map(|(_, p)| p) else {
        st.msg = "no profile loaded".into();
        st.field_editor = None;
        return;
    };
    let Some(spec) = prof.sources.get(idx) else {
        st.msg = "source vanished — back to the field list".into();
        st.field_editor = None;
        return;
    };
    let label = src_def(field).label.to_string();

    if !multi {
        // ---- dropdown (category): apply the highlighted row -------------
        let Some(chosen) = opts.get(sel.min(opts.len().saturating_sub(1))) else {
            return;
        };
        if chosen.value.is_empty() {
            // `custom…` → fall back to the text box, prefilled with the
            // current value.
            let cur = spec.category();
            if let Some(fe) = st.field_editor.as_mut() {
                fe.list_edit = None;
                fe.src_editing = Some(field);
                fe.chars = cur.chars().collect();
                fe.cursor = fe.chars.len();
            }
            st.msg = "type a custom category — Enter applies".into();
            return;
        }
        let raw = chosen.value.clone();
        finish_src_field_apply(st, idx, field, &raw, &label, &raw);
        return;
    }

    // ---- checkbox list ---------------------------------------------------
    let checked: Vec<String> = opts
        .iter()
        .filter(|o| o.checked)
        .map(|o| o.value.clone())
        .collect();
    let raw = match list_apply_raw(field, &checked) {
        Ok(r) => r,
        Err(e) => {
            st.msg = e;
            return;
        }
    };
    let shown = if raw.trim().is_empty() {
        "(kind default)".to_string()
    } else {
        raw.clone()
    };
    finish_src_field_apply(st, idx, field, &raw, &label, &shown);
}

/// Drill into a source (Enter on a sources row): the list switches to that
/// source's fields. Bounds-checked — a stale index is refused.
fn drill_into_source(st: &mut State, idx: usize) {
    let Some((_, prof)) = &st.profile else {
        st.msg = "no profile loaded".into();
        st.field_editor = None;
        return;
    };
    if idx >= prof.sources.len() {
        st.msg = "no such source — back to the field list".into();
        return;
    }
    if let Some(fe) = st.field_editor.as_mut() {
        fe.drill = Some(idx);
        fe.sel = 0;
        fe.scroll = 0;
    }
}

/// Esc in the drill-down list: back to the main list, re-selecting the
/// source row we came from.
fn back_from_source(st: &mut State) {
    let Some(fe) = st.field_editor.as_mut() else { return };
    let Some(idx) = fe.drill.take() else { return };
    let base = st
        .profile
        .as_ref()
        .map(|(_, p)| visible_fields(p).len())
        .unwrap_or(0);
    fe.sel = base + idx;
    fe.scroll = fe.sel.saturating_sub(9);
}

/// Enter in the drill-down list: start editing the selected source field,
/// prefilled at the cursor. A stale source index bails back to the list.
fn begin_src_edit(st: &mut State) {
    let (idx, sel) = match st.field_editor.as_ref() {
        Some(fe) => match fe.drill {
            Some(idx) => (idx, fe.sel),
            None => return,
        },
        None => return,
    };
    let prefill: Option<(SrcFieldId, String)> = st.profile.as_ref().and_then(|(_, p)| {
        let spec = p.sources.get(idx)?;
        let fields = src_fields(spec);
        let f = fields.get(sel.min(fields.len().saturating_sub(1)))?;
        Some((f.id, src_field_value(f.id, spec)))
    });
    match prefill {
        Some((id, val)) => {
            // List-mode fields (Inc 4d) open the picker instead of the text
            // box; everything else edits as text.
            if matches!(id, SrcFieldId::Methods | SrcFieldId::Subvolumes | SrcFieldId::Category)
            {
                open_list_picker(st, idx, id);
            } else if let Some(fe) = st.field_editor.as_mut() {
                fe.src_editing = Some(id);
                fe.chars = val.chars().collect();
                fe.cursor = fe.chars.len();
            }
        }
        None => {
            st.msg = "source vanished — back to the field list".into();
            back_from_source(st);
        }
    }
}

/// Enter in source-field edit mode: validate + apply, then rebuild the
/// plan, mark `sources` touched + dirty, close the input — the drill-down
/// list stays open (same contract as [`apply_field_edit`]).
fn apply_src_field_edit(st: &mut State) {
    // Owned snapshot first (the plan-borrow pattern): which source, which
    // field, typed text — then the profile can be mutably borrowed.
    let Some((idx, id, raw)) = st.field_editor.as_ref().and_then(|fe| {
        let idx = fe.drill?;
        let id = fe.src_editing?;
        let raw: String = fe.chars.iter().collect();
        Some((idx, id, raw))
    }) else {
        return;
    };
    let label = st
        .profile
        .as_ref()
        .and_then(|(_, prof)| {
            prof.sources
                .get(idx)
                .and_then(|spec| src_fields(spec).iter().find(|f| f.id == id).map(|f| f.label))
        })
        .unwrap_or("?")
        .to_string();
    let shown = if raw.trim().is_empty() { "(unset)".to_string() } else { raw.trim().to_string() };
    finish_src_field_apply(st, idx, id, &raw, &label, &shown);
}

/// Open the settings field editor (`e`). Refuses without a loaded profile.
fn open_field_editor(st: &mut State) {
    if st.profile.is_none() {
        st.msg = "no profile loaded — nothing to edit (o seeds, n creates)".into();
        return;
    }
    st.field_editor = Some(FieldEditor {
        sel: 0,
        scroll: 0,
        editing: None,
        drill: None,
        src_editing: None,
        list_edit: None,
        borg_stage: None,
        chars: Vec::new(),
        cursor: 0,
    });
}

/// Enter in edit mode: validate + apply the typed value. On success: rebuild
/// the plan (mount_point/backups_dir feed it), mark the field's node touched
/// + dirty, close the input — the list stays open. On error: the message
/// says why, the input stays open with the buffer intact.
fn apply_field_edit(st: &mut State) {
    // Owned snapshot first (the plan-borrow pattern): id, typed text, and
    // the field's node/label — then the profile can be mutably borrowed.
    let Some((id, raw, node, label)) = st.field_editor.as_ref().and_then(|fe| {
        let id = fe.editing?;
        let raw: String = fe.chars.iter().collect();
        let f = FIELDS.iter().find(|f| f.id == id)?;
        Some((id, raw, f.node, f.label))
    }) else {
        return;
    };
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded".into();
        st.field_editor = None;
        return;
    };
    // Split borrow: the profile and the editor's borg stage are disjoint
    // fields of `st`.
    let stage = st
        .field_editor
        .as_mut()
        .map(|fe| &mut fe.borg_stage)
        .expect("field editor open during apply");
    let changed = match field_apply(id, prof, &raw, stage) {
        Ok(c) => c,
        Err(e) => {
            st.msg = e;
            return;
        }
    };
    if !changed {
        // Borg staging-only edit: the profile is untouched (repo or
        // passphrase_file still missing), so no dirty/touched/plan work —
        // just close the input and say what happens next.
        st.msg = format!(
            "{label} staged — the borg block materialises once repo + passphrase_file are both set"
        );
        if let Some(fe) = st.field_editor.as_mut() {
            fe.editing = None;
            fe.chars.clear();
            fe.cursor = 0;
        }
        return;
    }
    let rebuilt = plan::build_plan(pp, prof);
    match rebuilt {
        Ok(p) => {
            st.plan = Some(p);
            st.plan_err = None;
        }
        Err(e) => st.plan_err = Some(format!("{e:#}")),
    }
    st.profile_dirty = true;
    st.touched.insert(node);
    if id == FieldId::Name {
        // An explicitly typed name outranks the file-name sync (Kyo,
        // 2026-12-14).
        st.name_set_in_editor = true;
    }
    let shown = if raw.trim().is_empty() { "(unset)".to_string() } else { raw.trim().to_string() };
    st.msg = format!("{label} = {shown} — [s] saves it, [r] reloads discards");
    if let Some(fe) = st.field_editor.as_mut() {
        fe.editing = None;
        fe.chars.clear();
        fe.cursor = 0;
    }
}

/// Status-message tone (#7b): the message inherits the run outcome —
/// red after a failed run, green after a clean one, plain bold otherwise
/// (e.g. while running, or for profile-edit messages).
fn msg_style(running: bool, run_done: Option<bool>) -> Style {
    let fg = match (running, run_done) {
        (false, Some(false)) => Color::Red,
        (false, Some(true)) => Color::Green,
        _ => Color::Reset,
    };
    Style::default().fg(fg).add_modifier(Modifier::BOLD)
}

fn render(f: &mut Frame, st: &State) {
    let tabs = Tabs::new(TABS).select(st.tab).style(
        Style::default()
            .fg(Color::DarkGray)
            .bg(Color::Reset),
    );
    // Status messages (picker stamp, save results, errors) get their own
    // line on EVERY tab — they used to render only inside the log panel,
    // so stamping the destination from the plan/profile tab showed nothing
    // (Kyo, 2026-12-13: "I thought it would show the mount point").
    let msg_h = u16::from(!st.msg.is_empty());
    // Two-tier progress bars (keel #9): one line per streaming source plus
    // the run-total line at the bottom — visible on EVERY tab while a run is
    // going (or while bars linger), zero height otherwise so the tabs keep
    // the full screen at rest. Bounded at 12 lines: more active sources than
    // that is pathological, and the tab content must not collapse.
    let bars_h = if st.running || !st.bars.is_empty() {
        (st.bars.len().saturating_add(1)).min(12) as u16
    } else {
        0
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(bars_h),
            Constraint::Length(msg_h),
            Constraint::Length(1),
        ])
        .split(f.area());

    f.render_widget(tabs, chunks[0]);

    match st.tab {
        0 => render_caps(f, st, chunks[1]),
        1 => render_plan(f, st, chunks[1]),
        2 => render_profile(f, st, chunks[1]),
        _ => render_log(f, st, chunks[1]),
    }

    if bars_h > 0 {
        render_bars(f, st, chunks[2]);
    }

    if msg_h > 0 {
        let w = chunks[3].width.saturating_sub(3) as usize;
        let text: String = st.msg.chars().take(w).collect();
        f.render_widget(
            Paragraph::new(Line::styled(
                format!("   {text}"),
                msg_style(st.running, st.run_done),
            )),
            chunks[3],
        );
    }

    if st.picker.is_some() {
        render_picker(f, st, chunks[1]);
    }

    if st.switcher.is_some() {
        render_switcher(f, st, chunks[1]);
    }

    if st.name_prompt.is_some() {
        render_name_prompt(f, st, chunks[1]);
    }
    if st.field_editor.is_some() {
        render_field_editor(f, st, chunks[1]);
    }

    let profile_s = match &st.profile {
        Some((pp, p)) => format!("{} ({})", p.name, pp.display()),
        None => "— no profile —".to_string(),
    };
    let run_s = if st.running {
        " RUNNING… "
    } else if let Some(d) = st.run_done {
        if d { " DONE " } else { " FAILED " }
    } else {
        ""
    };
    let dirty = if st.profile_dirty { " · UNSAVED " } else { "" };
    let status = format!(
        " keel {}  ·  profile: {profile_s}{run_s}{dirty}  ·  keys: 1-4 tabs · o seed · n new · d destination · p profiles · e settings · s save · i info · r reload · q quit ",
        env!("CARGO_PKG_VERSION")
    );
    let status_line = Paragraph::new(Line::from(vec![Span::styled(
        status,
        Style::default().fg(Color::White).bg(Color::Black).add_modifier(Modifier::BOLD),
    )]))
    .style(Style::default().bg(Color::DarkGray).fg(Color::White));
    // LAST row: the bars + status-message lines above are possibly
    // zero-height.
    f.render_widget(status_line, chunks[4]);
}

/// Two-tier progress bars (keel #9): per-source bars (byte-weighted by the
/// preflight estimate) + the run-total bar as the LAST line. Rendered on
/// every tab from the shared `State`, so switching tabs mid-run never hides
/// progress.
fn render_bars(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    if area.height == 0 {
        return;
    }
    let w = area.width as usize;
    // Label column fixed, bytes+ETA right-ish; the bar itself flexes.
    let bar_w = w.saturating_sub(64).clamp(8, 48);
    let mut lines: Vec<Line> = Vec::new();

    for (idx, (raw, written)) in &st.bars {
        let name = st
            .plan
            .as_ref()
            .and_then(|p| p.items.iter().find(|it| it.idx == *idx).map(|it| it.name.as_str()))
            .unwrap_or("?");
        let total = st.totals.get(idx).copied();
        // Indeterminate when there is no finite total (borg/plain) or the
        // engine produces no live byte signal (squashfs without stdbuf) —
        // an honest ▒ bar beats a dead 0% one.
        let live_pct = if st.live.contains(idx) {
            progress::pct(*raw, total.unwrap_or(0))
        } else {
            None
        };
        let bar = progress::bar_glyphs(live_pct, bar_w);
        let mut text = format!(" ▸ {name} ");
        if text.chars().count() > 20 {
            text = format!(" ▸ {} ", crate::engine::trunc(name, 18));
        }
        text.push_str(&bar);
        match live_pct {
            Some(p) => {
                let eta_s = st
                    .starts
                    .get(idx)
                    .map(|s| {
                        progress::eta(*raw, total.unwrap_or(0), s.elapsed())
                            .map(progress::fmt_duration)
                            .unwrap_or_else(|| "—".into())
                    })
                    .unwrap_or_else(|| "—".into());
                text.push_str(&format!(
                    "  {p:>3.0}%  {} / {}  ETA {eta_s}",
                    human(*raw),
                    total.map(human).unwrap_or_else(|| "?".into())
                ));
            }
            None => {
                text.push_str(&format!("  {} streamed  (no byte signal)", human(u64::max(*written, *raw))));
            }
        }
        lines.push(Line::styled(text, Style::default().fg(Color::Green)));
    }

    // ---- run total: Σ estimates vs Σ actual raw moved -----------------------
    let in_flight: u64 = st.bars.values().map(|(raw, _)| *raw).sum();
    let done = st.run_done_raw.saturating_add(in_flight);
    let run_pct = progress::pct(done, st.run_total);
    let bar = progress::bar_glyphs(run_pct, bar_w);
    let mut text = " ▸ RUN TOTAL ".to_string();
    text.push_str(&bar);
    match run_pct {
        Some(p) => {
            let eta_s = st
                .run_start
                .map(|s| {
                    progress::eta(done, st.run_total, s.elapsed())
                        .map(progress::fmt_duration)
                        .unwrap_or_else(|| "—".into())
                })
                .unwrap_or_else(|| "—".into());
            text.push_str(&format!(
                "  {p:>3.0}%  {} / {}  ETA {eta_s}",
                human(done),
                human(st.run_total)
            ));
        }
        None => {
            text.push_str(&format!("  {} moved  (no finite estimate)", human(done)));
        }
    }
    lines.push(Line::styled(
        text,
        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
    ));

    // Top-align inside the (possibly taller than needed) bar area.
    let inner = ratatui::layout::Rect {
        height: lines.len().min(area.height as usize) as u16,
        ..area
    };
    f.render_widget(Paragraph::new(lines), inner);
}

fn render_caps(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(area);

    let vis = st.visible_cap_idx();
    let mut lines: Vec<Line> = Vec::new();
    for (row, idx) in vis.iter().enumerate() {
        let c = &st.caps[*idx];
        let mark = if c.applicable { "✓" } else { "✗" };
        let hidden = if c.applicable { "" } else { "   (hidden)" };
        let text = format!("{mark}  {}{}", c.title, hidden);
        let style = if row == st.cap_sel {
            Style::default().bg(Color::Blue).fg(Color::White)
        } else if c.applicable {
            Style::default().fg(Color::Green)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        lines.push(Line::styled(text, style));
    }
    let title = format!(
        "capabilities — {} visible {} · [i] {}",
        vis.len(),
        if st.cap_show_hidden { "(incl. hidden)" } else { "(applicable only)" },
        if st.cap_show_hidden { "hide hidden" } else { "show hidden + why" },
    );
    let inner_h = (cols[0].height as usize).saturating_sub(4);
    let offset = st
        .cap_scroll
        .min(vis.len().saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
            .scroll((offset as u16, 0)),
        cols[0],
    );

    // Right: details + "why" panel for the selected capability.
    let sel_idx = *vis.get(st.cap_sel).unwrap_or_else(|| vis.first().unwrap_or(&0));
    let c = &st.caps[sel_idx];
    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(c.id.to_string(), Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
    ]));
    lines.push(Line::from(c.title.clone()));
    lines.push(Line::from(Span::raw(" ")));
    let (verdict, vcol) = if c.applicable {
        ("APPLICABLE", Color::Green)
    } else {
        ("HIDDEN", Color::Red)
    };
    lines.push(Line::styled(format!("status : {verdict}"), Style::default().fg(vcol)));
    lines.push(Line::styled(
        format!("engine : {}", if c.implemented { "implemented (Phase 0)" } else { "planned (Phase 1+)" }),
        Style::default().fg(Color::Yellow),
    ));
    lines.push(Line::from(Span::raw(" ")));
    lines.push(Line::styled("why:".to_string(), Style::default().add_modifier(Modifier::BOLD)));
    for w in wrap(&c.reason, 30) {
        lines.push(Line::from(format!("  {w}")));
    }
    lines.push(Line::from(Span::raw(" ")));
    lines.push(Line::styled("evidence:".to_string(), Style::default().add_modifier(Modifier::BOLD)));
    for e in &c.evidence {
        for w in wrap(e, 30) {
            lines.push(Line::styled(format!("  · {w}"), Style::default().fg(Color::DarkGray)));
        }
    }
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title("details — why applicable / hidden"))
            .wrap(ratatui::widgets::Wrap { trim: false }),
        cols[1],
    );
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for w in text.split_whitespace() {
        if cur.is_empty() {
            cur = w.to_string();
        } else if cur.len() + 1 + w.len() <= width {
            cur.push(' ');
            cur.push_str(w);
        } else {
            out.push(cur);
            cur = w.to_string();
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Plan-tab checkbox (Kyo, 2026-12-14 — replaces the old remove-on-space):
/// toggle the `active` flag of the source under the cursor. Inactive sources
/// STAY in the profile but leave the plan (`plan.skipped` carries them) and
/// every run skips them. In-memory like everything else — `s` writes the
/// flag, `r` reloads discards. Never leaves the profile half-edited: a
/// failed rebuild (e.g. activating a broken source) restores the old flag.
fn toggle_active_source(st: &mut State) {
    if st.running {
        return;
    }
    let Some((pp, prof)) = st.profile.as_mut() else {
        st.msg = "no profile loaded — nothing to edit".into();
        return;
    };
    // plan_sel is the ROW index over all sources (items + skipped) in
    // profile order — same index space as prof.sources.
    let idx = st.plan_sel;
    if idx >= prof.sources.len() {
        st.msg = "source index out of range — reload (r)".into();
        return;
    }
    // Owned label first so the plan borrow ends before the profile edit.
    let label = st
        .plan
        .as_ref()
        .and_then(|p| {
            p.items
                .iter()
                .chain(p.skipped.iter())
                .find(|it| it.idx == idx)
                .map(|it| it.source.clone())
        })
        .unwrap_or_default();
    let was = prof.sources[idx].active();
    prof.sources[idx].set_active(!was);
    match plan::build_plan(pp, prof) {
        Ok(p) => {
            st.plan = Some(p);
            st.plan_err = None;
            st.profile_dirty = true;
            st.touched.insert("sources");
            st.msg = if was {
                format!("deactivated '{label}' — skipped by the plan + run; [s] saves the flag, [r] reloads discards")
            } else {
                format!("activated '{label}' — back in the plan + run; [s] saves the flag, [r] reloads discards")
            };
        }
        Err(e) => {
            prof.sources[idx].set_active(was);
            st.plan_err = Some(format!("{e:#}"));
            st.msg = format!("could not rebuild plan after toggling '{label}': {e:#}");
        }
    }
}

/// Short method label for the plan tab's method column.
fn method_tag(k: crate::plan::MethodKind) -> &'static str {
    match k {
        crate::plan::MethodKind::Btrfs => "btrfs-send",
        crate::plan::MethodKind::Tar => "tar+zstd",
        crate::plan::MethodKind::Borg => "borg",
        crate::plan::MethodKind::Squashfs => "squashfs",
        crate::plan::MethodKind::Plain => "plain",
    }
}

fn render_plan(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let title = "backup plan";
    match &st.plan {
        None => {
            // A failed profile load lands here too — show ITS reason, not a
            // bare "no plan" (Kyo, 2026-12-14: a corrupted profile gave no
            // clue where the user actually was).
            let msg = st
                .plan_err
                .clone()
                .or_else(|| st.profile_err.clone())
                .unwrap_or_else(|| "no plan".into());
            f.render_widget(
                Paragraph::new(format!("   {msg}\n\n   Fix the profile, then press [r] to reload."))
                    .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title)),
                area,
            );
        }
        Some(p) => {
            let mut lines = Vec::new();
            lines.push(Line::styled(format!("   profile   : {}", p.profile_path.display()), Style::default().fg(Color::DarkGray)));
            lines.push(Line::styled(format!("   name      : {}", p.profile_name), Style::default().fg(Color::DarkGray)));
            lines.push(Line::styled(format!("   destination: {}", p.destination), Style::default().fg(Color::Cyan)));
            lines.push(Line::styled(format!("   day dir   : {}", p.day_dir.display()), Style::default().fg(Color::Cyan)));
            lines.push(Line::from(Span::raw("   ")));
            // Rows in PROFILE order: active items + inactive (skipped) ones
            // interleaved by source idx — every source gets a checkbox row
            // (Kyo, 2026-12-14: checkboxes instead of remove-on-space).
            let n = p.items.len() + p.skipped.len();
            let mut rows: Vec<(&crate::plan::PlanItem, bool)> = Vec::with_capacity(n);
            for i in 0..n {
                if let Some(it) = p.items.iter().find(|it| it.idx == i) {
                    rows.push((it, true));
                } else if let Some(it) = p.skipped.iter().find(|it| it.idx == i) {
                    rows.push((it, false));
                }
            }
            // Real columns: category width across source rows, method-tag
            // width across all method lines.
            let cat_w = rows.iter().map(|(it, _)| it.category.chars().count()).max().unwrap_or(4);
            let tag_w = p
                .items
                .iter()
                .flat_map(|it| it.methods.iter())
                .map(|m| method_tag(m.kind).chars().count())
                .max()
                .unwrap_or(4);
            for (ri, (it, active)) in rows.iter().enumerate() {
                let sel = ri == st.plan_sel;
                // Selected rows get the editor-style blue background (Kyo,
                // 2026-12-14) — without it, selecting a disabled (darkgray)
                // entry was nearly invisible. Selected text is always white,
                // active or not; the [x]/[ ] glyph carries the state.
                let (cat_style, src_style) = if sel {
                    (
                        Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                        Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                    )
                } else if !*active {
                    (
                        Style::default().fg(Color::DarkGray),
                        Style::default().fg(Color::DarkGray),
                    )
                } else {
                    (
                        Style::default().fg(Color::Yellow),
                        Style::default().add_modifier(Modifier::BOLD),
                    )
                };
                let mut row = Line::from(vec![
                    // Editor-style highlight: equal-width `▸  ` / `   ` prefix.
                    Span::styled(
                        if sel { "▸  " } else { "   " },
                        Style::default().fg(if sel { Color::Yellow } else { Color::DarkGray }),
                    ),
                    Span::styled(
                        if *active { "[x] " } else { "[ ] " },
                        Style::default().fg(if sel {
                            Color::White
                        } else if *active {
                            Color::Green
                        } else {
                            Color::DarkGray
                        }),
                    ),
                    Span::styled(format!("{:<cat_w$}  ", it.category), cat_style),
                    Span::styled(it.source.clone(), src_style),
                ]);
                if sel {
                    row = row.style(Style::default().bg(Color::Blue));
                }
                lines.push(row);
                if *active {
                    for m in &it.methods {
                        let artifact = match m.kind {
                            crate::plan::MethodKind::Btrfs => format!("{}/{}.zst", it.category, it.name),
                            crate::plan::MethodKind::Borg => format!("<repo>::{}", m.artifact),
                            crate::plan::MethodKind::Tar | crate::plan::MethodKind::Squashfs => m.artifact.clone(),
                            crate::plan::MethodKind::Plain => "capture dir".into(),
                        };
                        // Green sub-entry: indented under the source row,
                        // method tag in its own column.
                        let tag = method_tag(m.kind);
                        lines.push(Line::styled(
                            format!("        {tag:<tag_w$}  {artifact}"),
                            Style::default().fg(Color::Green),
                        ));
                    }
                }
            }
            lines.push(Line::from(Span::raw("   ")));
            if p.items.is_empty() && !p.skipped.is_empty() {
                lines.push(Line::styled(
                    "   ⚠ all sources are inactive — nothing will run until you activate one ([space]).",
                    Style::default().fg(Color::Yellow),
                ));
                lines.push(Line::from(Span::raw("   ")));
            }
            lines.push(Line::styled(
                "   start: switch to the [log] tab and press Enter.",
                Style::default().fg(Color::DarkGray),
            ));
            lines.push(Line::styled(
                "   destination: press [d] anywhere to pick a backup device (Enter stamps, s saves).",
                Style::default().fg(Color::DarkGray),
            ));
            lines.push(Line::styled(
                "   sources: [↑↓] select · [space] toggle active (inactive = skipped by plan + run) · [s] save · [r] reload",
                Style::default().fg(Color::DarkGray),
            ));
            f.render_widget(
                Paragraph::new(lines)
                    .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
                    .wrap(ratatui::widgets::Wrap { trim: false }),
                area,
            );
        }
    }
}

fn render_profile(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    // A seeded-but-unsaved onboarding profile (#14) must not look like a
    // saved one — the title says so until `s` commits it.
    let title = if st.seeded.is_some() {
        "profile (yaml) — SEEDED, NOT SAVED — s writes it"
    } else {
        "profile (yaml)"
    };
    if st.profile.is_none() {
        // Onboarding panel (#14): fresh machine, no profile — say exactly
        // what to do, in order. (run_app auto-seeds when it can; this is
        // the visible fallback when that failed or was skipped.)
        let mut lines = Vec::new();
        if let Some(err) = &st.profile_err {
            lines.push(Line::styled(format!("   {err}"), Style::default().fg(Color::Yellow)));
            lines.push(Line::from(Span::raw("")));
        }
        lines.push(Line::styled(
            "   No profile loaded — this is where keel starts on a fresh machine.",
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(
            "   [o]  seed a starting profile from this host's detection",
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::styled(
            "        (root fs + subvolumes, /boot, ESP, GPT — what `keel suggest` prints)",
            Style::default().fg(Color::DarkGray),
        ));
        lines.push(Line::styled(
            "   [1]  review what this system can back up (capabilities/doctor)",
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::styled(
            "   [2]  seed, then [d] pick the destination device",
            Style::default().fg(Color::Green),
        ));
        lines.push(Line::styled(
            "   [s]  saves — nothing is ever written without you pressing s",
            Style::default().fg(Color::DarkGray),
        ));
        f.render_widget(
            Paragraph::new(lines)
                .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title)),
            area,
        );
        return;
    }
    let text = if st.profile_yaml.is_empty() {
        String::new()
    } else {
        st.profile_yaml.clone()
    };
    let lines: Vec<Line> = text.lines().map(|l| Line::from(l.to_string())).collect();
    let inner_h = (area.height as usize).saturating_sub(4);
    let offset = st
        .profile_scroll
        .min(lines.len().saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title(title))
            .scroll((offset as u16, 0)),
        area,
    );
}

fn render_log(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let mut lines: Vec<Line> = Vec::new();
    if st.events.is_empty() && !st.running {
        lines.push(Line::from(Span::raw("   no run yet.")));
        lines.push(Line::styled(
            "   review [capabilities] and [plan], then press Enter here to start.",
            Style::default().fg(Color::Yellow),
        ));
    }
    lines.extend(st.events.iter().cloned());
    // live bars for sources still streaming — finite pct/ETA once the
    // preflight estimate is known, count-up otherwise
    for (idx, (raw, written)) in &st.bars {
        let mut text = format!(
            "   … source #{idx}: {} raw → {} compressed",
            human(*raw),
            human(*written)
        );
        if let Some(start) = st.starts.get(idx) {
            let snap = progress::snapshot(*raw, st.totals.get(idx).copied(), *start);
            if let Some(p) = snap.pct {
                text.push_str(&format!(" · {p:.0}%"));
            }
            if let Some(e) = snap.eta {
                text.push_str(&format!(" · ETA {}", progress::fmt_duration(e)));
            }
        }
        text.push_str(" (streaming…)");
        lines.push(Line::styled(text, Style::default().fg(Color::Green)));
    }
    if st.confirm_start {
        lines.push(Line::from(Span::raw("   ")));
        let prompt = if st.is_root {
            "   START BACKUP?  [y] yes   [n] cancel"
        } else {
            "   START BACKUP AS ROOT?  [y] yes — sudo authentication prompt follows   [n] cancel"
        };
        lines.push(Line::styled(
            prompt,
            Style::default().add_modifier(Modifier::BOLD).fg(Color::Yellow),
        ));
    }
    if st.running {
        lines.push(Line::styled(
            "   running… (press q twice to abort)",
            Style::default().fg(Color::DarkGray),
        ));
    }
    // st.msg renders on the global status line (see render()) — not here,
    // so it stays visible no matter which tab is active.

    let inner_h = (area.height as usize).saturating_sub(4);
    let n = lines.len();
    let offset = if st.log_scroll == usize::MAX {
        n.saturating_sub(1).min(inner_h.saturating_sub(1))
    } else {
        st.log_scroll.min(n.saturating_sub(1)).min(inner_h.saturating_sub(1))
    };
    f.render_widget(
        Paragraph::new(lines)
            .block(Block::default().borders(ratatui::widgets::Borders::ALL).title("log — live run output"))
            .scroll((offset as u16, 0)),
        area,
    );
}

/// The destination picker overlay (TODO #5b): every physical disk with its
/// partitions indented, fs UUID/label, mount point, removable/dm flags —
/// and a live preview of what Enter would stamp.
fn render_picker(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(pick) = &st.picker else { return };
    let w = area.width.saturating_sub(4).clamp(40, 84);
    let h = area.height.saturating_sub(4).clamp(8, (pick.devices.len() as u16) + 7);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " choose destination  —  ↑↓ move · Enter stamps (s to save) · Esc/q cancel ",
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    for (row, d) in pick.devices.iter().enumerate() {
        let sel = row == pick.sel;
        let dim = if sel { Color::White } else { Color::DarkGray };
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if sel { "▸  " } else { "   " },
            Style::default().fg(Color::Yellow),
        ));
        if d.is_disk {
            spans.push(Span::styled(
                format!("{:<11}", d.name),
                Style::default().fg(if sel { Color::White } else { Color::Cyan }).add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                format!("    {name:<11}", name = d.name),
                Style::default().fg(if sel { Color::White } else { Color::Gray }),
            ));
        }
        spans.push(Span::styled(
            format!("{:>9}  ", human(d.size)),
            Style::default().fg(dim),
        ));
        if let Some(m) = &d.model {
            spans.push(Span::styled(format!("{m}  "), Style::default().fg(dim)));
        }
        if let Some(u) = &d.fs_uuid {
            spans.push(Span::styled(
                format!("uuid {u}"),
                Style::default().fg(if sel { Color::White } else { Color::Green }),
            ));
        } else if let Some(l) = &d.fs_label {
            spans.push(Span::styled(
                format!("label {l}"),
                Style::default().fg(if sel { Color::White } else { Color::Green }),
            ));
        } else if !d.is_disk {
            spans.push(Span::styled("no fs uuid", Style::default().fg(Color::Red)));
        }
        if let Some(mp) = &d.mounted_at {
            spans.push(Span::styled(
                format!("  mounted {mp}"),
                Style::default().fg(if sel { Color::White } else { Color::Yellow }),
            ));
        }
        if d.removable {
            spans.push(Span::styled("  [removable]", Style::default().fg(dim)));
        }
        if d.dm_holder {
            spans.push(Span::styled("  [LVM/dm on top]", Style::default().fg(dim)));
        }
        let mut line = Line::from(spans);
        if sel {
            line = line.style(Style::default().bg(Color::Blue));
        }
        lines.push(line);
    }

    // Live preview of what Enter would stamp for the selected device.
    let dev = &pick.devices[pick.sel.min(pick.devices.len().saturating_sub(1))];
    let preview = match detect::candidate_for(dev, &pick.devices) {
        Some(c) => format!(" Enter → stamp `kind: {}` ({}) into the profile", cand_kind(&c), cand_desc(&c)),
        None => " Enter → nothing stable to stamp here (no fs UUID)".to_string(),
    };
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(preview, Style::default().fg(Color::Cyan)));

    // Keep the selection visible inside the inner box.
    let inner_h = (h as usize).saturating_sub(4);
    let n = lines.len();
    let offset = pick
        .scroll
        .min(n.saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(" destination picker ")
                    .border_style(Style::default().fg(Color::Yellow)),
            )
            .scroll((offset as u16, 0)),
        parea,
    );
}

/// Profile switcher overlay (#18): the available profiles, the active one
/// marked, Enter loads the selection.
fn render_switcher(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(sw) = &st.switcher else { return };
    let w = area.width.saturating_sub(4).clamp(40, 84);
    let h = area.height.saturating_sub(4).clamp(6, (sw.entries.len() as u16) + 6);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let active_path = st.profile.as_ref().map(|(pp, _)| pp.clone());
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        " switch profile  —  ↑↓ move · Enter switches · Esc/q cancel ",
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    for (row, e) in sw.entries.iter().enumerate() {
        let sel = row == sw.sel;
        let is_active = active_path.as_ref() == Some(&e.path);
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if sel { "▸  " } else { "   " },
            Style::default().fg(Color::Yellow),
        ));
        spans.push(Span::styled(
            format!("{:<16}", e.name),
            Style::default()
                .fg(if sel { Color::White } else { Color::Cyan })
                .add_modifier(Modifier::BOLD),
        ));
        if is_active {
            spans.push(Span::styled("(active) ", Style::default().fg(Color::Green)));
        } else if e.is_default {
            spans.push(Span::styled("(default) ", Style::default().fg(Color::DarkGray)));
        }
        spans.push(Span::styled(
            format!("{}", e.path.display()),
            Style::default().fg(if sel { Color::White } else { Color::DarkGray }),
        ));
        let mut line = Line::from(spans);
        if sel {
            line = line.style(Style::default().bg(Color::Blue));
        }
        lines.push(line);
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        " Enter loads the selected profile (save/discard unsaved changes first)",
        Style::default().fg(Color::Cyan),
    ));

    let inner_h = (h as usize).saturating_sub(4);
    let n = lines.len();
    let offset = sw
        .scroll
        .min(n.saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(" profile switcher ")
                    .border_style(Style::default().fg(Color::Yellow)),
            )
            .scroll((offset as u16, 0)),
        parea,
    );
}

/// New-profile name prompt (#18): a centered box with the typed buffer and
/// an inverted block at the cursor. Hand-rolled input — keel adds no deps.
fn render_name_prompt(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(np) = &st.name_prompt else { return };
    let w = area.width.saturating_sub(4).clamp(40, 84);
    let h = 9u16;
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    let mut lines: Vec<Line> = Vec::new();
    let verb = if np.purpose == NamePurpose::SaveAs { "saves" } else { "creates" };
    lines.push(Line::styled(
        format!(" {}  —  Enter {verb} · Esc cancels ", np.title),
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));

    // The buffer with an inverted block at the cursor. Long buffers window
    // so the cursor stays visible (MAXW chars shown at once).
    const MAXW: usize = 56;
    let cut = np.cursor.min(np.chars.len());
    let start = cut.saturating_sub(MAXW - 1);
    let end = (start + MAXW).min(np.chars.len());
    let before: String = np.chars[start..cut].iter().collect();
    let block = np.chars.get(cut).copied().unwrap_or(' ');
    let after: String = np.chars[cut..end].iter().skip(1).collect();
    let mut spans: Vec<Span> = Vec::new();
    spans.push(Span::styled(
        format!("  {before}"),
        Style::default().fg(Color::White),
    ));
    spans.push(Span::styled(
        block.to_string(),
        Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(after, Style::default().fg(Color::White)));
    lines.push(Line::from(spans));

    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        "  name: ASCII letters, digits, - _ .  (one path component, no ..)",
        Style::default().fg(Color::DarkGray),
    ));
    let hint = match np.purpose {
        NamePurpose::NewProfile => {
            "  seeds from this host's detection — s saves it, r reloads discards"
        }
        NamePurpose::SaveAs => {
            "  writes the unsaved profile under profiles/<name>.yaml — Esc keeps it unsaved"
        }
    };
    lines.push(Line::styled(hint, Style::default().fg(Color::Cyan)));

    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .title(format!(" {} ", np.title))
                .border_style(Style::default().fg(Color::Yellow)),
        ),
        parea,
    );
}

/// Settings field editor overlay (#18 Inc 4b): the field list grouped by
/// section, or — in edit mode — the value input with a block cursor (same
/// windowing idiom as the name prompt).
fn render_field_editor(f: &mut Frame, st: &State, area: ratatui::layout::Rect) {
    let Some(fe) = &st.field_editor else { return };
    let Some((_, prof)) = &st.profile else { return };

    // ---- edit mode: the value input (static field OR source field) ------
    // The same box renders both — only label/required/hint differ.
    let edit_target: Option<(String, String, String)> = if let Some(fid) = fe.editing {
        let def = FIELDS.iter().find(|f| f.id == fid);
        Some((
            def.map(|d| d.label).unwrap_or("?").to_string(),
            def.map(|d| if d.optional { "optional" } else { "required" })
                .unwrap_or("")
                .to_string(),
            def.map(|d| d.hint).unwrap_or("").to_string(),
        ))
    } else if let Some(sid) = fe.src_editing {
        let def = src_def(sid);
        Some((
            def.label.to_string(),
            if def.optional { "optional" } else { "required" }.to_string(),
            def.hint.to_string(),
        ))
    } else {
        None
    };
    if let Some((label, req, hint)) = edit_target {
        let w = area.width.saturating_sub(4).clamp(40, 84);
        let h = 8u16;
        let parea = ratatui::layout::Rect {
            x: area.x + area.width.saturating_sub(w) / 2,
            y: area.y + area.height.saturating_sub(h) / 2,
            width: w,
            height: h,
        };
        let mut lines: Vec<Line> = Vec::new();
        // Surfacing required/optional up front is the beginner-friendly half
        // of the editor: you can see before typing whether empty is allowed.
        lines.push(Line::styled(
            format!(" {label} ({req})  —  Enter applies · Esc cancels "),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::from(Span::raw("")));
        // Buffer with an inverted block at the cursor; long buffers window
        // so the cursor stays visible (same idiom as the name prompt).
        const MAXW: usize = 56;
        let cut = fe.cursor.min(fe.chars.len());
        let start = cut.saturating_sub(MAXW - 1);
        let end = (start + MAXW).min(fe.chars.len());
        let before: String = fe.chars[start..cut].iter().collect();
        let block = fe.chars.get(cut).copied().unwrap_or(' ');
        let after: String = fe.chars[cut..end].iter().skip(1).collect();
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(format!("  {before}"), Style::default().fg(Color::White)));
        spans.push(Span::styled(
            block.to_string(),
            Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(after, Style::default().fg(Color::White)));
        lines.push(Line::from(spans));
        lines.push(Line::from(Span::raw("")));
        lines.push(Line::styled(format!("  {hint}"), Style::default().fg(Color::DarkGray)));
        f.render_widget(
            Paragraph::new(lines).block(
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(" edit value ")
                    .border_style(Style::default().fg(Color::Cyan)),
            ),
            parea,
        );
        return;
    }

    // ---- list-mode picker (Inc 4d) ---------------------------------------
    if fe.list_edit.is_some() {
        render_list_picker(f, fe, area);
        return;
    }

    // ---- list mode ------------------------------------------------------
    // Either the drilled source's fields (Inc 4c) or the main list: static
    // fields grouped by section + a sources section (one row per source).
    let mut rows: Vec<Line> = Vec::new();
    let hdr: String;
    let title: String;
    if let Some(spec) = fe.drill.and_then(|idx| prof.sources.get(idx)) {
        // Drill-down: the source's own fields (kind-specific + shared tail).
        let sfields = src_fields(spec);
        for (fi, fd) in sfields.iter().enumerate() {
            let sel = fi == fe.sel;
            let val = src_field_value(fd.id, spec);
            let unset = val.is_empty();
            let val_shown = if unset { "(unset)".to_string() } else { val };
            let mut spans: Vec<Span> = Vec::new();
            spans.push(Span::styled(
                if sel { "▸  " } else { "   " },
                Style::default().fg(Color::Yellow),
            ));
            spans.push(Span::styled(
                format!("{:<12}", fd.label),
                Style::default()
                    .fg(if sel { Color::White } else { Color::Cyan })
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                val_shown,
                Style::default().fg(match sel {
                    true => Color::White,
                    false if unset => Color::DarkGray,
                    false => Color::Gray,
                }),
            ));
            let mut line = Line::from(spans);
            if sel {
                line = line.style(Style::default().bg(Color::Blue));
            }
            rows.push(line);
        }
        hdr = format!(
            " source fields — {}  —  ↑↓ move · Enter edit · Esc back · q close ",
            source_kind(spec)
        );
        title = format!(" source fields — {} ", source_kind(spec));
    } else {
        // Main list: static fields grouped by section, then the sources.
        let fields = visible_fields(prof);
        let mut last_section = "";
        for (fi, fd) in fields.iter().enumerate() {
            if fd.section != last_section {
                rows.push(Line::styled(
                    format!(" {}", fd.section),
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ));
                last_section = fd.section;
            }
            let sel = fi == fe.sel;
            let val = field_value(fd.id, prof, fe.borg_stage.as_ref());
            let unset = val.is_empty();
            let val_shown = if unset { "(unset)".to_string() } else { val };
            let mut spans: Vec<Span> = Vec::new();
            spans.push(Span::styled(
                if sel { "▸  " } else { "   " },
                Style::default().fg(Color::Yellow),
            ));
            spans.push(Span::styled(
                format!("{:<18}", fd.label),
                Style::default()
                    .fg(if sel { Color::White } else { Color::Cyan })
                    .add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(
                val_shown,
                Style::default().fg(match sel {
                    true => Color::White,
                    false if unset => Color::DarkGray,
                    false => Color::Gray,
                }),
            ));
            let mut line = Line::from(spans);
            if sel {
                line = line.style(Style::default().bg(Color::Blue));
            }
            rows.push(line);
        }
        // sources section (Inc 4c): one row per source — Enter drills in.
        rows.push(Line::styled(
            " sources",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
        if prof.sources.is_empty() {
            rows.push(Line::styled(
                "    (no sources)",
                Style::default().fg(Color::DarkGray),
            ));
        } else {
            for (si, spec) in prof.sources.iter().enumerate() {
                let sel = fields.len() + si == fe.sel;
                let mut spans: Vec<Span> = Vec::new();
                spans.push(Span::styled(
                    if sel { "▸  " } else { "   " },
                    Style::default().fg(Color::Yellow),
                ));
                spans.push(Span::styled(
                    source_label(spec),
                    Style::default()
                        .fg(if sel { Color::White } else { Color::Cyan })
                        .add_modifier(Modifier::BOLD),
                ));
                let mut line = Line::from(spans);
                if sel {
                    line = line.style(Style::default().bg(Color::Blue));
                }
                rows.push(line);
            }
        }
        hdr = " settings editor  —  ↑↓ move · Enter edit/open · Esc/q close ".to_string();
        title = " settings editor ".to_string();
    }

    let w = area.width.saturating_sub(4).clamp(40, 90);
    let h = area.height.saturating_sub(4).clamp(6, rows.len() as u16 + 6);
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        hdr,
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    lines.extend(rows);
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        " edits apply in memory — [s] saves, [r] reloads discards ",
        Style::default().fg(Color::Cyan),
    ));
    // Keep the selection visible inside the inner box (same idiom as the picker).
    let inner_h = (h as usize).saturating_sub(4);
    let n = lines.len();
    let offset = fe
        .scroll
        .min(n.saturating_sub(1))
        .min(inner_h.saturating_sub(1));
    f.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(ratatui::widgets::Borders::ALL)
                    .title(title)
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .scroll((offset as u16, 0)),
        parea,
    );
}

/// The list-mode picker box (Inc 4d): checkbox list (multi) or dropdown
/// (single), same centered-box idiom as the text editor. Row prefixes are
/// equality-width (3-char cursor + 3-char marker) — the alignment rule.
fn render_list_picker(f: &mut Frame, fe: &FieldEditor, area: ratatui::layout::Rect) {
    let Some(le) = &fe.list_edit else { return };
    let label = src_def(le.field).label;
    const MAXOPTS: usize = 12;
    let w = area.width.saturating_sub(4).clamp(40, 76);
    let nshow = le.options.len().min(MAXOPTS);
    let h = ((nshow + 6) as u16).clamp(6, 26); // opts + title + 2 blanks + hint + borders
    let parea = ratatui::layout::Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    // Window the options so the cursor stays visible (same idiom as the
    // text buffer).
    let start = le.sel.saturating_sub(MAXOPTS.saturating_sub(1));
    let mut lines: Vec<Line> = Vec::new();
    let hdr = if le.multi {
        format!(" {label} — ↑↓ move · space toggles · Enter applies · Esc cancels ")
    } else {
        format!(" {label} — ↑↓ move · Enter picks · Esc cancels ")
    };
    lines.push(Line::styled(
        hdr,
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(Span::raw("")));
    for (oi, o) in le.options.iter().enumerate().skip(start).take(nshow) {
        let sel = oi == le.sel;
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if sel { "▸  " } else { "   " },
            Style::default().fg(Color::Yellow),
        ));
        let marker = if le.multi {
            if o.checked { "[x] " } else { "[ ] " }
        } else if sel {
            "(•) "
        } else {
            "( ) "
        };
        spans.push(Span::styled(
            marker,
            Style::default().fg(if o.checked { Color::Green } else { Color::DarkGray }),
        ));
        spans.push(Span::styled(
            o.label.clone(),
            Style::default().fg(if sel { Color::White } else { Color::Gray }),
        ));
        let mut line = Line::from(spans);
        if sel {
            line = line.style(Style::default().bg(Color::Blue));
        }
        lines.push(line);
    }
    lines.push(Line::from(Span::raw("")));
    lines.push(Line::styled(
        format!("  {}", le.hint),
        Style::default().fg(Color::DarkGray),
    ));
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(ratatui::widgets::Borders::ALL)
                .title(format!(" pick {label} "))
                .border_style(Style::default().fg(Color::Cyan)),
        ),
        parea,
    );
}

/// `kind:` name of a candidate (for the picker preview line).
fn cand_kind(c: &DestinationCandidate) -> &'static str {
    match c {
        DestinationCandidate::Uuid { .. } => "uuid",
        DestinationCandidate::Path { .. } => "path",
        DestinationCandidate::Device { .. } => "device",
        DestinationCandidate::Label { .. } => "label",
    }
}

/// What ended the event loop: the user quit, or they confirmed a run while
/// unprivileged and the terminal needs to be free for `sudo -v` (#11).
enum LoopAction {
    Quit,
    Elevate,
}

pub fn run_app(profile_ref: Option<String>) -> Result<()> {
    let shared = Arc::new(Mutex::new(State::new(profile_ref.clone())));

    // Onboarding (#14): a truly fresh machine — no default profile AND no
    // named profiles — gets a starting profile seeded from detection
    // automatically: in memory only, never written (the quit guard + `s`
    // protect it). A machine that already has profiles (even named ones the
    // default lookup doesn't load, or a broken profile) is left alone: an
    // explicit --profile that's missing is the user's to fix, and a profile
    // that exists but fails to parse must surface its error.
    if profile_ref.is_none() && !profile::has_any() {
        let mut guard = shared.lock().expect("state lock");
        seed_suggested(&mut guard);
    }

    loop {
        enable_raw_mode().context("enabling raw mode (is this a terminal?)")?;
        let mut stdout: Stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut term = Terminal::new(backend)?;

        let result = run_loop(&mut term, &shared);

        let _ = term.show_cursor();
        execute!(term.backend_mut(), LeaveAlternateScreen)?;
        disable_raw_mode()?;
        let action = result?;

        match action {
            LoopAction::Quit => return Ok(()),
            LoopAction::Elevate => {
                // #11: the terminal is free — `sudo -v` gets a clean password
                // prompt (no raw mode, no alt screen). On success, re-enter
                // the loop and auto-start the elevated run (no second
                // confirmation). The State survives the teardown, so nothing
                // is lost. On failure, elevate_auth already logged the
                // reason — the loop just re-enters with the note visible.
                if elevate_auth(&shared) {
                    shared.lock().expect("state lock").pending_elevated = true;
                }
            }
        }
    }
}

fn run_loop(
    term: &mut Terminal<CrosstermBackend<Stdout>>,
    shared: &Arc<Mutex<State>>,
) -> Result<LoopAction> {
    loop {
        // #11: `sudo -v` succeeded and run_app re-entered the loop — start
        // the elevated run now (no second confirmation).
        let want_elevated = {
            let mut st = shared.lock().expect("state lock");
            let w = st.pending_elevated;
            st.pending_elevated = false;
            w
        };
        if want_elevated {
            if let Err(e) = spawn_elevated_run(shared.clone()) {
                let r: anyhow::Result<()> = Err(e);
                let mut st = shared.lock().expect("state lock");
                finish_run(&mut st, &r);
            }
            continue;
        }

        term.draw(|f| render(f, &shared.lock().expect("state lock")))?;

        if !event::poll(Duration::from_millis(60))? {
            continue;
        }
        let ev = match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Press => k,
            _ => continue,
        };

        let mut st = shared.lock().expect("state lock");

        // destination picker layer (#5b) — swallows its own keys first, so
        // q/Esc close the picker instead of quitting.
        if st.picker.is_some() {
            match ev.code {
                KeyCode::Up => {
                    if let Some(p) = st.picker.as_mut() {
                        if p.sel > 0 {
                            p.sel -= 1;
                        }
                        if p.sel < p.scroll {
                            p.scroll = p.sel;
                        }
                    }
                }
                KeyCode::Down => {
                    if let Some(p) = st.picker.as_mut() {
                        if p.sel + 1 < p.devices.len() {
                            p.sel += 1;
                        }
                        // heuristic window (clamped at render), mirrors caps
                        if p.sel >= p.scroll + 12 {
                            p.scroll = p.sel;
                        }
                    }
                }
                // Some terminals/SSH stacks report Enter as CR/LF — accept all.
                KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                    picker_stamp(&mut st)
                }
                KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                    st.picker = None;
                    st.msg = "destination picker closed".into();
                }
                _ => {
                    // Never swallow keys silently — the picker used to eat
                    // everything, which made `s` look broken while it was open.
                    st.msg = "picker open — ↑↓ move · Enter stamps (unsaved, s to save) · Esc/q close".into();
                }
            }
            continue;
        }

        // profile switcher layer (#18) — same swallow-first pattern.
        if st.switcher.is_some() {
            match ev.code {
                KeyCode::Up => {
                    if let Some(sw) = st.switcher.as_mut() {
                        if sw.sel > 0 {
                            sw.sel -= 1;
                        }
                        if sw.sel < sw.scroll {
                            sw.scroll = sw.sel;
                        }
                    }
                }
                KeyCode::Down => {
                    if let Some(sw) = st.switcher.as_mut() {
                        if let Some(last) = sw.entries.len().checked_sub(1) {
                            if sw.sel < last {
                                sw.sel += 1;
                            }
                        }
                        if sw.sel >= sw.scroll + 10 {
                            sw.scroll = sw.sel;
                        }
                    }
                }
                // Some terminals/SSH stacks report Enter as CR/LF — accept all.
                KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                    switch_to_profile(&mut st);
                }
                KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                    st.switcher = None;
                    st.msg = "profile switcher closed".into();
                }
                _ => {
                    st.msg = "switcher open — ↑↓ move · Enter switches · Esc/q close".into();
                }
            }
            continue;
        }

        // new-profile name prompt (#18) — hand-rolled text input, BEFORE the
        // quit handler so Esc cancels the prompt instead of quitting, and `q`
        // types as a letter. Enter/CR/LF are matched before the generic Char
        // arm, so they submit instead of typing.
        if st.name_prompt.is_some() {
            match ev.code {
                KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                    // Read purpose + buffer first — the match arms below take
                    // `&mut st`.
                    let purpose = st.name_prompt.as_ref().unwrap().purpose;
                    let raw: String = st.name_prompt.as_ref().unwrap().chars.iter().collect();
                    match valid_profile_name(&raw) {
                        // Invalid name: the prompt stays open with the buffer
                        // intact — the message explains why.
                        Err(e) => st.msg = e,
                        Ok(clean) => {
                            let target = profile::named_path(&clean);
                            match purpose {
                                NamePurpose::NewProfile => {
                                    create_profile_named(&mut st, &clean, target);
                                }
                                NamePurpose::SaveAs => save_profile_named(&mut st, target),
                            }
                        }
                    }
                }
                KeyCode::Esc => {
                    let purpose = st.name_prompt.as_ref().map(|np| np.purpose);
                    st.name_prompt = None;
                    st.msg = match purpose {
                        Some(NamePurpose::SaveAs) => {
                            "save cancelled — the profile is still unsaved (s to retry)".into()
                        }
                        _ => "new profile cancelled".into(),
                    };
                }
                KeyCode::Backspace => {
                    if let Some(np) = st.name_prompt.as_mut() {
                        if np.cursor > 0 {
                            np.chars.remove(np.cursor - 1);
                            np.cursor -= 1;
                        }
                    }
                }
                KeyCode::Delete => {
                    if let Some(np) = st.name_prompt.as_mut() {
                        if np.cursor < np.chars.len() {
                            np.chars.remove(np.cursor);
                        }
                    }
                }
                KeyCode::Left => {
                    if let Some(np) = st.name_prompt.as_mut() {
                        np.cursor = np.cursor.saturating_sub(1);
                    }
                }
                KeyCode::Right => {
                    if let Some(np) = st.name_prompt.as_mut() {
                        if np.cursor < np.chars.len() {
                            np.cursor += 1;
                        }
                    }
                }
                KeyCode::Home => {
                    if let Some(np) = st.name_prompt.as_mut() {
                        np.cursor = 0;
                    }
                }
                KeyCode::End => {
                    if let Some(np) = st.name_prompt.as_mut() {
                        np.cursor = np.chars.len();
                    }
                }
                // Generic character LAST: Enter/CR/LF above matched first,
                // so everything else types.
                KeyCode::Char(c) => {
                    if let Some(np) = st.name_prompt.as_mut() {
                        np.chars.insert(np.cursor.min(np.chars.len()), c);
                        np.cursor += 1;
                    }
                }
                _ => {}
            }
            continue;
        }

        // settings field editor (#18 Inc 4b + 4c) — swallows its own keys:
        // list mode navigates, edit mode types. Before the quit handler so
        // `q` closes the editor instead of quitting, and Esc steps back
        // instead of quitting.
        if st.field_editor.is_some() {
            // List-mode picker (Inc 4d): ↑↓ move, space toggles (multi) /
            // picks (single), Enter applies, Esc cancels. Swallows every
            // key while open — `q` must not close the editor mid-pick.
            let in_list = st
                .field_editor
                .as_ref()
                .map(|fe| fe.list_edit.is_some())
                .unwrap_or(false);
            if in_list {
                match ev.code {
                    KeyCode::Up => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            if let Some(le) = &mut fe.list_edit {
                                le.sel = le.sel.saturating_sub(1);
                            }
                        }
                    }
                    KeyCode::Down => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            if let Some(le) = &mut fe.list_edit {
                                if le.sel + 1 < le.options.len() {
                                    le.sel += 1;
                                }
                            }
                        }
                    }
                    KeyCode::Char(' ') => {
                        let multi = st
                            .field_editor
                            .as_ref()
                            .and_then(|fe| fe.list_edit.as_ref())
                            .map(|le| le.multi)
                            .unwrap_or(false);
                        if multi {
                            if let Some(fe) = st.field_editor.as_mut() {
                                if let Some(le) = &mut fe.list_edit {
                                    list_toggle(le, le.sel);
                                }
                            }
                        } else {
                            // single mode: space = pick the highlighted row.
                            apply_src_list_edit(&mut st);
                        }
                    }
                    KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                        apply_src_list_edit(&mut st);
                    }
                    KeyCode::Esc => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            fe.list_edit = None;
                        }
                        st.msg = "pick cancelled".into();
                    }
                    _ => {}
                }
                continue;
            }
            // Input mode covers BOTH editors: static field (4b) and source
            // field (4c) share the same chars buffer.
            let editing = st
                .field_editor
                .as_ref()
                .map(|fe| fe.editing.is_some() || fe.src_editing.is_some())
                .unwrap_or(false);
            if editing {
                match ev.code {
                    KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                        // Static field vs source field — each applies its own way.
                        let is_src = st
                            .field_editor
                            .as_ref()
                            .map(|fe| fe.src_editing.is_some())
                            .unwrap_or(false);
                        if is_src {
                            apply_src_field_edit(&mut st);
                        } else {
                            apply_field_edit(&mut st);
                        }
                    }
                    KeyCode::Esc => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            fe.editing = None;
                            fe.src_editing = None;
                            fe.chars.clear();
                            fe.cursor = 0;
                        }
                        st.msg = "edit cancelled".into();
                    }
                    KeyCode::Backspace => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            if fe.cursor > 0 {
                                fe.chars.remove(fe.cursor - 1);
                                fe.cursor -= 1;
                            }
                        }
                    }
                    KeyCode::Delete => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            if fe.cursor < fe.chars.len() {
                                fe.chars.remove(fe.cursor);
                            }
                        }
                    }
                    KeyCode::Left => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            fe.cursor = fe.cursor.saturating_sub(1);
                        }
                    }
                    KeyCode::Right => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            if fe.cursor < fe.chars.len() {
                                fe.cursor += 1;
                            }
                        }
                    }
                    KeyCode::Home => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            fe.cursor = 0;
                        }
                    }
                    KeyCode::End => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            fe.cursor = fe.chars.len();
                        }
                    }
                    // Generic character LAST: Enter/CR/LF above matched first,
                    // so everything else types.
                    KeyCode::Char(c) => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            fe.chars.insert(fe.cursor.min(fe.chars.len()), c);
                            fe.cursor += 1;
                        }
                    }
                    _ => {}
                }
            } else {
                match ev.code {
                    KeyCode::Up => {
                        if let Some(fe) = st.field_editor.as_mut() {
                            if fe.sel > 0 {
                                fe.sel -= 1;
                            }
                            if fe.sel < fe.scroll {
                                fe.scroll = fe.sel;
                            }
                        }
                    }
                    KeyCode::Down => {
                        // Clamp to the last selectable row: the drilled
                        // source's fields, or the main list's fields +
                        // source rows (the borg fields are hidden without a
                        // borg method).
                        let last = match (
                            st.profile.as_ref(),
                            st.field_editor.as_ref().and_then(|fe| fe.drill),
                        ) {
                            (Some((_, p)), Some(idx)) => p
                                .sources
                                .get(idx)
                                .map(|s| src_fields(s).len())
                                .unwrap_or(0),
                            (Some((_, p)), None) => visible_fields(p).len() + p.sources.len(),
                            (None, _) => 0,
                        };
                        if let Some(fe) = st.field_editor.as_mut() {
                            if last > 0 && fe.sel + 1 < last {
                                fe.sel += 1;
                            }
                            if fe.sel >= fe.scroll + 10 {
                                fe.scroll = fe.sel;
                            }
                        }
                    }
                    KeyCode::Enter | KeyCode::Char('\r') | KeyCode::Char('\n') => {
                        let drilling = st
                            .field_editor
                            .as_ref()
                            .map(|fe| fe.drill.is_some())
                            .unwrap_or(false);
                        if drilling {
                            // Drill-down list: Enter edits the source field.
                            begin_src_edit(&mut st);
                        } else {
                            // Main list: sel < nfields edits a static
                            // field; past that, drill into the source row.
                            let nfields = st
                                .profile
                                .as_ref()
                                .map(|(_, p)| visible_fields(p).len())
                                .unwrap_or(0);
                            let sel = st.field_editor.as_ref().map(|fe| fe.sel).unwrap_or(0);
                            if sel < nfields {
                                // Start editing: prefill with the current
                                // value (owned snapshot first — the
                                // plan-borrow pattern).
                                let stage_val = st
                                    .field_editor
                                    .as_ref()
                                    .and_then(|fe| fe.borg_stage.clone());
                                let prefill: Option<(FieldId, String)> = st
                                    .profile
                                    .as_ref()
                                    .and_then(|(_, p)| {
                                        let fields = visible_fields(p);
                                        let f = fields.get(sel.min(fields.len().saturating_sub(1)))?;
                                        Some((f.id, field_value(f.id, p, stage_val.as_ref())))
                                    });
                                match prefill {
                                    Some((id, val)) => {
                                        if let Some(fe) = st.field_editor.as_mut() {
                                            fe.editing = Some(id);
                                            fe.chars = val.chars().collect();
                                            fe.cursor = fe.chars.len();
                                        }
                                    }
                                    None => {
                                        st.msg = "no profile loaded — nothing to edit".into();
                                        st.field_editor = None;
                                    }
                                }
                            } else {
                                drill_into_source(&mut st, sel - nfields);
                            }
                        }
                    }
                    KeyCode::Esc => {
                        let drilling = st
                            .field_editor
                            .as_ref()
                            .map(|fe| fe.drill.is_some())
                            .unwrap_or(false);
                        if drilling {
                            back_from_source(&mut st);
                        } else {
                            st.field_editor = None;
                            st.msg = "settings editor closed".into();
                        }
                    }
                    KeyCode::Char('q') | KeyCode::Char('Q') => {
                        st.field_editor = None;
                        st.msg = "settings editor closed".into();
                    }
                    _ => {}
                }
            }
            continue;
        }

        // quit handling (double-press guard while running)
        if ev.code == KeyCode::Char('q') || ev.code == KeyCode::Esc {
            if st.running && !st.quit_confirm {
                st.quit_confirm = true;
                st.msg = "abort the running backup? press q again to confirm, any key to cancel".into();
                continue;
            }
            // Unsaved-profile guard: reachable whenever the user stamped a
            // destination (or otherwise edited) without pressing `s`. Never
            // lose a change silently.
            if !st.running && st.profile_dirty && !st.quit_confirm {
                st.quit_confirm = true;
                st.msg = "unsaved profile changes — press s to save, or q again to discard and quit".into();
                continue;
            }
            if !st.running || st.quit_confirm {
                if st.running {
                    // Thread keeps running in the background; we just leave the UI.
                }
                drop(st);
                return Ok(LoopAction::Quit);
            }
            st.quit_confirm = false;
            continue;
        }
        st.quit_confirm = false;

        // confirmation layer
        if st.confirm_start {
            match ev.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    if !st.is_root {
                        // #11: the run needs root — don't spawn one that would
                        // just fail the root check; hand the terminal to
                        // `sudo -v` instead. The child re-reads the profile
                        // from disk, so unsaved edits would be silently
                        // ignored — guard, same philosophy as the quit guard.
                        if st.profile_dirty {
                            // Close the confirm layer too — while it's open it
                            // swallows `s`, so the user couldn't save from here.
                            st.confirm_start = false;
                            st.msg = "save (s) or discard profile changes before elevating — the elevated run reads the saved profile".into();
                            continue;
                        }
                        return Ok(LoopAction::Elevate);
                    }
                    let shared_c = shared.clone();
                    drop(st);
                    spawn_run(shared_c)?;
                    continue;
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    st.confirm_start = false;
                    st.msg = "start cancelled".into();
                    continue;
                }
                _ => continue,
            }
        }

        match ev.code {
            KeyCode::Char('1') => st.tab = 0,
            KeyCode::Char('2') => st.tab = 1,
            KeyCode::Char('3') => st.tab = 2,
            KeyCode::Char('4') => st.tab = 3,
            KeyCode::Left => st.tab = (st.tab + 3) % 4,
            KeyCode::Right => st.tab = (st.tab + 1) % 4,
            KeyCode::Tab => st.tab = (st.tab + 1) % 4,
            KeyCode::BackTab => st.tab = (st.tab + 3) % 4,

            KeyCode::Char('i') | KeyCode::Char('I') => {
                st.cap_show_hidden = !st.cap_show_hidden;
                st.cap_sel = 0;
                st.cap_scroll = 0;
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                if !st.running {
                    let dirty = st.profile_dirty;
                    st.reload();
                    st.msg = if dirty {
                        "profile reloaded — unsaved changes discarded".into()
                    } else {
                        "profile reloaded".into()
                    };
                }
            }
            KeyCode::Char('d') | KeyCode::Char('D') => {
                if !st.running {
                    open_picker(&mut st);
                }
            }
            KeyCode::Char('o') | KeyCode::Char('O') => {
                if !st.running {
                    seed_suggested(&mut st);
                }
            }
            // Profile switcher (#18): list + load another profile.
            KeyCode::Char('p') | KeyCode::Char('P') => {
                if !st.running {
                    open_switcher(&mut st);
                }
            }
            // New named profile (#18): type a name, seed from detection.
            KeyCode::Char('n') | KeyCode::Char('N') => {
                if !st.running && st.name_prompt.is_none() {
                    st.name_prompt = Some(NamePrompt {
                        title: "new profile".into(),
                        chars: Vec::new(),
                        cursor: 0,
                        purpose: NamePurpose::NewProfile,
                    });
                }
            }
            // Settings field editor (#18 Inc 4b): edit profile fields in place.
            KeyCode::Char('e') | KeyCode::Char('E') => {
                if !st.running && st.field_editor.is_none() {
                    open_field_editor(&mut st);
                }
            }
            // Plan-tab checkbox (Kyo, 2026-12-14): space/x toggles the
            // `active` flag of the source under the cursor — inactive sources
            // stay in the profile but are skipped by the plan + run
            // (s saves the flag, r reloads discards).
            KeyCode::Char(' ') | KeyCode::Char('x') | KeyCode::Char('X') => {
                if st.tab == 1 && !st.running {
                    toggle_active_source(&mut st);
                }
            }
            KeyCode::Char('s') | KeyCode::Char('S') => {
                if !st.running {
                    save_profile(&mut st);
                }
            }
            KeyCode::Up => {
                if st.tab == 0 {
                    if st.cap_sel > 0 {
                        st.cap_sel -= 1;
                    }
                    if st.cap_sel < st.cap_scroll {
                        st.cap_scroll = st.cap_sel;
                    }
                } else if st.tab == 1 {
                    if st.plan_sel > 0 {
                        st.plan_sel -= 1;
                    }
                } else if st.tab == 2 {
                    st.profile_scroll = st.profile_scroll.saturating_sub(1);
                } else if st.tab == 3 {
                    if st.log_scroll == usize::MAX {
                        // was following the bottom → jump there, then step up one
                        st.log_scroll = st.events.len().saturating_sub(1);
                    } else {
                        st.log_scroll = st.log_scroll.saturating_sub(1);
                    }
                }
            }
            KeyCode::Down => {
                if st.tab == 0 {
                    let vis = st.visible_cap_idx();
                    if st.cap_sel + 1 < vis.len() {
                        st.cap_sel += 1;
                    }
                    let inner_h = 30; // good enough heuristic; clamped at render
                    if st.cap_sel >= st.cap_scroll + inner_h {
                        st.cap_scroll = st.cap_sel;
                    }
                } else if st.tab == 1 {
                    if let Some(p) = &st.plan {
                        if st.plan_sel + 1 < p.items.len() + p.skipped.len() {
                            st.plan_sel += 1;
                        }
                    }
                } else if st.tab == 2 {
                    st.profile_scroll += 1;
                } else if st.tab == 3 {
                    st.log_scroll = usize::MAX; // follow to bottom
                }
            }
            KeyCode::Enter => {
                if st.tab == 3 && !st.running {
                    st.confirm_start = true;
                }
            }
            KeyCode::Char('c') if ev.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => {
                if st.running && !st.quit_confirm {
                    st.quit_confirm = true;
                    st.msg = "abort the running backup? press Ctrl+C again to confirm".into();
                    continue;
                }
                drop(st);
                return Ok(LoopAction::Quit);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Headless repro of the #5b flow Kyo reported broken: stamp a picked
    /// device, check the plan reflects it, verify NOTHING hit disk yet
    /// (Kyo, 2026-12-13: picking must not auto-save), then `s` commits it.
    #[test]
    fn picker_stamp_updates_plan_and_marks_dirty_without_saving() {
        let dir = std::env::temp_dir().join(format!("keel-tui-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"
name: tui-repro
destination:
  candidates:
    - kind: uuid
      uuid: OLD-DEST-UUID
  mount_point: /mnt/backup
sources:
  - path: /
    name: rootfs
"#,
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert!(st.plan.is_some(), "plan must build: {:?}", st.plan_err);
        assert!(st.plan.as_ref().unwrap().destination.contains("OLD-DEST-UUID"));

        // Inject a picker with one fake partition carrying a new fs UUID.
        st.picker = Some(Pick {
            devices: vec![detect::BlockDev {
                name: "sde1".into(),
                disk: "sde".into(),
                size: 1 << 40,
                model: None,
                removable: true,
                is_disk: false,
                fs_uuid: Some("NEW-DEST-UUID".into()),
                fs_label: None,
                mounted_at: None,
                dm_holder: false,
            }],
            sel: 0,
            scroll: 0,
        });

        picker_stamp(&mut st);

        // 1) the in-memory profile must carry the new candidate
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(
            prof.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-DEST-UUID".into() }],
            "stamp must replace destination.candidates"
        );
        assert!(st.picker.is_none(), "stamp closes the picker");

        // 2) the plan must reflect the new destination
        let plan = st.plan.as_ref().expect("plan must still build after stamp");
        assert!(
            plan.destination.contains("NEW-DEST-UUID"),
            "plan destination must show the new candidate, got: {}",
            plan.destination
        );
        assert!(!plan.destination.contains("OLD-DEST-UUID"));

        // 3) the stamp must NOT have touched disk — file still has the old
        //    candidate, dirty is set, and the message says so.
        assert!(st.profile_dirty, "stamp must leave the profile dirty until `s`");
        let text = std::fs::read_to_string(&pp).unwrap();
        let reloaded: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            reloaded.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "OLD-DEST-UUID".into() }],
            "stamp must not auto-save; file must still carry the old candidate, got:\n{text}"
        );
        assert!(st.msg.contains("UNSAVED"), "stamp msg must say it is unsaved, got: {}", st.msg);
        assert!(st.msg.contains("press s to save"), "stamp msg must point at `s`, got: {}", st.msg);

        // 4) `s` commits the change to disk
        save_profile(&mut st);
        assert!(!st.profile_dirty, "successful save clears the dirty flag");
        let text = std::fs::read_to_string(&pp).unwrap();
        let reloaded: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            reloaded.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-DEST-UUID".into() }],
            "save must persist the stamped candidate, got:\n{text}"
        );

        // 5) an explicit `s` afterwards is a harmless no-op
        save_profile(&mut st);
        assert!(st.msg.contains("nothing to save"), "save with nothing dirty no-ops, got: {}", st.msg);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// If the profile file cannot be written (read-only fs, permissions),
    /// the stamped change must stay in memory, dirty must be set, and the
    /// message must say the save failed — the quit guard then protects it.
    /// (Stamp itself never touches disk; the failure surfaces on `s`.)
    #[test]
    fn stamp_then_failed_save_keeps_change_dirty() {
        let dir = std::env::temp_dir().join(format!("keel-tui-ro-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            r#"
name: ro-test
destination:
  candidates:
    - kind: uuid
      uuid: OLD-DEST-UUID
  mount_point: /mnt/backup
sources:
  - path: /home
    name: home
"#,
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load");
        st.picker = Some(Pick {
            devices: vec![detect::BlockDev {
                name: "sde1".into(),
                disk: "sde".into(),
                size: 0,
                model: None,
                removable: false,
                is_disk: false,
                fs_uuid: Some("NEW-DEST-UUID".into()),
                fs_label: None,
                mounted_at: None,
                dm_holder: false,
            }],
            sel: 0,
            scroll: 0,
        });

        picker_stamp(&mut st);

        // The stamp itself is in-memory only: dirty set, nothing on disk.
        assert!(st.profile_dirty, "stamp must leave the profile dirty");
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(
            prof.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-DEST-UUID".into() }]
        );

        // Make the save fail: replace the file with a directory — write()
        // to a dir path is EISDIR even for root (file perms are not, since
        // the test container runs as root). Then `s` tries to commit.
        std::fs::remove_file(&pp).unwrap();
        std::fs::create_dir(&pp).unwrap();
        save_profile(&mut st);

        // In-memory change survives; dirty stays set; msg reports the failure.
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(
            prof.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-DEST-UUID".into() }]
        );
        assert!(st.profile_dirty, "failed save must keep the profile dirty");
        assert!(st.msg.contains("save failed"), "msg must report the save failure, got: {}", st.msg);

        std::fs::remove_dir(&pp).ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Kyo's profile came from `keel suggest` — full of comments. A TUI save
    /// must replace ONLY the destination node: every comment and other
    /// field survives byte-for-byte, and no "saved from the TUI" header
    /// gets prepended.
    #[test]
    fn save_preserves_suggest_comments_outside_destination() {
        let dir = std::env::temp_dir().join(format!("keel-tui-cmt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"# keel profile — generated by `keel suggest` on TEST (2026-12-13).
# Secrets go into the env_file, NEVER into this file.

name: TEST
description: daily system backup

# where backups go
destination:
  # inner note that goes WITH the replaced node
  candidates:
  - kind: uuid
    uuid: OLD-UUID
  mount_point: /mnt/backup

# the stuff we back up
sources: []
retention:
  keep: 4
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load");
        st.picker = Some(Pick {
            devices: vec![detect::BlockDev {
                name: "sde1".into(),
                disk: "sde".into(),
                size: 0,
                model: None,
                removable: false,
                is_disk: false,
                fs_uuid: Some("NEW-UUID".into()),
                fs_label: None,
                mounted_at: None,
                dm_holder: false,
            }],
            sel: 0,
            scroll: 0,
        });
        picker_stamp(&mut st);
        // Stamp is in-memory only; `s` is what writes the file.
        save_profile(&mut st);

        let text = std::fs::read_to_string(&pp).unwrap();
        // Comments and other fields survive byte-for-byte…
        assert!(text.contains("# keel profile — generated by `keel suggest` on TEST"));
        assert!(text.contains("# Secrets go into the env_file"));
        assert!(text.contains("name: TEST"));
        assert!(text.contains("# where backups go"));
        assert!(text.contains("# the stuff we back up"));
        assert!(text.contains("sources: []"));
        assert!(text.contains("keep: 4"));
        // …the old UUID is replaced by the new one…
        assert!(!text.contains("OLD-UUID"));
        assert!(text.contains("uuid: NEW-UUID"));
        // …the replaced node's own inner comment goes with it…
        assert!(!text.contains("inner note that goes WITH"));
        // …and no re-serialization header is prepended.
        assert!(!text.contains("saved from the TUI"));
        // The file still parses and carries the change.
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(re.name, "TEST");
        assert_eq!(re.retention.keep, Some(4));
        assert_eq!(
            re.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "NEW-UUID".into() }]
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- #7a: run errors are surfaced, never dropped -----------------------

    /// Concatenate a rendered Line's text (for asserting on log content).
    fn line_text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// The core #7a bug: `plan::run` returned Err before emitting any event
    /// (e.g. the root check). The Err used to be dropped, leaving an EMPTY
    /// log under "run finished with errors ✘ — see log". Now the full
    /// context chain lands in the log, in red, and the status is FAILED.
    #[test]
    fn msg_style_tone_matches_run_outcome() {
        // #7b: status-message color tracks the run outcome.
        assert_eq!(msg_style(false, Some(false)).fg, Some(Color::Red));
        assert_eq!(msg_style(false, Some(true)).fg, Some(Color::Green));
        // running (or no run yet) stays plain bold.
        assert_eq!(msg_style(true, None).fg, Some(Color::Reset));
        assert_eq!(msg_style(false, None).fg, Some(Color::Reset));
        assert_eq!(msg_style(true, Some(true)).fg, Some(Color::Reset));
        // bold in every case.
        assert_eq!(msg_style(false, Some(false)).add_modifier, Modifier::BOLD);
    }

    /// #11: the elevated-run child protocol — every RunEvent variant must
    /// survive a JSON round trip (the TUI parses the child's stdout).
    #[test]
    fn run_event_json_roundtrips_every_variant() {
        let all = vec![
            RunEvent::Note("hello".into()),
            RunEvent::Destination("/dev/sdX1 → /mnt/backup".into()),
            RunEvent::DayDir("/backups/2026-12-13".into()),
            RunEvent::SourceStart {
                idx: 0,
                label: "rootfs".into(),
                engine: "btrfs-send".into(),
                out_rel: "rootfs.send".into(),
            },
            RunEvent::SourceTotal { idx: 0, total: Some(123) },
            RunEvent::SourceTotal { idx: 1, total: None },
            RunEvent::Progress { idx: 0, raw: 10, written: 5 },
            RunEvent::SourceOk { idx: 0, engine: "btrfs-send".into(), note: "stream done".into() },
            RunEvent::SourceFail { idx: 1, err: "boom".into() },
            // keel #9: SourceDone carries the actual bytes moved — the
            // round trip must preserve them (the elevated child's stdout is
            // the TUI's only view of the run).
            RunEvent::SourceDone { idx: 0, raw: 1234, written: 567 },
            RunEvent::Manifest("manifest.yaml".into()),
            RunEvent::Retained("kept 7 days".into()),
            RunEvent::Done,
        ];
        for e in &all {
            let s = serde_json::to_string(e).unwrap();
            let back: RunEvent = serde_json::from_str(&s).unwrap();
            assert_eq!(&back, e, "round trip failed for {s}");
        }
    }

    #[test]
    fn parse_run_event_accepts_protocol_lines_and_rejects_garbage() {
        assert!(parse_run_event("{\"Note\":\"x\"}").is_ok());
        assert!(parse_run_event("\"Done\"").is_ok()); // unit-variant form
        assert!(parse_run_event(
            "{\"Progress\":{\"idx\":0,\"raw\":5,\"written\":2}}"
        )
        .is_ok());
        assert!(parse_run_event("not json").is_err());
        assert!(parse_run_event("").is_err());
        assert!(parse_run_event("{\"Nope\":1}").is_err()); // unknown variant
    }

    #[test]
    fn finish_run_err_before_first_event_lands_in_the_log() {
        let mut st = State::new(None);
        assert!(st.events.is_empty());
        let err: anyhow::Result<()> =
            Err(anyhow!("keel needs root").context("destination mount failed"));

        finish_run(&mut st, &err);

        assert!(!st.events.is_empty(), "the Err must not vanish — log must not stay empty");
        let last = st.events.last().unwrap();
        let text = line_text(last);
        assert!(text.contains("run failed"), "got: {text}");
        // Full anyhow context chain, not just the outer message.
        assert!(text.contains("destination mount failed"), "context lost: {text}");
        assert!(text.contains("keel needs root"), "cause lost: {text}");
        // Line::styled carries the style on the Line itself (ratatui 0.29),
        // not on its spans.
        assert_eq!(
            last.style.fg,
            Some(ratatui::style::Color::Red),
            "the error line must be red"
        );
        assert_eq!(st.run_done, Some(false), "a failed run is FAILED, not DONE");
        assert!(st.msg.contains("errors"), "status msg must say errors, got: {}", st.msg);
        assert!(!st.running, "running must clear");
    }

    /// `plan::run` emits `Done` BEFORE it bails on failed sources. Done sets
    /// run_done=true, so without the Err override the status bar would say
    /// DONE and the message ✔ over a run that actually failed. Err wins.
    #[test]
    fn finish_run_err_overrides_a_preceding_done_event() {
        let mut st = State::new(None);
        // Simulate apply_event having already seen RunEvent::Done.
        st.run_done = Some(true);
        st.events.push(Line::from("   ✔ run complete"));

        let err: anyhow::Result<()> =
            Err(anyhow!("one or more sources have no successful method"));
        finish_run(&mut st, &err);

        assert_eq!(st.run_done, Some(false), "Err must override the Done flag");
        let text = line_text(st.events.last().unwrap());
        assert!(text.contains("run failed"), "got: {text}");
        assert!(st.msg.contains("errors"), "msg must be the ✘ variant, got: {}", st.msg);
    }

    /// A clean run (Done seen, Ok) stays DONE / ✔ — the fix must not turn
    /// successes into failures.
    #[test]
    fn finish_run_ok_after_done_stays_done() {
        let mut st = State::new(None);
        st.run_done = Some(true);
        let ok: anyhow::Result<()> = Ok(());
        finish_run(&mut st, &ok);
        assert_eq!(st.run_done, Some(true));
        assert!(st.msg.contains("✔"), "got: {}", st.msg);
    }

    /// Defensive: Ok with no Done event at all (early-return path) still
    /// resolves to DONE rather than staying unset.
    #[test]
    fn finish_run_ok_without_done_resolves_to_done() {
        let mut st = State::new(None);
        assert_eq!(st.run_done, None);
        let ok: anyhow::Result<()> = Ok(());
        finish_run(&mut st, &ok);
        assert_eq!(st.run_done, Some(true));
        assert!(st.msg.contains("✔"), "got: {}", st.msg);
    }

    /// Onboarding (#14) end-to-end: no profile → seed from detection →
    /// stamp a destination → `s` asks for a name (save-ask, Kyo 2026-12-14)
    /// → the named save writes it. The saved file must carry the suggested
    /// YAML's comments (targeted edit on the seeded text, not a lossy
    /// re-serialize) and the new destination. The named target lives in a
    /// nested temp dir that does NOT exist yet, so the parent-dir creation
    /// is exercised; the original seed target is never written.
    #[test]
    fn onboarding_seed_stamp_save_preserves_suggest_comments() {
        let dir = std::env::temp_dir().join(format!("keel-tui-onboard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Target lives in a not-yet-created subdir — save must mkdir -p it.
        let pp = dir.join("nested").join("keel").join("profile.yaml");

        // Start from a State with no profile (a missing explicit ref loads
        // nothing; onboarding seeds from here).
        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_none(), "must start with no profile");

        seed_suggested_into(&mut st, pp.clone());
        assert!(st.profile.is_some(), "seed must load a profile: {:?}", st.profile_err);
        assert!(st.seeded.is_some(), "seed must remember the verbatim suggested YAML");
        assert!(st.profile_dirty, "a seeded profile is unsaved until `s`");
        assert!(st.msg.contains("seeded"), "msg must say seeded, got: {}", st.msg);
        // Nothing on disk yet — the seed is in memory only.
        assert!(!pp.exists(), "seeding must NOT write to disk");

        // Stamp a destination (the #5b picker path) — in memory only.
        st.profile
            .as_mut()
            .unwrap()
            .1
            .destination
            .candidates = vec![DestinationCandidate::Uuid { uuid: "ONBOARD-UUID".into() }];
        assert!(!pp.exists(), "stamping must NOT write to disk");

        // `s` on a never-on-disk profile asks for a name first (Kyo,
        // 2026-12-14) — nothing is written until the name is given.
        assert!(st.needs_name, "a seeded profile has never been on disk");
        save_profile(&mut st);
        assert!(st.name_prompt.is_some(), "saving a brand-new profile must ask for a name");
        assert_eq!(st.name_prompt.as_ref().unwrap().purpose, NamePurpose::SaveAs);
        assert!(!pp.exists(), "the ask must NOT write to the original target");
        assert!(st.profile_dirty, "the ask must not clear dirty");

        // Name it — the nested target keeps the mkdir -p coverage.
        let named = dir.join("profiles").join("nested").join("onboard.yaml");
        save_profile_named(&mut st, named.clone());
        assert!(st.name_prompt.is_none(), "a successful save closes the prompt");
        assert!(!st.needs_name, "a named save clears the ask");
        assert!(!st.profile_dirty, "save clears dirty");
        assert!(!pp.exists(), "the unnamed original target must never be written");
        assert!(named.is_file(), "save must create the file (and parent dirs)");
        let text = std::fs::read_to_string(&named).unwrap();
        let reloaded: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(
            reloaded.destination.candidates,
            vec![DestinationCandidate::Uuid { uuid: "ONBOARD-UUID".into() }],
            "save must persist the stamped candidate, got:\n{text}"
        );
        // The suggest comments survived (targeted edit on the seeded text).
        assert!(
            text.contains("generated by `keel suggest`"),
            "suggest comments must survive the save, got:\n{text}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Seeding must never clobber an already-loaded profile — it refuses and
    /// says so, leaving the loaded profile untouched.
    #[test]
    fn seed_suggested_refuses_to_clobber_loaded_profile() {
        let dir = std::env::temp_dir().join(format!("keel-tui-onboard-clobber-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            "name: keepme\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n",
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load");
        let name_before = st.profile.as_ref().unwrap().1.name.clone();

        seed_suggested_into(&mut st, pp.clone());
        assert_eq!(
            st.profile.as_ref().unwrap().1.name, name_before,
            "seed must not replace an already-loaded profile"
        );
        assert!(st.seeded.is_none(), "a refused seed must not set the seeded text");
        assert!(
            st.msg.contains("already loaded"),
            "msg must explain the refusal, got: {}", st.msg
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Plan-tab checkbox (Kyo 2026-12-14, replaces the #14 remove-on-space):
    /// toggling the source under the cursor flips its `active` flag in the
    /// in-memory profile and rebuilds the plan — the source MOVES from
    /// `items` to `skipped` but STAYS in the profile — and marks dirty,
    /// WITHOUT touching disk until `s`.
    #[test]
    fn toggle_active_source_flips_flag_and_rebuilds_plan() {
        let dir = std::env::temp_dir().join(format!("keel-tui-srcsel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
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

        // Toggle the second source (etc) off.
        st.plan_sel = 1;
        toggle_active_source(&mut st);

        // The source STAYS in the profile — only the flag flips.
        let prof = st.profile.as_ref().unwrap().1.clone();
        assert_eq!(prof.sources.len(), 2, "toggle must NOT remove the source");
        assert!(prof.sources[0].active(), "first source stays active");
        assert!(!prof.sources[1].active(), "second source must flip to inactive");

        // The plan moves it to `skipped`; the row (and the cursor) stays.
        let plan = st.plan.as_ref().unwrap();
        assert_eq!(plan.items.len(), 1, "plan must rebuild to one active item");
        assert_eq!(plan.skipped.len(), 1, "inactive source lands in skipped");
        assert_eq!(plan.skipped[0].idx, 1, "skipped carries the source idx");
        assert_eq!(st.plan_sel, 1, "cursor stays on the row — it still exists");
        assert!(st.profile_dirty, "toggle must mark dirty");
        assert!(st.touched.contains("sources"), "toggle must mark sources");
        assert!(st.msg.contains("deactivated"), "msg must confirm, got: {}", st.msg);

        // Nothing on disk yet — the flag is in-memory until `s`.
        let text = std::fs::read_to_string(&pp).unwrap();
        assert!(!text.contains("active"), "toggle must NOT touch disk before s, got:\n{text}");

        // `s` persists the flag.
        save_profile(&mut st);
        let on_disk: profile::Profile =
            serde_yaml::from_str(&std::fs::read_to_string(&pp).unwrap()).unwrap();
        assert_eq!(on_disk.sources.len(), 2, "save keeps both sources");
        assert!(on_disk.sources[0].active());
        assert!(!on_disk.sources[1].active(), "save must persist active: false");
        assert!(!st.profile_dirty, "save clears dirty");

        // Toggle again → back into the plan.
        toggle_active_source(&mut st);
        let plan = st.plan.as_ref().unwrap();
        assert_eq!(plan.items.len(), 2, "re-activation returns it to items");
        assert!(plan.skipped.is_empty(), "nothing skipped after re-activation");
        assert!(st.profile.as_ref().unwrap().1.sources[1].active());

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Profile switcher (#18): enumerate the profiles under a config dir, and
    /// switching loads a different file — the loaded profile, `active_ref`
    /// and the save target all follow the switch. Uses `list_available_in`
    /// (an explicit dir) so it never depends on the real `$HOME`.
    #[test]
    fn switcher_lists_profiles_and_switches_active_one() {
        let dir = std::env::temp_dir().join(format!("keel-tui-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let keel_dir = dir.join(".config").join("keel");
        std::fs::create_dir_all(keel_dir.join("profiles")).unwrap();

        let prof_yaml = |name: &str| {
            format!(
                "name: {name}\ndestination:\n  candidates:\n    - kind: uuid\n      uuid: UUID-{name}\n  mount_point: /mnt/backup\nsources:\n  - path: /\n    name: rootfs\n"
            )
        };
        std::fs::write(keel_dir.join("profile.yaml"), prof_yaml("default")).unwrap();
        std::fs::write(keel_dir.join("profiles/alpha.yaml"), prof_yaml("alpha")).unwrap();
        std::fs::write(keel_dir.join("profiles/beta.yaml"), prof_yaml("beta")).unwrap();

        // 1) Enumeration: default first, then named profiles sorted by name.
        let entries = profile::list_available_in(&keel_dir);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["default", "alpha", "beta"]);
        assert!(entries[0].is_default);
        assert!(!entries[1].is_default && !entries[2].is_default);

        // 2) Load alpha, then switch to beta.
        let alpha = keel_dir.join("profiles/alpha.yaml");
        let beta = keel_dir.join("profiles/beta.yaml");
        let mut st = State::new(Some(alpha.display().to_string()));
        assert!(st.profile.is_some(), "alpha must load: {:?}", st.profile_err);
        assert_eq!(st.profile.as_ref().unwrap().0, alpha);

        st.switcher = Some(Switch {
            entries: profile::list_available_in(&keel_dir),
            sel: 2, // beta
            scroll: 0,
        });
        switch_to_profile(&mut st);

        assert!(st.switcher.is_none(), "switch closes the switcher");
        assert_eq!(st.profile.as_ref().unwrap().0, beta, "switch must load beta's file");
        assert_eq!(
            st.active_ref,
            Some(beta.to_string_lossy().into_owned()),
            "active_ref must follow the switch"
        );
        assert!(!st.profile_dirty, "a clean switch leaves nothing dirty");
        assert!(st.plan.is_some(), "plan must rebuild for beta: {:?}", st.plan_err);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Name validation for the new-profile prompt (#18): trim, single path
    /// component, ASCII alphanumerics + `-` `_` `.` only, no `..`.
    #[test]
    fn valid_profile_name_rules() {
        assert_eq!(valid_profile_name("work").unwrap(), "work");
        assert_eq!(valid_profile_name("  laptop-01  ").unwrap(), "laptop-01", "must trim");
        assert_eq!(valid_profile_name("a_b.c-1").unwrap(), "a_b.c-1");
        assert_eq!(valid_profile_name("9").unwrap(), "9");
        assert!(valid_profile_name("").is_err(), "empty must fail");
        assert!(valid_profile_name("   ").is_err(), "whitespace-only must fail");
        assert!(valid_profile_name(".").is_err(), "a lone dot must fail");
        assert!(valid_profile_name("..").is_err(), "dotdot must fail");
        assert!(valid_profile_name("a..b").is_err(), "dotdot anywhere must fail");
        assert!(valid_profile_name("a/b").is_err(), "path separators must fail");
        assert!(valid_profile_name("a\\b").is_err(), "backslash must fail");
        assert!(valid_profile_name("wörk").is_err(), "non-ASCII must fail");
        assert!(valid_profile_name("with space").is_err(), "spaces must fail");
    }

    /// New named profile (#18) end-to-end: type a name → seed from detection
    /// under the given target → `active_ref` + save target follow, dirty
    /// until `s`, prompt closed, nothing on disk. Refusals (existing file,
    /// dirty profile) keep the prompt open. Explicit temp target — no
    /// `$HOME` dependence.
    #[test]
    fn create_profile_named_seeds_and_switches() {
        let dir = std::env::temp_dir().join(format!("keel-tui-newprof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("profiles").join("work.yaml");

        // Clean start, no profile loaded (a missing ref loads nothing).
        let mut st = State::new(Some(dir.join("missing.yaml").display().to_string()));
        assert!(st.profile.is_none(), "must start with no profile");

        // Happy path: seed under `work`; the prompt closes on success.
        st.name_prompt = Some(NamePrompt {
            title: "new profile".into(),
            chars: "work".chars().collect(),
            cursor: 4,
            purpose: NamePurpose::NewProfile,
        });
        create_profile_named(&mut st, "work", target.clone());

        assert!(st.name_prompt.is_none(), "success must close the prompt");
        assert_eq!(st.profile.as_ref().unwrap().0, target, "profile must target the new file");
        assert_eq!(
            st.active_ref,
            Some(target.to_string_lossy().into_owned()),
            "active_ref must follow the new profile"
        );
        assert!(st.profile_dirty, "seeded profile is unsaved until s");
        assert!(!target.exists(), "creation must NOT write to disk");
        assert!(st.msg.contains("seeded"), "msg must say seeded, got: {}", st.msg);
        assert!(st.seeded.is_some(), "the seeded YAML must be remembered for the save");
        assert!(!st.needs_name, "the n flow named it up front — `s` must not re-ask");

        // `s` commits it (save_profile mkdir -p's the profiles/ dir).
        save_profile(&mut st);
        assert!(target.is_file(), "s must create the file (and parent dirs)");
        assert!(!st.profile_dirty, "save clears dirty");

        // Refusal 1: the name is taken — prompt stays open.
        st.name_prompt = Some(NamePrompt {
            title: "new profile".into(),
            chars: vec![],
            cursor: 0,
            purpose: NamePurpose::NewProfile,
        });
        create_profile_named(&mut st, "work", target.clone());
        assert!(st.name_prompt.is_some(), "refusal must keep the prompt open");
        assert!(st.msg.contains("already exists"), "got: {}", st.msg);

        // Refusal 2: dirty profile — prompt stays open, nothing written.
        st.profile_dirty = true;
        let other = dir.join("profiles").join("other.yaml");
        create_profile_named(&mut st, "other", other.clone());
        assert!(st.name_prompt.is_some(), "dirty refusal must keep the prompt open");
        assert!(st.msg.contains("save (s) or discard"), "got: {}", st.msg);
        assert!(!other.exists(), "a refused create must not write");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Save-ask (#18, Kyo 2026-12-14): a profile that has never been on disk
    /// (seeded from detection) must be named before `s` writes it — the ask
    /// opens, nothing is written, a taken name is refused (prompt stays
    /// open, no retarget), and the chosen name retargets + writes under
    /// profiles/. A later `s` on the now-clean profile never re-asks.
    #[test]
    fn save_new_profile_asks_name_and_refuses_taken() {
        let dir = std::env::temp_dir().join(format!("keel-tui-saveas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("missing.yaml");

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_none(), "must start with no profile");
        seed_suggested_into(&mut st, pp.clone());
        assert!(st.needs_name, "a seeded profile has never been on disk — it needs a name");

        // `s` opens the ask instead of writing.
        save_profile(&mut st);
        assert!(st.name_prompt.is_some(), "s must ask for a name");
        assert_eq!(st.name_prompt.as_ref().unwrap().purpose, NamePurpose::SaveAs);
        assert!(!pp.exists(), "the ask must not write the original target");
        assert!(st.profile_dirty, "the ask must not clear dirty");

        // A taken name is refused — the prompt stays open for a retry.
        let taken = dir.join("profiles").join("taken.yaml");
        std::fs::create_dir_all(taken.parent().unwrap()).unwrap();
        std::fs::write(&taken, "name: taken\n").unwrap();
        save_profile_named(&mut st, taken.clone());
        assert!(st.name_prompt.is_some(), "a refused save keeps the prompt open");
        assert!(st.msg.contains("already exists"), "got: {}", st.msg);
        assert_eq!(st.profile.as_ref().unwrap().0, pp, "a refused save must not retarget");

        // A free name retargets, writes, and clears the ask.
        let free = dir.join("profiles").join("fresh").join("ok.yaml");
        save_profile_named(&mut st, free.clone());
        assert!(st.name_prompt.is_none(), "success closes the prompt");
        assert!(!st.needs_name, "a named save clears needs_name");
        assert!(!st.profile_dirty, "save clears dirty");
        assert!(free.is_file(), "the named target must be written");
        assert!(!pp.exists(), "the original target must never be written");
        assert_eq!(st.profile.as_ref().unwrap().0, free, "the profile must follow the new target");
        assert_eq!(
            st.active_ref,
            Some(free.to_string_lossy().into_owned()),
            "active_ref must follow the new target"
        );

        // Name sync (Kyo, 2026-12-14): the file name (without extension)
        // becomes the profile's internal name — the seeded detection name
        // is replaced on the save-ask path.
        let saved: profile::Profile =
            serde_yaml::from_str(&std::fs::read_to_string(&free).unwrap()).unwrap();
        assert_eq!(saved.name, "ok", "the save-ask name must sync into the profile");

        // A later `s` on the now-clean profile is a no-op, not a re-ask.
        save_profile(&mut st);
        assert!(st.name_prompt.is_none(), "a clean profile must never re-ask");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Name sync (Kyo, 2026-12-14): a brand-new profile's internal `name`
    /// follows the file name (without extension) — unless the settings editor
    /// set a name explicitly. The `n` flow syncs up front; the save-ask path
    /// syncs at save time (covered in the ask test); an editor-set name
    /// outranks both; reload() clears the flag.
    #[test]
    fn new_profile_name_syncs_to_file_unless_set_in_editor() {
        let dir = std::env::temp_dir().join(format!("keel-tui-namesync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // --- The `n` flow: the typed name becomes the profile's name -------
        let mut st = State::new(Some(dir.join("missing.yaml").display().to_string()));
        assert!(st.profile.is_none());
        let target = dir.join("profiles").join("syncme.yaml");
        st.name_prompt = Some(NamePrompt {
            title: "new profile".into(),
            chars: "syncme".chars().collect(),
            cursor: 6,
            purpose: NamePurpose::NewProfile,
        });
        create_profile_named(&mut st, "syncme", target.clone());
        assert_eq!(
            st.profile.as_ref().unwrap().1.name,
            "syncme",
            "the typed name must sync immediately"
        );
        assert!(
            st.touched.contains("name"),
            "the sync must mark the name node for the targeted save"
        );
        save_profile(&mut st);
        let text = std::fs::read_to_string(&target).unwrap();
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(re.name, "syncme", "the file must carry the synced name, got:\n{text}");

        // --- The editor outranks the sync ----------------------------------
        let pp2 = dir.join("missing2.yaml");
        let mut st2 = State::new(Some(pp2.display().to_string()));
        seed_suggested_into(&mut st2, pp2.clone());
        assert!(st2.needs_name);
        open_field_editor(&mut st2);
        let fields = visible_fields(&st2.profile.as_ref().unwrap().1);
        let nidx = fields.iter().position(|f| f.id == FieldId::Name).unwrap();
        st2.field_editor.as_mut().unwrap().sel = nidx;
        st2.field_editor.as_mut().unwrap().editing = Some(FieldId::Name);
        st2.field_editor.as_mut().unwrap().chars = "My Custom Name".chars().collect();
        st2.field_editor.as_mut().unwrap().cursor = "My Custom Name".chars().count();
        apply_field_edit(&mut st2);
        assert!(st2.name_set_in_editor, "applying the name field must set the flag");
        let target2 = dir.join("profiles").join("other.yaml");
        save_profile_named(&mut st2, target2.clone());
        let text2 = std::fs::read_to_string(&target2).unwrap();
        let re2: profile::Profile = serde_yaml::from_str(&text2).unwrap();
        assert_eq!(
            re2.name, "My Custom Name",
            "an editor-set name must survive the save-ask sync, got:\n{text2}"
        );

        // --- reload() clears the flag (the name belonged to the old profile)
        st2.reload();
        assert!(!st2.name_set_in_editor, "reload must clear the editor-set name flag");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Inc 4a: targeted saves rewrite EXACTLY the touched nodes. A
    /// sources-only edit (source active-toggle) must leave the destination
    /// node — including its inner comments and formatting — byte-identical;
    /// the old always-replace-destination behavior normalized (and ate) it
    /// on every save. The rewritten node loses its own inner comments by
    /// design.
    #[test]
    fn save_rewrites_only_touched_nodes() {
        let dir = std::env::temp_dir().join(format!("keel-tui-touched-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"# keel profile — generated by `keel suggest` on TEST.

name: TEST
destination:
  # destination inner note — must survive a sources-only save
  candidates:
  - kind: uuid
    uuid: DEST-UUID
  mount_point: /mnt/backup
sources:
  # sources inner note — goes with the rewritten node
  - path: /
    name: rootfs
  - path: /etc
    name: etc
retention:
  keep: 4
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.plan.as_ref().unwrap().items.len(), 2);

        // Toggle the second source (/etc) off → only `sources` is touched.
        st.plan_sel = 1;
        toggle_active_source(&mut st);
        assert!(st.touched.contains("sources"), "toggle must mark sources");
        assert!(!st.touched.contains("destination"), "a source toggle must not mark destination");

        save_profile(&mut st);
        assert!(st.touched.is_empty(), "a successful save clears the touched set");

        let text = std::fs::read_to_string(&pp).unwrap();
        // The rewritten node loses its own inner comment…
        assert!(
            !text.contains("sources inner note"),
            "the rewritten node's comment goes with it, got:\n{text}"
        );
        // …but the UNTOUCHED destination keeps its comment + exact formatting…
        assert!(
            text.contains("destination inner note"),
            "untouched node's comment must survive, got:\n{text}"
        );
        assert!(text.contains("uuid: DEST-UUID"));
        assert!(text.contains("mount_point: /mnt/backup"));
        // …and so does everything else around the nodes.
        assert!(text.contains("# keel profile — generated by `keel suggest` on TEST."));
        assert!(text.contains("keep: 4"));
        // The source STAYS (checkbox, not removal) — only the flag lands.
        assert!(text.contains("/etc"), "the toggled source must stay, got:\n{text}");
        assert!(text.contains("active: false"), "the flag must be persisted, got:\n{text}");
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(re.sources.len(), 2, "both sources on disk");
        assert!(!re.sources[1].active(), "the second source is inactive on disk");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The full 2026-12-14 repro: a profile the TUI saved earlier carries
    /// serde_yaml-style COLUMN-0 sequences (what a whole-document
    /// re-serialization writes). Toggling a checkbox and saving used to
    /// DUPLICATE the whole `sources:` list — the old copy survived the
    /// targeted replace because the block scan stopped at its first
    /// column-0 line — and the file stopped parsing.
    #[test]
    fn save_over_column0_sources_does_not_duplicate() {
        let dir = std::env::temp_dir().join(format!("keel-tui-col0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        // Column-0 style, exactly like a previous fallback save wrote it.
        std::fs::write(
            &pp,
            "name: col0\n# kept note\ndestination:\n  mount_point: /mnt/backup\nsources:\n- kind: tree\n  path: /\n  name: root\n- kind: tree\n  path: /etc\n  name: etc\nretention:\n  keep: 4\n",
        )
        .unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.plan.as_ref().unwrap().items.len(), 2);

        // Toggle the second source off, then save.
        st.plan_sel = 1;
        toggle_active_source(&mut st);
        save_profile(&mut st);

        let text = std::fs::read_to_string(&pp).unwrap();
        let re: profile::Profile = serde_yaml::from_str(&text)
            .unwrap_or_else(|e| panic!("saved file must parse, got:\n{text}\n{e}"));
        assert_eq!(re.sources.len(), 2, "the sources list must not duplicate, got:\n{text}");
        assert!(re.sources[0].active());
        assert!(!re.sources[1].active(), "the toggle must be persisted");
        // Neighbors survive byte-for-byte; no column-0 sequence items remain.
        assert!(text.contains("# kept note"));
        assert!(text.contains("keep: 4"));
        assert!(
            !text.lines().any(|l| l.starts_with("- ")), 
            "no column-0 sequence items may remain, got:\n{text}"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- #18 Inc 4b: settings field editor -------------------------------

    /// The editor applies + validates + saves a targeted edit: change
    /// `zstd_level` to 9 through it, an out-of-range value is refused with
    /// the input staying open, and `s` writes the touched `engines` node —
    /// the comment above the node and the sibling `zstd_threads` survive.
    #[test]
    fn field_editor_applies_validates_and_saves_targeted() {
        let dir = std::env::temp_dir().join(format!("keel-tui-fielddedit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"# keel profile — generated by `keel suggest` on TEST.

name: TEST
# engines note — sits ABOVE the node, must survive a targeted engines save
engines:
  zstd_level: 6
  zstd_threads: 2
destination:
  mount_point: /mnt/backup
sources:
  - path: /
    name: rootfs
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.profile.as_ref().unwrap().1.engines.zstd_level, 6);

        // Open the editor and move the selection onto zstd_level.
        open_field_editor(&mut st);
        assert!(st.field_editor.is_some(), "editor must open with a profile loaded");
        let fields = visible_fields(&st.profile.as_ref().unwrap().1);
        let zidx = fields.iter().position(|f| f.id == FieldId::ZstdLevel).unwrap();
        st.field_editor.as_mut().unwrap().sel = zidx;

        // Enter on the field → edit mode; type "9" and apply.
        st.field_editor.as_mut().unwrap().editing = Some(FieldId::ZstdLevel);
        st.field_editor.as_mut().unwrap().chars = "9".chars().collect();
        st.field_editor.as_mut().unwrap().cursor = 1;
        apply_field_edit(&mut st);
        assert_eq!(st.profile.as_ref().unwrap().1.engines.zstd_level, 9);
        assert!(st.touched.contains("engines"), "an engines edit must mark engines");
        assert!(st.profile_dirty, "an applied edit marks the profile dirty");
        assert!(st.field_editor.as_ref().unwrap().editing.is_none(), "a successful apply closes the input");

        // An invalid value is refused: the message explains the range, the
        // value is unchanged and the input stays open.
        st.field_editor.as_mut().unwrap().editing = Some(FieldId::ZstdLevel);
        st.field_editor.as_mut().unwrap().chars = "0".chars().collect();
        st.field_editor.as_mut().unwrap().cursor = 1;
        apply_field_edit(&mut st);
        assert!(st.msg.contains("1..=22"), "refusal must explain the range, got: {}", st.msg);
        assert_eq!(st.profile.as_ref().unwrap().1.engines.zstd_level, 9, "a refused edit changes nothing");
        assert!(st.field_editor.as_ref().unwrap().editing.is_some(), "a refused edit keeps the input open");

        // Close the editor and save — targeted engines replacement.
        st.field_editor = None;
        save_profile(&mut st);
        let text = std::fs::read_to_string(&pp).unwrap();
        assert!(text.contains("zstd_level: 9"), "the new level is on disk, got:\n{text}");
        assert!(text.contains("name: TEST"));
        assert!(text.contains("# engines note"), "the comment above the node survives, got:\n{text}");
        assert!(text.contains("generated by `keel suggest`"), "the suggest header survives, got:\n{text}");
        assert!(!text.contains("saved from the TUI"), "no re-serialization header on a targeted save");
        // zstd_threads (the sibling field inside the rewritten node) survives.
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(re.engines.zstd_level, 9);
        assert_eq!(re.engines.zstd_threads, Some(2), "the sibling field survives the node rewrite");
        assert_eq!(re.name, "TEST");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The borg fields appear once borg is in play: a `methods.borg` block
    /// exists, or any source selects the borg method (Inc 4d-fix — selecting
    /// borg with no block used to dead-end: fields hidden AND the plan
    /// refused to rebuild; Kyo, 2026-12-14).
    #[test]
    fn field_editor_borg_fields_appear_only_with_borg_method() {
        let no_borg: profile::Profile = serde_yaml::from_str(
            "name: T\ndestination:\n  mount_point: /mnt/backup\n",
        )
        .unwrap();
        let with_borg: profile::Profile = serde_yaml::from_str(
            "name: T\ndestination:\n  mount_point: /mnt/backup\nmethods:\n  borg:\n    repo: /mnt/backup/borg\n    passphrase_file: /home/kyo/bp.txt\n",
        )
        .unwrap();
        let borg_source: profile::Profile = serde_yaml::from_str(
            "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n    methods: [borg]\n",
        )
        .unwrap();

        // No borg anywhere → the six borg fields are hidden (9 of 15 left).
        let f1 = visible_fields(&no_borg);
        assert!(!f1.iter().any(|f| f.section == "methods.borg"), "no borg fields without a borg method");
        assert_eq!(f1.len(), 9, "15 fields minus the 6 borg ones");

        // With a block → all fifteen are visible, including the six borg fields.
        let f2 = visible_fields(&with_borg);
        assert_eq!(f2.len(), 15);
        for id in [
            FieldId::BorgRepo,
            FieldId::BorgPassphraseFile,
            FieldId::BorgCompression,
            FieldId::BorgKeepDaily,
            FieldId::BorgKeepWeekly,
            FieldId::BorgKeepMonthly,
        ] {
            assert!(f2.iter().any(|f| f.id == id), "borg field {id:?} must be visible with a borg method");
        }

        // A source selecting borg (no block yet) → visible too: the fields
        // double as the creation flow.
        let f3 = visible_fields(&borg_source);
        assert_eq!(f3.len(), 15, "a borg-selecting source reveals the fields");
    }

    /// Borg staging (Inc 4d-fix): with no live block, edits land in the
    /// editor's stage; repo + passphrase_file together materialise the
    /// block (optional settings at their YAML defaults). Staging-only
    /// edits report "profile unchanged"; later edits hit the live block.
    #[test]
    fn borg_staging_materialises_block() {
        let mut prof: profile::Profile = serde_yaml::from_str(
            "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n    methods: [borg]\n",
        )
        .unwrap();
        assert!(prof.methods.borg.is_none());
        let mut stage: Option<profile::BorgMethod> = None;

        // repo alone → staged, profile untouched, defaults visible.
        let changed = field_apply(FieldId::BorgRepo, &mut prof, "/mnt/backup/borg", &mut stage).unwrap();
        assert!(!changed, "a stage-only edit changes no profile");
        assert!(prof.methods.borg.is_none());
        assert_eq!(stage.as_ref().unwrap().repo, PathBuf::from("/mnt/backup/borg"));
        assert_eq!(field_value(FieldId::BorgRepo, &prof, stage.as_ref()), "/mnt/backup/borg");
        assert_eq!(field_value(FieldId::BorgCompression, &prof, stage.as_ref()), "zstd,6");
        assert_eq!(field_value(FieldId::BorgKeepDaily, &prof, stage.as_ref()), "2");
        assert_eq!(field_value(FieldId::BorgKeepWeekly, &prof, stage.as_ref()), "4");
        assert_eq!(field_value(FieldId::BorgKeepMonthly, &prof, stage.as_ref()), "12");

        // passphrase_file completes the pair → block materialises.
        let changed = field_apply(FieldId::BorgPassphraseFile, &mut prof, "/home/kyo/bp.txt", &mut stage).unwrap();
        assert!(changed);
        let b = prof.methods.borg.as_ref().unwrap();
        assert_eq!(b.repo, PathBuf::from("/mnt/backup/borg"));
        assert_eq!(b.passphrase_file, PathBuf::from("/home/kyo/bp.txt"));
        assert_eq!(b.compression, "zstd,6");
        assert_eq!((b.keep_daily, b.keep_weekly, b.keep_monthly), (2, 4, 12));
        assert!(stage.is_none(), "the stage is consumed on materialisation");

        // Later edits hit the live block, not the (empty) stage.
        field_apply(FieldId::BorgKeepDaily, &mut prof, "5", &mut stage).unwrap();
        assert_eq!(prof.methods.borg.as_ref().unwrap().keep_daily, 5);
        assert!(stage.is_none());

        // Roundtrip: the materialised block serialises + reparses.
        let y = serde_yaml::to_string(&prof).unwrap();
        let back: profile::Profile = serde_yaml::from_str(&y).unwrap();
        assert_eq!(back.methods.borg.as_ref().unwrap().repo, PathBuf::from("/mnt/backup/borg"));

        // Required fields still refuse empty — with and without a block.
        let mut stage2: Option<profile::BorgMethod> = None;
        assert!(field_apply(FieldId::BorgRepo, &mut prof, "", &mut stage2).is_err(), "empty repo refused");
        let mut bare: profile::Profile = serde_yaml::from_str(
            "name: T\ndestination:\n  mount_point: /mnt/backup\n",
        )
        .unwrap();
        assert!(field_apply(FieldId::BorgPassphraseFile, &mut bare, "  ", &mut stage2).is_err(), "blank passphrase_file refused");
        assert!(stage2.is_none(), "a refused edit stages nothing");
    }

    /// Kyo's exact dead-end (2026-12-14): a source selects borg, the plan
    /// refuses ("no methods.borg block"), the editor used to offer no way
    /// out. Now the fields appear, repo + passphrase_file materialise the
    /// block, the plan error is gone, and a targeted save writes it.
    #[test]
    fn borg_config_dead_end_fixed_end_to_end() {
        let dir = std::env::temp_dir().join(format!("keel-tui-4d-borg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n    methods: [borg]\n",
        )
        .unwrap();
        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        // The plan refuses: borg without a config block (Kyo's error).
        let err = st.plan_err.as_deref().unwrap_or_default();
        assert!(err.contains("methods.borg"), "expected the no-block error, got: {err:?}");

        open_field_editor(&mut st);
        // The borg fields are visible (a source selects borg).
        let fields = visible_fields(&st.profile.as_ref().unwrap().1);
        assert_eq!(fields.len(), 15);

        // Edit repo → staged only: no dirty, no touched, no plan churn.
        let ridx = fields.iter().position(|f| f.id == FieldId::BorgRepo).unwrap();
        st.field_editor.as_mut().unwrap().sel = ridx;
        st.field_editor.as_mut().unwrap().editing = Some(FieldId::BorgRepo);
        st.field_editor.as_mut().unwrap().chars = "/mnt/backup/borg".chars().collect();
        apply_field_edit(&mut st);
        assert!(!st.profile_dirty, "staging-only must not dirty the profile");
        assert!(st.touched.is_empty(), "staging-only touches no node");
        assert!(st.msg.contains("staged"), "got: {}", st.msg);
        assert!(st.profile.as_ref().unwrap().1.methods.borg.is_none());

        // Edit passphrase_file → block materialises: dirty + methods
        // touched, and the plan error no longer mentions methods.borg.
        st.field_editor.as_mut().unwrap().editing = Some(FieldId::BorgPassphraseFile);
        st.field_editor.as_mut().unwrap().chars = "/home/kyo/bp.txt".chars().collect();
        apply_field_edit(&mut st);
        assert!(st.profile_dirty);
        assert!(st.touched.contains("methods"), "the methods node is touched, got: {:?}", st.touched);
        let err2 = st.plan_err.as_deref().unwrap_or("").to_string();
        assert!(!err2.contains("methods.borg"), "the no-block error must be gone, got: {err2:?}");

        // Save → the block lands in the file and reparses.
        st.field_editor = None;
        save_profile(&mut st);
        let text = std::fs::read_to_string(&pp).unwrap();
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        let b = re.methods.borg.as_ref().unwrap();
        assert_eq!(b.repo, PathBuf::from("/mnt/backup/borg"));
        assert_eq!(b.passphrase_file, PathBuf::from("/home/kyo/bp.txt"));
        assert_eq!(re.sources.len(), 1, "sources survive the save");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Clearing an optional field (description) and saving REMOVES the node
    /// from the file — the `skip_serializing_if`-omitted value must not leave
    /// a stale line behind (#18 Inc 4b, the `remove_top_level_node` path).
    #[test]
    fn field_editor_cleared_description_removes_node_on_save() {
        let dir = std::env::temp_dir().join(format!("keel-tui-fieldclear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"# keel profile — generated by `keel suggest` on TEST.

name: TEST
description: gone soon
destination:
  mount_point: /mnt/backup
sources:
  - path: /
    name: rootfs
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.profile.as_ref().unwrap().1.description.as_deref(), Some("gone soon"));

        // Open the editor, select description, clear it, apply (empty = unset).
        open_field_editor(&mut st);
        let fields = visible_fields(&st.profile.as_ref().unwrap().1);
        let didx = fields.iter().position(|f| f.id == FieldId::Description).unwrap();
        st.field_editor.as_mut().unwrap().sel = didx;
        st.field_editor.as_mut().unwrap().editing = Some(FieldId::Description);
        st.field_editor.as_mut().unwrap().chars = Vec::new();
        st.field_editor.as_mut().unwrap().cursor = 0;
        apply_field_edit(&mut st);
        assert!(st.profile.as_ref().unwrap().1.description.is_none(), "an empty input unsets the field");
        assert!(st.touched.contains("description"), "clearing marks the description node");

        st.field_editor = None;
        save_profile(&mut st);
        let text = std::fs::read_to_string(&pp).unwrap();
        assert!(!text.contains("gone soon"), "the cleared value is gone, got:\n{text}");
        assert!(!text.contains("description"), "the whole node is removed, got:\n{text}");
        // Everything around it survives byte-for-byte.
        assert!(text.contains("name: TEST"));
        assert!(text.contains("# keel profile"), "the suggest header survives, got:\n{text}");
        assert!(text.contains("mount_point: /mnt/backup"));
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert!(re.description.is_none(), "the re-parsed profile has no description");
        assert_eq!(re.name, "TEST");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// One source per kind (YAML-built, so the custom deserializer paths are
    /// covered too) — the shared field-tail + label tests work off this.
    fn all_kinds_sources() -> Vec<profile::SourceSpec> {
        serde_yaml::from_str(
            r#"
- path: /
  name: rootfs
- database: mydb
- images: ["localhost/devenv:44"]
  commit:
    container: web
    tag: snap1
- kind: gpt
- kind: creds
  include: [/etc/ssh]
- kind: efi
- kind: systemd_state
"#,
        )
        .expect("all-kind sources must parse")
    }

    /// The drill-down field list is kind-specific: the kind's own fields
    /// first, then the shared tail (name, category, methods) for EVERY kind
    /// — efi/systemd_state have no kind-specific fields at all (#18 Inc 4c).
    #[test]
    fn src_fields_are_kind_specific_plus_shared_tail() {
        let specs = all_kinds_sources();
        assert_eq!(specs.len(), 7, "one per kind");
        let ids = |spec: &profile::SourceSpec| -> Vec<SrcFieldId> {
            src_fields(spec).iter().map(|f| f.id).collect()
        };

        assert_eq!(
            ids(&specs[0]),
            vec![
                SrcFieldId::Path, SrcFieldId::Excludes, SrcFieldId::Subvolumes,
                SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods
            ]
        );
        assert_eq!(
            ids(&specs[1]),
            vec![
                SrcFieldId::Database, SrcFieldId::User, SrcFieldId::Host, SrcFieldId::Port,
                SrcFieldId::RunAs, SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods
            ]
        );
        assert_eq!(
            ids(&specs[2]),
            vec![
                SrcFieldId::Images, SrcFieldId::Commit, SrcFieldId::RunAs,
                SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods
            ]
        );
        assert_eq!(
            ids(&specs[3]),
            vec![SrcFieldId::Device, SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]
        );
        assert_eq!(
            ids(&specs[4]),
            vec![SrcFieldId::Include, SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]
        );
        // efi + systemd_state: the shared tail IS the whole list.
        assert_eq!(
            ids(&specs[5]),
            vec![SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]
        );
        assert_eq!(
            ids(&specs[6]),
            vec![SrcFieldId::Name, SrcFieldId::Category, SrcFieldId::Methods]
        );
    }

    /// Field values round-trip (value → text → apply → value) and every
    /// validation rule refuses + leaves the spec untouched (#18 Inc 4c).
    #[test]
    fn src_field_values_roundtrip_and_refusals() {
        // ---- tree ---------------------------------------------------------
        let tree: profile::SourceSpec =
            serde_yaml::from_str("path: /srv\nname: rootfs\nexcludes: [cache, tmp]").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Path, &tree), "/srv");
        assert_eq!(src_field_value(SrcFieldId::Excludes, &tree), "cache, tmp");
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &tree), "all");
        assert_eq!(src_field_value(SrcFieldId::Name, &tree), "rootfs");
        assert_eq!(src_field_value(SrcFieldId::Category, &tree), "extra");
        assert_eq!(src_field_value(SrcFieldId::Methods, &tree), "");

        let mut t = tree.clone();
        assert!(src_field_apply(SrcFieldId::Path, &mut t, "nope").is_err());
        assert!(
            src_field_apply(SrcFieldId::Path, &mut t, "").unwrap_err().contains("empty"),
            "empty path refusal must say so"
        );
        assert_eq!(src_field_value(SrcFieldId::Path, &t), "/srv", "a refused edit changes nothing");
        src_field_apply(SrcFieldId::Path, &mut t, "  /etc  ").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Path, &t), "/etc", "input is trimmed");

        assert!(src_field_apply(SrcFieldId::Excludes, &mut t, "a, , b").is_err(), "stray comma refused");
        assert!(src_field_apply(SrcFieldId::Excludes, &mut t, "a,").is_err(), "trailing comma refused");
        src_field_apply(SrcFieldId::Excludes, &mut t, "a, b").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Excludes, &t), "a, b");
        src_field_apply(SrcFieldId::Excludes, &mut t, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Excludes, &t), "", "empty clears the list");

        src_field_apply(SrcFieldId::Subvolumes, &mut t, "@, home").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t), "@, home");
        src_field_apply(SrcFieldId::Subvolumes, &mut t, "all").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Subvolumes, &t), "all");

        // ---- pg_dump -------------------------------------------------------
        let mut pg: profile::SourceSpec = serde_yaml::from_str("database: mydb").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Database, &pg), "mydb");
        assert_eq!(src_field_value(SrcFieldId::User, &pg), "");
        assert_eq!(src_field_value(SrcFieldId::Port, &pg), "");
        assert!(src_field_apply(SrcFieldId::Database, &mut pg, "").is_err(), "database must not be empty");
        src_field_apply(SrcFieldId::User, &mut pg, "kyo").unwrap();
        assert_eq!(src_field_value(SrcFieldId::User, &pg), "kyo");
        src_field_apply(SrcFieldId::User, &mut pg, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::User, &pg), "", "empty unsets the optional field");
        assert!(src_field_apply(SrcFieldId::Port, &mut pg, "abc").is_err());
        assert!(src_field_apply(SrcFieldId::Port, &mut pg, "0").is_err());
        assert!(src_field_apply(SrcFieldId::Port, &mut pg, "65536").is_err());
        src_field_apply(SrcFieldId::Port, &mut pg, "5432").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Port, &pg), "5432");
        src_field_apply(SrcFieldId::Port, &mut pg, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Port, &pg), "");

        // ---- podman_save ----------------------------------------------------
        let mut ps: profile::SourceSpec =
            serde_yaml::from_str("images: [\"localhost/devenv:44\"]").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Images, &ps), "localhost/devenv:44");
        assert_eq!(src_field_value(SrcFieldId::Commit, &ps), "");
        assert!(src_field_apply(SrcFieldId::Commit, &mut ps, "nocolon").is_err());
        assert!(src_field_apply(SrcFieldId::Commit, &mut ps, ":tag").is_err());
        assert!(src_field_apply(SrcFieldId::Commit, &mut ps, "con:").is_err());
        src_field_apply(SrcFieldId::Commit, &mut ps, "web: snap1").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Commit, &ps), "web:snap1", "container:tag is normalized");
        src_field_apply(SrcFieldId::Commit, &mut ps, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Commit, &ps), "");
        src_field_apply(SrcFieldId::Images, &mut ps, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Images, &ps), "");

        // ---- gpt: bare disk names are saved as /dev/<name> ------------------
        let mut gpt: profile::SourceSpec = serde_yaml::from_str("kind: gpt").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Device, &gpt), "");
        src_field_apply(SrcFieldId::Device, &mut gpt, "nvme0n1").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Device, &gpt), "/dev/nvme0n1", "bare name normalized");
        src_field_apply(SrcFieldId::Device, &mut gpt, "/dev/sda").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Device, &gpt), "/dev/sda", "absolute kept");
        src_field_apply(SrcFieldId::Device, &mut gpt, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Device, &gpt), "", "empty unsets (auto disk)");

        // ---- creds: include entries must be absolute -------------------------
        let mut cr: profile::SourceSpec = serde_yaml::from_str("kind: creds").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Include, &cr), "");
        assert!(src_field_apply(SrcFieldId::Include, &mut cr, "etc/ssh").is_err());
        src_field_apply(SrcFieldId::Include, &mut cr, "/etc/ssh, /root/.gnupg").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Include, &cr), "/etc/ssh, /root/.gnupg");
        src_field_apply(SrcFieldId::Include, &mut cr, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Include, &cr), "");

        // ---- shared tail: category required, name free, methods validated ----
        let mut efi: profile::SourceSpec = serde_yaml::from_str("kind: efi").unwrap();
        assert!(src_field_apply(SrcFieldId::Category, &mut efi, "").is_err(), "category must not be empty");
        src_field_apply(SrcFieldId::Category, &mut efi, " boot ").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Category, &efi), "boot");
        src_field_apply(SrcFieldId::Name, &mut efi, "esp").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Name, &efi), "esp");
        src_field_apply(SrcFieldId::Name, &mut efi, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Name, &efi), "", "empty name unsets");
        assert!(src_field_apply(SrcFieldId::Methods, &mut efi, "tar, rsync").is_err(), "unknown method refused");
        src_field_apply(SrcFieldId::Methods, &mut efi, "btrfs, tar").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Methods, &efi), "btrfs, tar");
        src_field_apply(SrcFieldId::Methods, &mut efi, "").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Methods, &efi), "", "empty = kind default");
    }

    /// The sources-section row: `[kind] ident · category (name)` — the ident
    /// is the recognisable part (path/database/images/device), ellipsized to
    /// 48 chars (#18 Inc 4c, Kyo's glance-at-a-glance ask).
    #[test]
    fn source_label_shows_kind_ident_category_name() {
        let specs: Vec<profile::SourceSpec> = serde_yaml::from_str(
            r#"
- path: /
  name: rootfs
- images: ["localhost/devenv:44"]
  commit:
    container: web
    tag: snap1
- kind: creds
- kind: gpt
- kind: efi
- path: /very/long/path/that/goes/on/and/on/and/on/past/the/ellipsize/limit/for/sure/yes
"#,
        )
        .unwrap();
        assert_eq!(source_label(&specs[0]), "[tree] / · extra (rootfs)");
        assert_eq!(
            source_label(&specs[1]),
            "[podman_save] localhost/devenv:44 + web:snap1 · extra"
        );
        assert_eq!(source_label(&specs[2]), "[creds] baseline · extra");
        assert_eq!(source_label(&specs[3]), "[gpt] (auto disk) · boot");
        assert_eq!(source_label(&specs[4]), "[efi] — · boot");
        let l = source_label(&specs[5]);
        assert!(l.contains('…'), "long idents ellipsize, got: {l}");
        assert!(l.starts_with("[tree] /very"), "got: {l}");
        assert!(l.ends_with(" · extra"), "got: {l}");
    }

    /// The full drill flow: Enter on a source row drills into its fields,
    /// Enter on `path` edits it, apply validates + rebuilds + marks the
    /// `sources` node, a bad value is refused with the input open, Esc backs
    /// out re-selecting the source row, and `s` saves the sources node
    /// targeted (#18 Inc 4c).
    #[test]
    fn src_editor_drills_edits_applies_and_saves_targeted() {
        let dir = std::env::temp_dir().join(format!("keel-tui-srcedit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"# keel profile — generated by `keel suggest` on TEST.

name: TEST
# engines note — sits ABOVE the node, must survive a targeted engines save
engines:
  zstd_level: 6
destination:
  mount_point: /mnt/backup
# sources note — sits ABOVE the sources node, must survive a targeted save
sources:
  - path: /
    name: rootfs
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        assert_eq!(st.profile.as_ref().unwrap().1.sources.len(), 1);

        // Open the editor; the source row sits after the 9 static fields
        // (no borg method → borg fields hidden).
        open_field_editor(&mut st);
        let nfields = visible_fields(&st.profile.as_ref().unwrap().1).len();
        assert_eq!(nfields, 9);
        st.field_editor.as_mut().unwrap().sel = nfields;

        // Enter on the source row → drill into its fields.
        drill_into_source(&mut st, 0);
        assert_eq!(st.field_editor.as_ref().unwrap().drill, Some(0));
        assert_eq!(st.field_editor.as_ref().unwrap().sel, 0);
        let tree_fields = src_fields(&st.profile.as_ref().unwrap().1.sources[0]);
        assert_eq!(tree_fields.len(), 6, "tree: path/excludes/subvolumes + the shared tail");
        assert_eq!(tree_fields[0].id, SrcFieldId::Path);

        // Enter on `path` → edit mode, prefilled with the current value.
        begin_src_edit(&mut st);
        {
            let fe = st.field_editor.as_ref().unwrap();
            assert_eq!(fe.src_editing, Some(SrcFieldId::Path));
            let prefill: String = fe.chars.iter().collect();
            assert_eq!(prefill, "/", "the input is prefilled with the current path");
            assert_eq!(fe.cursor, 1);
        }

        // Type /etc and apply.
        st.field_editor.as_mut().unwrap().chars = "/etc".chars().collect();
        st.field_editor.as_mut().unwrap().cursor = 4;
        apply_src_field_edit(&mut st);
        let spec0 = st.profile.as_ref().unwrap().1.sources[0].clone();
        assert_eq!(src_field_value(SrcFieldId::Path, &spec0), "/etc");
        assert!(st.touched.contains("sources"), "a source edit marks the sources node");
        assert!(st.profile_dirty, "an applied edit marks the profile dirty");
        assert!(st.plan.is_some(), "the plan rebuilt (/etc exists)");
        assert!(st.msg.contains("path = /etc"), "got: {}", st.msg);
        {
            let fe = st.field_editor.as_ref().unwrap();
            assert!(fe.src_editing.is_none(), "a successful apply closes the input");
            assert_eq!(fe.drill, Some(0), "the drill-down stays open");
        }

        // A relative path is refused: the message explains, the input stays
        // open, the value is unchanged.
        st.field_editor.as_mut().unwrap().src_editing = Some(SrcFieldId::Path);
        st.field_editor.as_mut().unwrap().chars = "nope".chars().collect();
        st.field_editor.as_mut().unwrap().cursor = 4;
        apply_src_field_edit(&mut st);
        assert!(st.msg.contains("absolute"), "refusal must explain, got: {}", st.msg);
        let spec0 = st.profile.as_ref().unwrap().1.sources[0].clone();
        assert_eq!(src_field_value(SrcFieldId::Path, &spec0), "/etc", "a refused edit changes nothing");
        assert!(st.field_editor.as_ref().unwrap().src_editing.is_some(), "a refused edit keeps the input open");

        // Esc-equivalent: back to the main list, re-selecting the source row.
        back_from_source(&mut st);
        assert_eq!(st.field_editor.as_ref().unwrap().sel, nfields);
        assert!(st.field_editor.as_ref().unwrap().drill.is_none());

        // Save — targeted sources replacement.
        st.field_editor = None;
        save_profile(&mut st);
        let text = std::fs::read_to_string(&pp).unwrap();
        assert!(text.contains("path: /etc"), "the new path is on disk, got:\n{text}");
        assert!(text.contains("kind: tree"), "the kind is explicit on save, got:\n{text}");
        assert!(text.contains("# sources note"), "the comment above sources survives, got:\n{text}");
        assert!(text.contains("# engines note"), "the engines comment survives, got:\n{text}");
        assert!(text.contains("generated by `keel suggest`"), "the suggest header survives, got:\n{text}");
        assert!(!text.contains("saved from the TUI"), "no re-serialization header on a targeted save");
        let re: profile::Profile = serde_yaml::from_str(&text).unwrap();
        assert_eq!(re.sources.len(), 1);
        assert_eq!(src_field_value(SrcFieldId::Path, &re.sources[0]), "/etc");
        assert_eq!(src_field_value(SrcFieldId::Name, &re.sources[0]), "rootfs");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Drill bounds + back re-selection: a stale index is refused, back from
    /// a drill re-selects the source row, and begin_src_edit without a drill
    /// is a no-op (#18 Inc 4c).
    #[test]
    fn src_editor_drill_bounds_and_back_reselect() {
        let dir = std::env::temp_dir().join(format!("keel-tui-srcedit2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        let orig = r#"name: TEST
destination:
  mount_point: /mnt/backup
sources:
  - path: /
    name: rootfs
  - kind: efi
"#;
        std::fs::write(&pp, orig).unwrap();

        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        open_field_editor(&mut st);
        let nfields = visible_fields(&st.profile.as_ref().unwrap().1).len();

        // A stale drill index is refused — nothing changes.
        drill_into_source(&mut st, 5);
        assert!(st.msg.contains("no such source"), "got: {}", st.msg);
        assert!(st.field_editor.as_ref().unwrap().drill.is_none());

        // Drill into the second source; back re-selects its row.
        drill_into_source(&mut st, 1);
        assert_eq!(st.field_editor.as_ref().unwrap().drill, Some(1));
        assert_eq!(st.field_editor.as_ref().unwrap().sel, 0);
        back_from_source(&mut st);
        assert_eq!(st.field_editor.as_ref().unwrap().sel, nfields + 1);
        assert!(st.field_editor.as_ref().unwrap().drill.is_none());

        // begin_src_edit without a drill is a no-op (main list).
        begin_src_edit(&mut st);
        assert!(st.field_editor.as_ref().unwrap().src_editing.is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- #18 Inc 4d: list-mode pickers (methods / subvolumes / category) --

    /// Method options per kind: trees never see `plain`, `btrfs` only on a
    /// btrfs filesystem; kind sources see `plain` but never `btrfs` (it
    /// fails at run time without a subvolume).
    #[test]
    fn method_options_per_kind() {
        let tree: profile::SourceSpec =
            serde_yaml::from_str("path: /\nmethods: [borg]").unwrap();
        let opts = method_options(&tree, true);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["btrfs", "borg", "tar", "squashfs"]);
        assert!(opts[1].checked, "the current method stays checked");
        assert!(!opts[0].checked);

        let opts = method_options(&tree, false);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["borg", "tar", "squashfs"], "no btrfs off btrfs");

        let efi: profile::SourceSpec = serde_yaml::from_str("kind: efi").unwrap();
        let opts = method_options(&efi, false);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["plain", "borg", "tar", "squashfs"]);
        assert!(opts.iter().all(|o| !o.checked), "nothing set = nothing checked");

        // Aliases in the stored list still mark their canonical row.
        let alias: profile::SourceSpec =
            serde_yaml::from_str("path: /\nmethods: [btrfs-send, tar-zstd]").unwrap();
        let opts = method_options(&alias, true);
        assert!(opts[0].checked && opts[2].checked, "aliases map to canonical rows");
    }

    /// The subvolume picker lists `all` + discovered names and keeps any
    /// stored name discovery did not return (never silently dropped).
    #[test]
    fn subvolume_options_merge_stored() {
        let tree: profile::SourceSpec =
            serde_yaml::from_str("path: /\nsubvolumes: [home, ghost]").unwrap();
        let opts = subvolume_options(&tree, &["var".to_string(), "home".to_string()]);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["all", "ghost", "home", "var"], "sorted, stored kept");
        assert!(!opts[0].checked);
        assert!(opts[1].checked && opts[2].checked, "stored names checked");
        assert!(!opts[3].checked);

        let tree_all: profile::SourceSpec = serde_yaml::from_str("path: /\n").unwrap();
        let opts = subvolume_options(&tree_all, &["home".to_string()]);
        assert!(opts[0].checked, "All selects the `all` row");
        assert!(!opts[1].checked);
    }

    /// The category dropdown knows the four day-dir subdirs and keeps a
    /// custom current value visible and checked.
    #[test]
    fn category_options_known_and_custom() {
        let tree: profile::SourceSpec = serde_yaml::from_str("path: /\ncategory: home").unwrap();
        let opts = category_options(&tree);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["os", "home", "extra", "boot", "custom…"]);
        assert_eq!(opts.iter().position(|o| o.checked), Some(1));

        let custom: profile::SourceSpec = serde_yaml::from_str("path: /\ncategory: data").unwrap();
        let opts = category_options(&custom);
        let names: Vec<&str> = opts.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(names, ["data", "os", "home", "extra", "boot", "custom…"]);
        assert!(opts[0].checked, "custom current value kept + checked");
        assert_eq!(opts[5].value, "", "custom… row is the empty sentinel");
    }

    /// The checkbox→text mapping: `all` wins over names, an empty methods
    /// set = the kind default, an empty subvolume selection refuses.
    #[test]
    fn list_apply_raw_rules() {
        assert_eq!(
            list_apply_raw(SrcFieldId::Methods, &["borg".to_string(), "tar".to_string()]).unwrap(),
            "borg, tar"
        );
        assert_eq!(
            list_apply_raw(SrcFieldId::Methods, &[]).unwrap(),
            "", "empty methods = kind default"
        );
        assert_eq!(
            list_apply_raw(SrcFieldId::Subvolumes, &["all".to_string(), "home".to_string()]).unwrap(),
            "all", "all wins"
        );
        assert_eq!(
            list_apply_raw(SrcFieldId::Subvolumes, &["home".to_string(), "var".to_string()]).unwrap(),
            "home, var"
        );
        assert!(
            list_apply_raw(SrcFieldId::Subvolumes, &[]).is_err(),
            "empty subvolume selection refuses"
        );
    }

    /// Space toggling: `all` in the subvolume picker is mutually exclusive
    /// with the individual names.
    #[test]
    fn list_toggle_subvolume_exclusivity() {
        // Explicit stored list → `all` starts unchecked, the stored name
        // stays checked (sorted: all, ghost, home).
        let tree: profile::SourceSpec =
            serde_yaml::from_str("path: /\nsubvolumes: [ghost]\n").unwrap();
        let mut le = ListEdit {
            field: SrcFieldId::Subvolumes,
            multi: true,
            options: subvolume_options(&tree, &["home".to_string()]),
            sel: 0,
            hint: String::new(),
        };
        assert!(!le.options[0].checked, "an explicit list does not pre-check `all`");
        assert!(le.options[1].checked, "the stored name stays checked");
        assert!(!le.options[2].checked, "a discovered name starts unchecked");
        list_toggle(&mut le, 0); // all on → names cleared
        assert!(le.options[0].checked && !le.options[1].checked && !le.options[2].checked);
        list_toggle(&mut le, 2); // home on → all off
        assert!(!le.options[0].checked && le.options[2].checked);
        list_toggle(&mut le, 2); // home off
        assert!(!le.options[2].checked);
        // Methods lists have no exclusive rows — toggling is free.
        let mut le = ListEdit {
            field: SrcFieldId::Methods,
            multi: true,
            options: method_options(&tree, false),
            sel: 0,
            hint: String::new(),
        };
        list_toggle(&mut le, 0);
        list_toggle(&mut le, 1);
        assert!(le.options[0].checked && le.options[1].checked);
    }

    /// `plain` is valid for kind sources and refused for trees — the Inc
    /// 4c text validation wrongly rejected it everywhere; the pickers only
    /// offer it where it works.
    #[test]
    fn plain_method_kind_vs_tree() {
        let mut efi: profile::SourceSpec = serde_yaml::from_str("kind: efi").unwrap();
        src_field_apply(SrcFieldId::Methods, &mut efi, "plain").unwrap();
        assert_eq!(src_field_value(SrcFieldId::Methods, &efi), "plain");
        let mut tree: profile::SourceSpec = serde_yaml::from_str("path: /").unwrap();
        let err = src_field_apply(SrcFieldId::Methods, &mut tree, "plain").unwrap_err();
        assert!(err.contains("plain"), "got: {err}");
        assert!(src_field_apply(SrcFieldId::Methods, &mut tree, "tar").is_ok());
    }

    /// End-to-end picker flow (Inc 4d): methods write the checked set
    /// (empty = kind default), subvolumes apply `all`/names or refuse on a
    /// non-btrfs tree, category picks known values and `custom…` falls
    /// back to the text box. Each apply rebuilds the plan + marks touched.
    #[test]
    fn list_pick_apply_integration() {
        let dir = std::env::temp_dir().join(format!("keel-tui-4d-apply-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pp = dir.join("profile.yaml");
        std::fs::write(
            &pp,
            "name: T\ndestination:\n  mount_point: /mnt/backup\nsources:\n  - path: /\n",
        )
        .unwrap();
        let mut st = State::new(Some(pp.display().to_string()));
        assert!(st.profile.is_some(), "profile must load: {:?}", st.profile_err);
        open_field_editor(&mut st);
        st.field_editor.as_mut().unwrap().drill = Some(0);

        // ---- methods: check every option → the checked set is written ----
        {
            let fe = st.field_editor.as_mut().unwrap();
            fe.sel = 5; // Methods row
        }
        begin_src_edit(&mut st);
        assert!(
            st.field_editor.as_ref().unwrap().src_editing.is_none(),
            "methods opens the picker, not the text box"
        );
        let vals: Vec<String> = {
            let fe = st.field_editor.as_mut().unwrap();
            let le = fe.list_edit.as_mut().unwrap();
            assert_eq!(le.field, SrcFieldId::Methods);
            assert!(le.multi);
            for o in le.options.iter_mut() {
                o.checked = true;
            }
            le.options.iter().map(|o| o.value.clone()).collect()
        };
        apply_src_list_edit(&mut st);
        assert!(
            st.field_editor.as_ref().unwrap().list_edit.is_none(),
            "apply closes the picker"
        );
        {
            let prof = &st.profile.as_ref().unwrap().1;
            assert_eq!(methods_of(&prof.sources[0]).cloned(), Some(vals));
        }
        assert!(st.touched.contains("sources"));
        assert!(st.profile_dirty);

        // ---- methods: nothing checked → kind default (None) --------------
        {
            let fe = st.field_editor.as_mut().unwrap();
            fe.sel = 5;
        }
        begin_src_edit(&mut st);
        {
            let fe = st.field_editor.as_mut().unwrap();
            let le = fe.list_edit.as_mut().unwrap();
            for o in le.options.iter_mut() {
                o.checked = false;
            }
        }
        apply_src_list_edit(&mut st);
        {
            let prof = &st.profile.as_ref().unwrap().1;
            assert_eq!(
                methods_of(&prof.sources[0]).cloned(),
                None,
                "empty set = kind default"
            );
        }

        // ---- subvolumes: btrfs trees only --------------------------------
        {
            let fe = st.field_editor.as_mut().unwrap();
            fe.sel = 2; // Subvolumes row
        }
        begin_src_edit(&mut st);
        let opened = st.field_editor.as_ref().unwrap().list_edit.is_some();
        let host_btrfs =
            crate::detect::fs_type(std::path::Path::new("/")).as_deref() == Some("btrfs");
        if host_btrfs {
            assert!(opened, "btrfs host: the picker must open");
            {
                let fe = st.field_editor.as_mut().unwrap();
                let le = fe.list_edit.as_mut().unwrap();
                le.options[0].checked = true; // `all`
                for o in le.options.iter_mut().skip(1) {
                    o.checked = false;
                }
            }
            apply_src_list_edit(&mut st);
            let prof = &st.profile.as_ref().unwrap().1;
            match &prof.sources[0] {
                profile::SourceSpec::Tree { subvolumes, .. } => {
                    assert!(matches!(subvolumes, profile::SubvolumeSelection::All));
                }
                _ => panic!("expected tree"),
            }
        } else {
            assert!(!opened, "non-btrfs host: the picker must refuse");
            assert!(st.msg.contains("btrfs"), "got: {}", st.msg);
        }

        // ---- category: `custom…` falls back to the text box --------------
        {
            let fe = st.field_editor.as_mut().unwrap();
            fe.sel = 4; // Category row
        }
        begin_src_edit(&mut st);
        {
            let fe = st.field_editor.as_mut().unwrap();
            let le = fe.list_edit.as_mut().unwrap();
            assert!(!le.multi, "category is a dropdown");
            le.sel = le.options.len() - 1; // custom… row
        }
        apply_src_list_edit(&mut st);
        {
            let fe = st.field_editor.as_ref().unwrap();
            assert!(fe.list_edit.is_none());
            assert_eq!(
                fe.src_editing,
                Some(SrcFieldId::Category),
                "custom… opens the text box"
            );
            assert_eq!(
                fe.chars.iter().collect::<String>(),
                "extra",
                "prefilled with the current value"
            );
        }

        // ---- category: picking a known value applies it ------------------
        {
            let fe = st.field_editor.as_mut().unwrap();
            fe.src_editing = None;
            fe.chars.clear();
            fe.sel = 4;
        }
        begin_src_edit(&mut st);
        {
            let fe = st.field_editor.as_mut().unwrap();
            let le = fe.list_edit.as_mut().unwrap();
            le.sel = le.options.iter().position(|o| o.value == "home").unwrap();
        }
        apply_src_list_edit(&mut st);
        {
            let prof = &st.profile.as_ref().unwrap().1;
            match &prof.sources[0] {
                profile::SourceSpec::Tree { category, .. } => assert_eq!(category, "home"),
                _ => panic!("expected tree"),
            }
        }

        std::fs::remove_dir_all(&dir).ok();
    }
}
