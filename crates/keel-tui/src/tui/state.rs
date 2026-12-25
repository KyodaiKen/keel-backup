//! TUI state: the tab list, picker/switcher/name-prompt state, the
//! field-editor + list-edit overlays, and the central `State` that
//! ties profile, plan, run and log together.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Instant;
use ratatui::text::Line;
use keel_core::detect::{self, Capability};
use keel_core::plan::{self, Plan};
use keel_core::profile;
use crate::tui::buttons::FrameHits;
use crate::tui::dialogs::DialogState;
use crate::tui::fields::FieldId;
use crate::tui::menu::MenuState;
use crate::tui::planview::{PvEdit, PvMode};
use crate::tui::restoretab::{RestoreConfirm, RestoreDay, RestorePrompt};
use crate::tui::offline::{OfflineMount, OfflineSourcePicker};
use crate::tui::restoretab::disks::RestoreDiskPicker;
use crate::tui::restoretab::scanpicker::RestoreScanPicker;
use crate::tui::srcfields::SrcFieldId;

// #05 (Kyo, 2026-12-15): the read-only profile-YAML tab is gone — the
// field editor (`e`) and the plan tab cover editing; "log" is now
// "backup". 5 tabs → 4.
pub(crate) const TABS: [&str; 4] = [" capabilities ", " plan+options ", " backup ", " restore "];

/// Which tabs the menu selection makes relevant (Kyo 14:14: "depending on
/// what's selected, the TUI should only show the relevant tabs"). Tab
/// indices stay ABSOLUTE (0 caps, 1 plan, 2 backup, 3 restore) — the
/// scope only filters what the bar shows and what ←/→/1-4 cycle through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TabScope {
    /// Nothing picked yet (the menu is up — the tab bar is hidden anyway).
    #[default]
    All,
    /// "Manage backup plans" — detection feeds the plan's sources.
    Plans,
    /// "Start a Backup based on a plan" — the plan + its run log.
    Backup,
    /// "Restore" / "Browse" — the restore flow ALONE (Kyo 16:30:
    /// self-contained; the shared log tab no longer shows — restore run
    /// output streams into the restore tab's live strip + the log file,
    /// `log_restore` still titles the run).
    Restore,
}

/// The visible tab indices for a scope (rvalue static promotion → 'static).
pub(crate) fn scope_tabs(scope: TabScope) -> &'static [usize] {
    match scope {
        TabScope::All => &[0, 1, 2, 3],
        TabScope::Plans => &[0, 1],
        TabScope::Backup => &[1, 2],
        TabScope::Restore => &[3],
    }
}

/// Open destination device picker (#5b): the candidate block devices
/// plus the current selection/scroll.
#[derive(Debug, Clone)]
pub(crate) struct Pick {
    pub(crate) devices: Vec<detect::BlockDev>,
    pub(crate) sel: usize,
    pub(crate) scroll: usize,
}

/// Profile switcher overlay (#18): the profiles available to switch between,
/// plus the cursor/scroll. Opened with `p`; Enter loads the selected profile.
#[derive(Debug, Clone)]
pub(crate) struct Switch {
    pub(crate) entries: Vec<profile::ProfileEntry>,
    pub(crate) sel: usize,
    pub(crate) scroll: usize,
}

/// What a name prompt's submit does (#18): the prompt primitive is shared —
/// `n` seeds a brand-new profile, and saving a profile that has never been
/// on disk asks for a name first (Kyo, 2026-12-14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NamePurpose {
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
pub(crate) struct NamePrompt {
    pub(crate) title: String,
    pub(crate) chars: Vec<char>,
    pub(crate) cursor: usize,
    pub(crate) purpose: NamePurpose,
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
pub(crate) struct FieldEditor {
    pub(crate) sel: usize,
    pub(crate) scroll: usize,
    /// Field being edited (None = list mode).
    pub(crate) editing: Option<FieldId>,
    /// Source being drilled into (None = main field list).
    pub(crate) drill: Option<usize>,
    /// Source field being edited (None = list mode).
    pub(crate) src_editing: Option<SrcFieldId>,
    /// List-mode picker (Inc 4d): the methods/subvolumes checkbox lists and
    /// the category dropdown. Mutually exclusive with the two text-edit
    /// fields above (None = no picker open).
    pub(crate) list_edit: Option<ListEdit>,
    /// Excludes builder (Inc 4e): CRUD list for the tree `excludes` field,
    /// normalizing typed input to the portable `**/name` form. Mutually
    /// exclusive with the modes above (None = no builder open).
    pub(crate) excl_edit: Option<ExclEdit>,
    /// Candidate builder (#5, Kyo 2026-12-17): CRUD list for
    /// `destination.candidates` — same working-copy idiom as the excludes
    /// builder. Mutually exclusive with the modes above (None = closed).
    pub(crate) cand_edit: Option<CandEdit>,
    /// Half-configured borg block (Inc 4d-fix): while `methods.borg` is
    /// absent, edits to the borg fields land here; the block materialises
    /// in the profile once repo + passphrase_file are both set. Transient
    /// UI state — discarded when the editor closes.
    pub(crate) borg_stage: Option<profile::BorgMethod>,
    pub(crate) chars: Vec<char>,
    pub(crate) cursor: usize,
}

/// One option of a list-mode picker (Inc 4d). `value` is what gets written
/// on apply; the category dropdown uses the empty string as its `custom…`
/// sentinel (a real category is never empty).
#[derive(Debug, Clone)]
pub(crate) struct ListOption {
    pub(crate) label: String,
    pub(crate) value: String,
    /// Checked when the picker opens — the field's current state.
    pub(crate) checked: bool,
}

/// List-mode edit state (Inc 4d, Kyo's picker specs): methods/subvolumes
/// are checkbox lists (`multi` — space toggles, Enter applies the checked
/// set), the category is a dropdown (Enter/space applies the highlighted
/// row). `hint` explains the picker inside its box.
#[derive(Debug, Clone)]
pub(crate) struct ListEdit {
    pub(crate) field: SrcFieldId,
    pub(crate) multi: bool,
    pub(crate) options: Vec<ListOption>,
    pub(crate) sel: usize,
    pub(crate) hint: String,
}

/// Excludes builder state (Inc 4e): a working copy of the source's exclude
/// list — nothing touches the profile until Enter applies. `prompt` is the
/// add/edit input with its OWN buffer, so the list stays visible while
/// typing (None = row mode).
#[derive(Debug, Clone)]
pub(crate) struct ExclEdit {
    pub(crate) items: Vec<String>,
    pub(crate) sel: usize,
    pub(crate) prompt: Option<ExclPrompt>,
}

/// The excludes builder's add/edit prompt. `editing` is None when adding
/// new rows, Some(i) when re-editing row i.
#[derive(Debug, Clone)]
pub(crate) struct ExclPrompt {
    pub(crate) editing: Option<usize>,
    pub(crate) chars: Vec<char>,
    pub(crate) cursor: usize,
}

/// Candidate builder state (#5): a working copy of `destination.candidates`
/// — nothing touches the profile until Enter applies. `prompt` is the
/// add/edit input with its OWN buffer + kind selector, so the list stays
/// visible while typing (None = row mode).
#[derive(Debug, Clone)]
pub(crate) struct CandEdit {
    pub(crate) items: Vec<profile::DestinationCandidate>,
    pub(crate) sel: usize,
    pub(crate) prompt: Option<CandPrompt>,
}

/// The candidate builder's add/edit prompt. `editing` is None when adding,
/// Some(i) when re-editing row i. `kind` cycles with ←/→ (or Tab).
#[derive(Debug, Clone)]
pub(crate) struct CandPrompt {
    pub(crate) editing: Option<usize>,
    pub(crate) kind: CandKind,
    pub(crate) chars: Vec<char>,
    pub(crate) cursor: usize,
}

/// The four destination-candidate kinds (mirrors `DestinationCandidate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CandKind {
    Uuid,
    Path,
    Device,
    Label,
}

impl CandKind {
    pub(crate) const ALL: [CandKind; 4] = [CandKind::Uuid, CandKind::Path, CandKind::Device, CandKind::Label];

    pub(crate) fn name(self) -> &'static str {
        match self {
            CandKind::Uuid => "uuid",
            CandKind::Path => "path",
            CandKind::Device => "device",
            CandKind::Label => "label",
        }
    }

    /// True for the kinds whose value must be an absolute path.
    pub(crate) fn wants_path(self) -> bool {
        matches!(self, CandKind::Path | CandKind::Device)
    }

    pub(crate) fn next(self) -> CandKind {
        let i = CandKind::ALL.iter().position(|k| *k == self).unwrap_or(0);
        CandKind::ALL[(i + 1) % CandKind::ALL.len()]
    }

    pub(crate) fn prev(self) -> CandKind {
        let i = CandKind::ALL.iter().position(|k| *k == self).unwrap_or(0);
        CandKind::ALL[(i + CandKind::ALL.len() - 1) % CandKind::ALL.len()]
    }

    pub(crate) fn make(self, value: &str) -> profile::DestinationCandidate {
        match self {
            CandKind::Uuid => profile::DestinationCandidate::Uuid { uuid: value.to_string() },
            CandKind::Path => profile::DestinationCandidate::Path { path: value.into() },
            CandKind::Device => profile::DestinationCandidate::Device { device: value.into() },
            CandKind::Label => profile::DestinationCandidate::Label { label: value.to_string() },
        }
    }

    /// (kind, value) of an existing candidate — for the edit prefill.
    pub(crate) fn split(c: &profile::DestinationCandidate) -> (CandKind, String) {
        use profile::DestinationCandidate as D;
        match c {
            D::Uuid { uuid } => (CandKind::Uuid, uuid.clone()),
            D::Path { path } => (CandKind::Path, path.display().to_string()),
            D::Device { device } => (CandKind::Device, device.display().to_string()),
            D::Label { label } => (CandKind::Label, label.clone()),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct State {
    // TUI rework 2026-12-21: the per-frame mouse hit registry (buttons +
    // clickable rows, rebuilt every frame by render(); press tracking lives
    // here too — input state, not frame state).
    pub(crate) hits: FrameHits,
    pub(crate) tab: usize,
    // capabilities
    pub(crate) caps: Vec<Capability>,
    pub(crate) cap_sel: usize,
    pub(crate) cap_show_hidden: bool,
    pub(crate) cap_scroll: usize,
    // profile + plan
    pub(crate) profile: Option<(PathBuf, profile::Profile)>,
    pub(crate) profile_err: Option<String>,
    pub(crate) plan: Option<Plan>,
    pub(crate) plan_err: Option<String>,
    // Plan-tab scroll (#01): desired top line of the plan content (same
    // shape as `cap_scroll`); the renderer clamps it and keeps the
    // selected row visible.
    pub(crate) plan_scroll: usize,
    // Source-selection cursor on the plan+options view (#14; checkbox
    // rework Kyo 2026-12-14): flat ROW index — headers, fields, source
    // rows + method rows, see tui::planview::pv_rows.
    pub(crate) plan_sel: usize,
    // TUI rework ③ (concept 2026-12-21): the consolidated profile/plan
    // view state — which greeting-menu mode opened it (Manage vs Run),
    // the open inline edit prompt, and the borg staging block (borg fields
    // edited while `methods.borg` is absent land here until repo +
    // passphrase_file are both set — same semantics as the old editor's
    // `borg_stage`).
    pub(crate) pv_mode: PvMode,
    pub(crate) pv_edit: Option<PvEdit>,
    pub(crate) pv_borg_stage: Option<profile::BorgMethod>,
    // TUI rework ③ feedback (Kyo 15:13): the responsive layout state —
    // which page the view shows when the terminal is NARROW (0 = plan:
    // profile + sources, 1 = options: destination/borg/engines/retention/
    // env), the side-panel scroll for the wide-mode right panel, and the
    // terminal width of the last render (0 = never rendered → treated as
    // wide, so unrendered tests navigate the full list).
    pub(crate) pv_page: u8,
    pub(crate) pv_side_scroll: usize,
    pub(crate) pv_last_w: u16,
    // Kyo 15:32: which WIDE-mode panel has focus (false = plan/left,
    // true = options/right). Tab flips it; ↑↓ navigate within the focused
    // panel. Narrow mode pages instead (`pv_page`), so this is inert there.
    pub(crate) pv_focus_side: bool,
    // run
    pub(crate) events: Vec<Line<'static>>,
    pub(crate) bars: BTreeMap<usize, (u64, u64)>,
    // per-source finite total estimate (preflight) + start instant (ETA base)
    pub(crate) totals: BTreeMap<usize, u64>,
    pub(crate) starts: BTreeMap<usize, Instant>,
    // sources that have emitted at least one Progress event (keel #9): a
    // source WITH a total but without live signal (borg, or squashfs on a
    // host without stdbuf) renders indeterminate instead of a dead 0% bar.
    pub(crate) live: BTreeSet<usize>,
    // run-total bar (keel #9): Σ SourceTotal (finite estimates only — borg /
    // plain contribute 0 and stay honestly unfilled) vs Σ actual raw bytes
    // moved (SourceDone payload + live streams' current raw).
    pub(crate) run_total: u64,
    pub(crate) run_done_raw: u64,
    pub(crate) run_start: Option<Instant>,
    pub(crate) running: bool,
    pub(crate) run_done: Option<bool>,
    pub(crate) confirm_start: bool,
    pub(crate) quit_confirm: bool,
    pub(crate) log_scroll: usize,
    /// Last-rendered bottom offset of the log view (n - inner_h, see
    /// `log_view_offset`) — lets the Up key step one line up from the
    /// followed bottom without knowing the view height here.
    pub(crate) log_bottom: usize,
    pub(crate) msg: String,
    // destination picker (#5b) + unsaved-profile flag
    pub(crate) picker: Option<Pick>,
    // profile switcher overlay (#18)
    pub(crate) switcher: Option<Switch>,
    // new-profile name prompt (#18)
    pub(crate) name_prompt: Option<NamePrompt>,
    // settings field editor overlay (#18 Inc 4b)
    pub(crate) field_editor: Option<FieldEditor>,
    // The loaded profile has never been on disk (seeded from detection):
    // `s` asks for a name under profiles/ before writing instead of silently
    // creating whatever path the session started with (Kyo, 2026-12-14).
    // The `n` flow already named its profile up front → false.
    pub(crate) needs_name: bool,
    // Set once the settings editor applied the `name` field: a brand-new
    // profile's internal name then stays as typed instead of following the
    // file name (Kyo, 2026-12-14). Reset by reload() and by seeding.
    pub(crate) name_set_in_editor: bool,
    pub(crate) profile_dirty: bool,
    // Kyo 2026-12-19: the quit guard warns on UNCOMMITTED USER EDITS, not
    // on the seeding itself. Seeding a profile (the `o`/`n` flows) marks the
    // profile dirty (not on disk yet) — but a restore-only user who never
    // touched anything must be able to quit with `q` immediately (the save
    // nag blocked the quit command). `profile_edited` is set by every edit
    // operation (candidates, settings editor, source toggles/methods,
    // destination stamp) and cleared by seed/save/reload — the quit guard
    // fires on `profile_dirty && profile_edited` only.
    pub(crate) profile_edited: bool,
    // Targeted-save tracking (#18 Inc 4a): the top-level YAML nodes edited
    // in memory this session. `s` replaces exactly these nodes in the file
    // as written — every other byte (comments, key order, untouched nodes)
    // survives. Seeding marks `destination` (onboarding stamps it next),
    // source removal marks `sources`; Inc 4b's settings editor marks its
    // own nodes. Empty + dirty → nothing to rewrite targeted → the
    // whole-document re-serialize fallback.
    pub(crate) touched: BTreeSet<&'static str>,
    // Onboarding (#14): the verbatim `keel suggest` YAML this session seeded
    // from, when no profile file existed yet. `s` saves it to disk as-written
    // (comments intact); targeted node replacement takes over once the file
    // exists. None whenever a real profile was loaded from disk.
    pub(crate) seeded: Option<String>,
    // The profile this session works on: a path, or a name under profiles/
    // (None = default lookup). Owned by State so reload, save and the
    // elevated run all key off the SAME profile — switching (#18) is just
    // "set active_ref + reload".
    pub(crate) active_ref: Option<String>,
    // #11 root elevation: is_root cached at startup; pending_elevated is set
    // by run_app after `sudo -v` succeeds — run_loop then auto-starts the
    // elevated run (no second confirmation).
    pub(crate) is_root: bool,
    pub(crate) pending_elevated: bool,
    // P8 8e — restore tab: the loaded backup day + its selection state,
    // the open text input (target edit / ERASE arming — separate from the
    // day), and the last-used day dir.
    pub(crate) restore: Option<RestoreDay>,
    pub(crate) restore_prompt: Option<RestorePrompt>,
    pub(crate) last_restore_day: Option<PathBuf>,
    // P9 — the day-scan picker: the automatic discovery scan (or a
    // non-day-dir root) found day dirs, and the user picks one here.
    pub(crate) restore_scan: Option<RestoreScanPicker>,
    // Inc ④ (Kyo 12-21): restore mode is DAY-FIRST — entering the mode
    // runs discovery immediately; this flag is set when nothing was found
    // (or discovery failed) so the tab renders the friendly
    // "connect + mount the backup source" panel instead of the bare
    // guidance text. Cleared whenever a day loads or days are found.
    pub(crate) restore_no_source: bool,
    // Stage (g) — bare-metal mode: `E` toggles it (FORCED on in a live
    // env — root fs squashfs/iso9660/overlay); the picked target disk;
    // the open disk picker (None = closed).
    pub(crate) restore_baremetal: bool,
    pub(crate) restore_baremetal_disk: Option<PathBuf>,
    // Kyo df2315e#B5: ERASE-arming — the start path asks for the exact
    // word ERASE once per picked disk (disks.rs `open_erase_prompt`);
    // picking/changing the disk or toggling the mode resets it.
    pub(crate) restore_baremetal_armed: bool,
    pub(crate) restore_disks: Option<RestoreDiskPicker>,
    // Bug 3b1e608-2 — OFFLINE backup in a live env: the open source
    // picker (unmounted partitions) and, after a successful pick, the
    // mounted + remapped source. The mount guard lives in the discovery
    // held-guards registry (the /mnt/keel-* sweep catches leaks).
    pub(crate) offline_picker: Option<OfflineSourcePicker>,
    pub(crate) offline_mount: Option<OfflineMount>,
    // P8 8e.2 — restore EXECUTION: the confirm overlay (Enter on the
    // restore tab; carries what `prepare` would skip so the user consents
    // with full knowledge), the running restore child's pid (for the
    // process-group interrupt), the interrupt flag, and the payload for
    // the post-`sudo -v` elevated spawn.
    pub(crate) restore_confirm: Option<RestoreConfirm>,
    pub(crate) restore_running: bool,
    // The log panel (backup tab) streams BOTH backup and restore output;
    // this flag titles it for what it actually shows (lab-pc field test:
    // a restore run under a hardcoded "backup — live run output" title
    // read like a backup had run).
    pub(crate) log_restore: bool,
    pub(crate) restore_pid: Option<u32>,
    pub(crate) restore_interrupt: bool,
    // #13: pid of the elevated `sudo -- keel run` child (None for in-process
    // runs) — the confirmed-abort path SIGINTs it; its handler cleans up
    // in-flight snapshots before exiting 130.
    pub(crate) run_pid: Option<u32>,
    // P8 8e.3 — the borg browse overlay (None = closed). The overlay layer
    // in `run.rs` consumes all its keys; closing always unmounts.
    pub(crate) browse: Option<crate::tui::restoretab::browse::BrowseState>,
    pub(crate) pending_restore_elevated: Option<(PathBuf, PathBuf, Option<PathBuf>)>, // (day dir, selection file, bare-metal disk)
    // Kyo 1aaca6d#B3: a confirm-overlay BUTTON click stashes the key it
    // mirrors; the run loop feeds it through the existing confirm
    // decision path (spawn/elevation needs `shared` + LoopAction,
    // unreachable from the mouse fire path).
    pub(crate) pending_confirm_click: Option<crossterm::event::KeyCode>,
    // Inc ⑤ (install/uninstall/repair): the menu's confirm dialog arms
    // `pending_install`; `install_elevate` makes run_loop hand the terminal
    // back to run_app for `sudo -v`, and the op is performed after the
    // auth succeeded (never while a backup/restore run is pending).
    pub(crate) pending_install: Option<crate::tui::install::InstallOp>,
    pub(crate) install_elevate: bool,
    // Inc ⑥ (abort-while-running modal): the dialog's Abort button sets
    // this; run_loop interrupts the running process at the top of the
    // next iteration (it holds the Arc the interrupt functions need).
    pub(crate) pending_abort: bool,
    // B2/Q (Kyo 2026-12-22): the tool preflight gate passed (or the user
    // overrode it via "Start anyway") — the run-start path skips the
    // gate from here on. Reset per process; the gate re-runs on every
    // `y` until it passes, so install-then-retry just works.
    pub(crate) preflight_ok: bool,
    // TUI rework 2026-12-21: the greeting menu (root screen — open at
    // startup in ALL environments, re-openable via ESC from idle mode
    // screens) and the generic modal dialog (confirmations + the future
    // ESC guard). `quit_requested` is the deferred exit flag the menu /
    // dialog set — run_loop checks it at the top of every iteration.
    pub(crate) menu: Option<MenuState>,
    pub(crate) dialog: Option<DialogState>,
    pub(crate) quit_requested: bool,
    // Kyo 14:14: the menu selection scopes the tab bar (only relevant
    // tabs show). Set by menu activation; `st.tab` stays absolute.
    pub(crate) tab_scope: TabScope
}

impl State {
    pub(crate) fn new(profile_ref: Option<String>) -> Self {
        let mut st = State {
            hits: FrameHits::default(),
            // The greeting menu is the root screen: open at startup
            // (concept 2026-12-21 — ALL environments).
            menu: Some(MenuState::new()),
            dialog: None,
            quit_requested: false,
            tab_scope: TabScope::default(),
            pv_mode: PvMode::default(),
            pv_edit: None,
            pv_borg_stage: None,
            pv_page: 0,
            pv_side_scroll: 0,
            pv_last_w: 0,
            pv_focus_side: false,
            // Plan tab first (Kyo, 2026-12-14): the plan is what users came
            // to see — capabilities stay one keypress away.
            tab: 1,
            caps: detect::registry(),
            cap_sel: 0,
            cap_show_hidden: false,
            cap_scroll: 0,
            profile: None,
            profile_err: None,
            plan: None,
            plan_err: None,
            plan_scroll: 0,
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
            // Follow-bottom by default (250454e:2): the backup log tracks
            // the newest line; 0 (top) meant a fresh run opened at the top
            // and new content scrolled in invisibly.
            log_scroll: usize::MAX,
            log_bottom: 0,
            msg: String::new(),
            picker: None,
            switcher: None,
            name_prompt: None,
            field_editor: None,
            needs_name: false,
            name_set_in_editor: false,
            profile_dirty: false,
            profile_edited: false,
            touched: BTreeSet::new(),
            seeded: None,
            active_ref: profile_ref,
            is_root: detect::euid() == 0,
            pending_elevated: false,
            restore: None,
            restore_prompt: None,
            last_restore_day: None,
            restore_scan: None,
            restore_no_source: false,
            restore_baremetal: false,
            restore_baremetal_disk: None,
            // Kyo df2315e#B5: ERASE-arming state — the start path asks for
            // the exact word ERASE once per picked disk (see disks.rs).
            restore_baremetal_armed: false,
            restore_disks: None,
            offline_picker: None,
            offline_mount: None,
            restore_confirm: None,
            restore_running: false,
            log_restore: false,
            restore_pid: None,
            restore_interrupt: false,
            run_pid: None,
            browse: None,
            pending_restore_elevated: None,
            pending_confirm_click: None,
            pending_install: None,
            install_elevate: false,
            pending_abort: false,
            preflight_ok: false,
        };
        st.reload();
        st
    }

    /// (Re)load the profile + rebuild the plan (from `self.active_ref`).
    pub(crate) fn reload(&mut self) {
        if self.profile_dirty {
            self.msg = "reload discarded unsaved profile changes".into();
        }
        self.profile_dirty = false;
        self.profile_edited = false;
        self.touched.clear();
        self.profile = None;
        self.plan = None;
        self.profile_err = None;
        self.plan_err = None;
        self.seeded = None;
        self.needs_name = false;
        // The editor's fields/values belong to the profile being replaced —
        // including an explicitly typed name (name-sync, Kyo 2026-12-14).
        self.name_set_in_editor = false;
        self.field_editor = None;
        // The consolidated view's prompt + borg staging belong to the
        // profile being replaced too (③).
        self.pv_edit = None;
        self.pv_borg_stage = None;
        self.pv_side_scroll = 0;
        self.pv_focus_side = false;
        let ref_owned = self.active_ref.clone();
        match profile::load(ref_owned.as_deref()) {
            Ok((pp, prof)) => {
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
                    format!("profile failed to load: {reason} — full error on the plan tab (2)");
            }
        }
        self.caps = detect::registry();
        if self.cap_sel >= self.visible_cap_idx().len() {
            self.cap_sel = 0;
        }
        // Keep the cursor inside the (possibly shorter) flat row list
        // after a reload / toggle.
        let n = crate::tui::planview::pv_row_count(self);
        if self.plan_sel >= n {
            self.plan_sel = n.saturating_sub(1);
        }
    }

    /// Indices (into `caps`) that are currently visible in the dropdown.
    pub(crate) fn visible_cap_idx(&self) -> Vec<usize> {
        (0..self.caps.len())
            .filter(|&i| self.cap_show_hidden || self.caps[i].applicable)
            .collect()
    }
}
