//! The `keel restore` CLI surface — split out of main.rs (2026-12-18) so
//! the bare-metal provisioning stages can land without growing main.rs
//! further. Day scan (`--scan`), script mode (default: generate
//! RESTORE.sh) and native restore (`--native`).

use anyhow::{bail, Context, Result};
use std::io::{IsTerminal as _, Write as _};

use crate::{mounts, profile, restore, runlog};

/// One `keel restore` invocation — day scan, script mode (default) or native.
pub(crate) struct RestoreArgs<'a> {
    pub(crate) profile: Option<&'a str>,
    pub(crate) scan: Option<&'a std::path::Path>,
    /// e1: find the backup roots automatically (mounted probe + root-only
    /// auto-mount of unmounted backup-device partitions), list the days,
    /// exit. The auto-mount guards are held for the invocation and torn
    /// down on ANY exit (Q③).
    pub(crate) discover: bool,
    pub(crate) day: Option<&'a std::path::Path>,
    pub(crate) out: Option<&'a std::path::Path>,
    pub(crate) emit_script: bool,
    pub(crate) native: bool,
    pub(crate) target_dir: Option<&'a std::path::Path>,
    pub(crate) source: Option<&'a str>,
    pub(crate) method: Option<&'a str>,
    pub(crate) selection: Option<&'a std::path::Path>,
    pub(crate) disk: Option<&'a std::path::Path>,
    /// Stage (d): content re-targeting at a provisioned disk — mount the
    /// captured partitions and run the engine pipeline into them.
    pub(crate) content: Option<&'a std::path::Path>,
    /// Stage (e): post-provisioning — mount the restored root + boot/ESP,
    /// chroot-rebuild initramfs/boot config, queue the SELinux relabel.
    pub(crate) finalize: Option<&'a std::path::Path>,
    /// Stage (g): the WHOLE bare-metal pipeline in one invocation —
    /// provision (a–c) → content (d) → finalize (e+f) at <DISK>, with the
    /// --selection checkboxes applied to the content stage. This is the
    /// TUI/ISO front-door command; the three step flags stay for manual
    /// step-by-step work.
    pub(crate) baremetal: Option<&'a std::path::Path>,
    pub(crate) yes: bool,
    /// Increment 2 (Kyo 2026-12-19): machine mode — ONE JSON RunEvent per
    /// line on stdout (same protocol as `keel run --json-events`), the TUI
    /// restore child's bar source. Plain native restores only; implies
    /// --yes.
    pub(crate) json_events: bool,
}

/// Resolve a user-supplied path to the day dir: accepts the day dir
/// itself, its manifest.yaml, or any path inside it.
fn resolve_day_dir(day: &std::path::Path) -> Result<std::path::PathBuf> {
    let mut day = day.to_path_buf();
    let in_day = |p: &std::path::Path| p.join("manifest.yaml").is_file();
    if !in_day(&day) {
        if day.is_file() {
            // given the manifest.yaml itself
            if day.file_name().map(|n| n == "manifest.yaml").unwrap_or(false) {
                day = day
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .context("manifest.yaml has no day dir")?;
            }
        } else if let Some(parent) = day.parent() {
            if in_day(parent) {
                day = parent.to_path_buf();
            }
        }
    }
    if !in_day(&day) {
        bail!("{} has no manifest.yaml — is this a keel day dir? (or pass --day)", day.display());
    }
    Ok(day)
}

pub(crate) fn cmd_restore(a: &RestoreArgs) -> Result<()> {
    // Flag validation first (pure — see [`validate_restore_flags`]): the
    // modes are mutually exclusive and the native-only flags mean nothing
    // without --native (never silently ignored).
    validate_restore_flags(a)?;

    if let Some(root) = a.scan {
        return cmd_restore_scan(root);
    }
    if a.discover {
        return cmd_restore_discover();
    }
    if a.native {
        return cmd_restore_native(a);
    }

    use std::os::unix::fs::PermissionsExt as _;

    let day = match a.day {
        Some(d) => resolve_day_dir(d)?,
        None => resolve_day_dir(&std::env::current_dir().context("no --day given and no cwd")?)?,
    };

    let script = restore::generate(&day)?;
    let out: std::path::PathBuf = a.out.map(std::path::Path::to_path_buf).unwrap_or_else(|| day.join("RESTORE.sh"));
    std::fs::write(&out, &script).with_context(|| format!("writing {}", out.display()))?;
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755)).ok();

    println!("wrote {}", out.display());
    println!();
    println!("  sanity check:  bash -n {}", out.display());
    println!("  on the live image (as root):\n    cd {}\n    ./RESTORE.sh --disk /dev/<target-disk> [--yes]", day.display());
    Ok(())
}

/// Pure flag validation (no IO) — extracted so the unit tests can pin the
/// flag combinations without touching the filesystem.
fn validate_restore_flags(a: &RestoreArgs) -> Result<()> {
    if a.scan.is_some() && a.discover {
        // Both list-and-exit modes — name the conflict explicitly.
        bail!("--scan and --discover cannot be combined — both only list day dirs");
    }
    if a.scan.is_some() || a.discover {
        // --scan/--discover list day dirs and exit — they are not restore
        // modes, so no other restore flag may ride along (never silently
        // ignored).
        let mode = if a.scan.is_some() { "--scan" } else { "--discover" };
        for (flag, given) in [
            ("--day", a.day.is_some()),
            ("--native", a.native),
            ("--emit-script", a.emit_script),
            ("--out", a.out.is_some()),
            ("--target-dir", a.target_dir.is_some()),
            ("--source", a.source.is_some()),
            ("--method", a.method.is_some()),
            ("--selection", a.selection.is_some()),
            ("--disk", a.disk.is_some()),
            ("--content", a.content.is_some()),
            ("--finalize", a.finalize.is_some()),
            ("--baremetal", a.baremetal.is_some()),
            ("--yes", a.yes),
            ("--json-events", a.json_events),
        ] {
            if given {
                bail!("{flag} cannot be combined with {mode} — {mode} only lists day dirs");
            }
        }
        return Ok(());
    }
    if a.native && a.emit_script {
        bail!("--native and --emit-script are mutually exclusive — pick one mode");
    }
    for (flag, given) in [
        ("--target-dir", a.target_dir.is_some()),
        ("--source", a.source.is_some()),
        ("--method", a.method.is_some()),
        ("--disk", a.disk.is_some()),
        ("--content", a.content.is_some()),
        ("--finalize", a.finalize.is_some()),
        ("--baremetal", a.baremetal.is_some()),
        ("--yes", a.yes),
        ("--json-events", a.json_events),
    ] {
        if given && !a.native {
            bail!("{flag} needs --native (script mode just writes RESTORE.sh)");
        }
    }
    // --baremetal is the whole-pipeline mode: the step flags and the
    // content-mode narrowing flags are its parts/alternatives — never
    // combined (--selection IS allowed: the TUI's checkbox handoff).
    if a.baremetal.is_some()
        && (a.disk.is_some()
            || a.content.is_some()
            || a.finalize.is_some()
            || a.target_dir.is_some()
            || a.source.is_some()
            || a.method.is_some())
    {
        bail!("--baremetal runs the whole pipeline (provision → content → finalize) — it cannot be combined with --disk/--content/--finalize/--target-dir/--source/--method (--selection is fine)");
    }
    // --disk = bare-metal provisioning mode (stages a+b+c): it recreates
    // the layout and stops — content re-targeting is --content (stage d),
    // a separate invocation so the destructive step stays atomic.
    if a.disk.is_some()
        && (a.target_dir.is_some() || a.source.is_some() || a.method.is_some() || a.selection.is_some() || a.content.is_some() || a.finalize.is_some())
    {
        bail!("--disk (provisioning mode) recreates the layout only — run `--native --content <disk>` afterwards for the content (stage d)");
    }
    // The step flags run in order — --disk (a–c), then --content (d),
    // then --finalize (e) — never together (the confirm prompts differ
    // and each step assumes the previous one landed). --baremetal IS the
    // combination, run internally in that order.
    if a.disk.is_some() && a.content.is_some() {
        bail!("--disk and --content are separate steps — run --disk first, then --content <disk>");
    }
    if a.content.is_some() && a.finalize.is_some() {
        bail!("--content and --finalize are separate steps — run --content first, then --finalize <disk>");
    }
    if a.out.is_some() && a.native {
        bail!("--out is script-mode only (where to write RESTORE.sh)");
    }
    // Increment 2 scope: the JSON event protocol covers the PLAIN native
    // restore (target-dir/selection) AND the bare-metal pipeline (Kyo
    // field report 2026-12-19: live-env restores force baremetal — he
    // saw NO bars there; the content stage now carries the sink, so the
    // TUI draws real per-source + run-total bars). The stage text stream
    // (provision/finalize printlns) rides along as plain lines — the
    // TUI's hybrid pump renders non-JSON lines as neutral log lines.
    // The single-stage modes (--disk/--content/--finalize) still reject
    // it: they are CLI stepping stones, the TUI never spawns them.
    if a.json_events && (a.disk.is_some() || a.content.is_some() || a.finalize.is_some()) {
        bail!("--json-events covers the plain native restore and --baremetal — not the single-stage modes (--disk/--content/--finalize)");
    }
    Ok(())
}

/// P9 day scan: list the keel day dirs under a backup root, newest first.
/// The ISO front door — on a live image keel has no cwd day dir, so the
/// backup SSD's mount is the entry point and the scan finds the days.
fn cmd_restore_scan(root: &std::path::Path) -> Result<()> {
    let days = restore::scan::scan_backups(root)?;
    println!("backup root : {}", root.display());
    if days.is_empty() {
        println!(
            "no keel day dirs found (searching for manifest.yaml, max depth {})",
            restore::scan::MAX_DEPTH
        );
        return Ok(());
    }
    println!("found {} day dir(s), newest first:\n", days.len());
    for (i, d) in days.iter().enumerate() {
        let completed = d.completed_utc.as_deref().unwrap_or("?");
        let host = d.host.as_deref().unwrap_or("?");
        let state = match d.complete {
            Some(true) => "complete",
            Some(false) => "INCOMPLETE",
            None => "manifest unreadable",
        };
        let sources = match d.source_count {
            Some(n) => format!("{n} source(s)"),
            None => "? sources".to_string(),
        };
        println!(
            "  {:>2}. {}  {}  {}  {}  {}",
            i + 1,
            completed,
            host,
            state,
            sources,
            d.day_dir.display()
        );
    }
    println!("\nrestore one with: keel restore --day <path> [--native]");
    Ok(())
}

/// e1 day-scan discovery: find the backup roots automatically (mounted
/// probe + root-only auto-mount of unmounted backup-device partitions),
/// list every day dir found, newest first. The auto-mount guards are held
/// for the invocation and dropped on ANY exit — Q③: keel mounted it,
/// keel unmounts it (the listing is informational; for an interactive
/// session use the TUI, which keeps the mounts for its whole life).
fn cmd_restore_discover() -> Result<()> {
    let (roots, _guards, notes) = restore::discover::discover()?;
    for n in &notes {
        println!("note: {n}");
    }
    if roots.is_empty() {
        println!(
            "no keel day dirs found on any backup root (searching for manifest.yaml, max depth {})",
            restore::scan::MAX_DEPTH
        );
        println!("hint: mount the backup drive, or point --scan at its root");
        return Ok(());
    }
    let total: usize = roots.iter().map(|r| r.days.len()).sum();
    println!("found {total} day dir(s) on {} root(s), newest first:\n", roots.len());
    for r in &roots {
        let am = if r.auto_mounted { "  (auto-mounted read-only by keel)" } else { "" };
        println!("backup root : {}{am}", r.root.display());
        for (i, d) in r.days.iter().enumerate() {
            let completed = d.completed_utc.as_deref().unwrap_or("?");
            let host = d.host.as_deref().unwrap_or("?");
            let state = match d.complete {
                Some(true) => "complete",
                Some(false) => "INCOMPLETE",
                None => "manifest unreadable",
            };
            let sources = match d.source_count {
                Some(n) => format!("{n} source(s)"),
                None => "? sources".to_string(),
            };
            println!(
                "  {:>2}. {}  {}  {}  {}  {}",
                i + 1,
                completed,
                host,
                state,
                sources,
                d.day_dir.display()
            );
        }
        println!();
    }
    println!("restore one with: keel restore --day <path> [--native]");
    println!("(auto-mounted roots are unmounted when this command exits — the TUI keeps them for the session)");
    Ok(())
}

/// Load the profile's `env_file` secrets into the environment, so borg
/// steps find BORG_PASSPHRASE/BORG_PASSCOMMAND (field-test bug #04).
///
/// Explicit `--profile`: a missing/broken profile is a hard error — the
/// user asked for it. No `--profile`: native restore stays self-contained
/// (the day dir is the input), but when a default profile exists and names
/// an env_file, its secrets are loaded — the same posture `keel run` takes.
fn load_profile_secrets(profile_ref: Option<&str>) -> Result<()> {
    let prof = match profile_ref {
        Some(_) => Some(profile::load(profile_ref)?.1),
        None => profile::load(None).map(|(_, p)| p).ok(),
    };
    let Some(prof) = prof else { return Ok(()) };
    let Some(envf) = &prof.env_file else { return Ok(()) };
    // expand_home: under sudo, HOME is /root — `~` must resolve against the
    // INVOKING user's home (#11, same fix as the run path).
    let p = profile::expand_home(envf);
    let keys = profile::load_env_file(&p)?;
    eprintln!(
        "env file loaded: {} ({} secret key{})",
        p.display(),
        keys.len(),
        if keys.len() == 1 { "" } else { "s" }
    );
    Ok(())
}

/// Pure: the TUI's checkbox handoff must match the day ON DISK — every
/// selected name exists, and every selected method is RESTORABLE on that
/// source (ok + payload present). Called BEFORE the wipe in the
/// --baremetal pipeline: a stale selection fails fast instead of
/// destroying a disk and then erroring (the one-shot selection file is
/// only deleted AFTER a successful parse — a validation failure here
/// happens before any destructive step, so nothing is touched).
pub(crate) fn validate_selection(day: &restore::native::NativeDay, sel: &[restore::native::dryrun::SelectedSource]) -> Result<()> {
    for s in sel {
        let src = day
            .sources
            .iter()
            .find(|x| x.name == s.name)
            .with_context(|| {
                let names: Vec<&str> = day.sources.iter().map(|x| x.name.as_str()).collect();
                format!("selection names source '{}' — this day has: {}", s.name, names.join(", "))
            })?;
        let options: Vec<&str> = src.methods.iter().map(|m| m.engine.as_str()).collect();
        let m = src
            .methods
            .iter()
            .find(|m| m.engine == s.method)
            .with_context(|| {
                format!("source '{}' has no method '{}' (options: {})", s.name, s.method, options.join(", "))
            })?;
        if !m.restorable() {
            bail!(
                "source '{}' method '{}' is not restorable ({} — failed at backup time or payload pruned)",
                s.name, s.method, m.error.as_deref().unwrap_or("payload missing")
            );
        }
    }
    Ok(())
}

/// Stage (g): provision (a–c) → content (d) → finalize (e+f) in ONE
/// invocation — the TUI's bare-metal flow and the ISO front door. One
/// confirm covers the whole pipeline (`--yes` skips — the TUI confirmed
/// already); each step's own confirm is bypassed with `yes: true`.
///
/// Order matters and is locked: the wipe/layout MUST land before the
/// content, and the content before the chroot. A failure stops the
/// pipeline at the failing step (Q③ unmounts everything on any exit);
/// the remaining steps are the user's call to re-run (each step is
/// re-runnable).
fn cmd_restore_baremetal(
    day: &std::path::Path,
    disk: &std::path::Path,
    a: &RestoreArgs,
    runlog: &std::sync::Arc<std::sync::Mutex<runlog::RunLog>>,
    dest_log_err: Option<&str>,
) -> Result<()> {
    let nd = restore::native::load_day(day)?;
    let spec = restore::native::provision::load(day)?.context(
        "this day carries no gpt capture — cannot bare-metal restore (re-run the backup with a gpt source)",
    )?;
    // Selection: the one-shot JSON handoff (same read-then-delete shape
    // as the content path). Validated BEFORE the wipe — a stale
    // selection must never destroy a disk.
    let selection = match a.selection {
        Some(p) => {
            let raw = std::fs::read_to_string(p)
                .with_context(|| format!("reading --selection {}", p.display()))?;
            let sf: restore::native::dryrun::SelectionFile = serde_json::from_str(&raw)
                .with_context(|| format!("parsing --selection {}", p.display()))?;
            let _ = std::fs::remove_file(p);
            Some(sf.sources)
        }
        None => None,
    };
    if let Some(sel) = &selection {
        validate_selection(&nd, sel)?;
    }
    // Stage (g) field bug (lab-pc 2026-12-19): the content stage drops
    // off-disk (MANUAL) sources and gpt/efi items from the pipeline day —
    // a selection carrying them would fail AFTER the wipe. Filter HERE
    // (pre-wipe, locked design: validation before destruction) so the
    // confirm banner is honest and the run cannot die mid-content.
    let selection = if let Some(sel) = selection {
        let dp = restore::native::provision_content::placement_table(day, &spec)?;
        let (kept, dropped) =
            restore::native::provision_content::filter_baremetal_selection(&nd, &dp.part_of, sel);
        for (name, why) in &dropped {
            println!("  SKIP: '{name}' — {why}");
        }
        Some(kept)
    } else {
        None
    };

    // One confirm for the whole pipeline (interactive only; --yes and
    // piped invocations follow their established shapes).
    if !a.yes {
        if !std::io::stdin().is_terminal() {
            bail!("--baremetal needs a terminal to confirm — re-interactive, or pass --yes");
        }
        println!();
        println!("===============================================================");
        println!("  BARE-METAL RESTORE — provision → content → finalize");
        println!("  day:  {} — host {}", day.display(), nd.host);
        println!("  disk: {disk:?} — ALL DATA ON IT WILL BE ERASED");
        match &selection {
            Some(sel) => {
                println!("  restore: {} selected source(s)", sel.len());
                for s in sel {
                    println!("           - {} [{}]", s.name, s.method);
                }
            }
            None => println!("  restore: ALL sources that place on this disk"),
        }
        println!("===============================================================");
        print!("Erase {disk:?} and restore? [y/N] ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            bail!("confirmation not given — nothing was touched");
        }
    }

    // Increment 2 extension (Kyo field report 2026-12-19): the TUI spawns
    // the bare-metal child with --json-events and draws the bars from it.
    // The CONTENT stage carries the sink (per-source bars — the long part
    // of the run); the provision/finalize stage text streams as plain
    // stdout lines (the TUI's hybrid pump renders them as neutral log
    // lines — stdout is NOT required to be JSON-clean in this mode).
    // The sink also feeds the runlog (same wrap as the plain path).
    let content_events: Option<crate::plan::EventArc> = if a.json_events {
        let sink: crate::plan::EventArc = std::sync::Arc::new(std::sync::Mutex::new(
            |e: &crate::plan::RunEvent| {
                let mut out = std::io::stdout();
                if let Ok(s) = serde_json::to_string(e) {
                    let _ = writeln!(out, "{s}");
                    let _ = out.flush();
                }
            },
        ));
        let sink = runlog::wrap(sink, runlog.clone());
        crate::plan::emit(&sink, &crate::plan::RunEvent::DayDir(day.display().to_string()));
        // Log-path visibility (Kyo 2026-12-19): NAME both log files on the
        // event stream — the TUI renders the note, the wrap writes it into
        // the logs themselves. No more "where is my log?".
        note_log_paths(&sink, runlog, dest_log_err);
        Some(sink)
    } else {
        None
    };

    restore::native::provision::run_provision(day, disk, true)?;
    restore::native::provision_content::run_content(day, disk, true, selection, content_events)?;
    restore::native::provision_boot::run_finalize(day, disk, true)?;
    Ok(())
}

/// Native restore (P8): load the day, render the per-source plan, then
/// execute it. `--yes` runs straight away; interactively the same
/// `Proceed? [y/N]` confirm `keel run` uses gates the run; piped/CI
/// invocations (no terminal on stdin) get the plan and stop — the behavior
/// scripts relied on since 8a.
///
/// Before the confirm prompt, `prepare` write-probes every step's target as
/// the current uid and `announce` prints the non-root note + the list of
/// root-skipped steps — so the user consents with full knowledge (Kyo's
/// requirement, 2026-12-15). Probing creates target dirs (side effect of an
/// aborted run: empty dirs at worst, never restored data).
fn cmd_restore_native(a: &RestoreArgs) -> Result<()> {
    // Q③ (Kyo 2026-12-18): the unmount-on-ANY-exit session — run lock (so
    // the startup sweep can never touch a concurrently running keel's live
    // mounts), signal handlers (SIGINT/SIGTERM → cleanup), and the sweep of
    // stale /mnt/keel-* from uncatchable exits. Root-only: non-root restores
    // cannot mount anything and have no /run access (mounts::enter_restore_session).
    let _session = mounts::enter_restore_session()?;
    let day = match a.day {
        Some(d) => resolve_day_dir(d)?,
        None => resolve_day_dir(&std::env::current_dir().context("no --day given and no cwd")?)?,
    };
    // b1 (Kyo 2026-12-19): persistent run log — the restore path never
    // called runlog::begin (only the backup entries did), so restore runs
    // left NO log anywhere and the TUI's stream was the only record
    // (uncopyable). Same two files as capture: /var/log/keel +
    // <day>/keel-restore-run.log (per-kind name, Kyo 2026-12-20).
    // Best effort — never fails a run.
    let runlog =
        runlog::begin(a.profile.map(std::path::Path::new), false, a.json_events, "keel-restore-run.log");
    // Did the day-dir log open? (Kyo 2026-12-19: "a log is STILL not
    // created anywhere" — the restore child now NAMES both log files on
    // the event stream, so their whereabouts are visible in the TUI log
    // panel instead of a stderr warning that scrolls away.)
    let mut dest_log_err: Option<String> = None;
    {
        let mode = if a.baremetal.is_some() {
            "baremetal"
        } else if a.disk.is_some() {
            "provision"
        } else if a.content.is_some() {
            "content"
        } else if a.finalize.is_some() {
            "finalize"
        } else {
            "native"
        };
        if let Ok(mut l) = runlog.lock() {
            l.note(&format!("RESTORE mode: {mode} — day {}", day.display()));
            // Kyo 2026-12-19 (runlog visibility): surface a failed dest-log
            // open — restores from a read-only discover mount used to leave
            // no log anywhere persistent and no hint why (open failed
            // silently). Never fatal: the run proceeds regardless.
            if let Err(e) = l.open_dest(&day) {
                eprintln!("warning: restore log could not be written to {e} (source mounted read-only?)");
                dest_log_err = Some(e);
            }
        }
    }
    let r = cmd_restore_native_inner(a, day, &runlog, dest_log_err.as_deref());
    if let Err(e) = &r {
        if let Ok(mut l) = runlog.lock() {
            l.note(&format!("RUN FAILED: {e:#}"));
        }
    }
    r
}

/// One Note naming both run-log files (Kyo 2026-12-19: "a log is STILL not
/// created anywhere" — the restore child now says WHERE its logs are, on
/// the event stream itself, so the TUI log panel carries the answer).
fn note_log_paths(
    sink: &crate::plan::EventArc,
    runlog: &std::sync::Arc<std::sync::Mutex<runlog::RunLog>>,
    dest_log_err: Option<&str>,
) {
    // Read the paths + format the message UNDER the lock, then DROP it
    // BEFORE emitting. The sink is the runlog-wrapped sink: emitting
    // through it locks the SAME Mutex<RunLog> to log the event first —
    // holding the guard across the emit deadlocked the child (std Mutex
    // is not reentrant; Kyo field report 2026-12-19: "nothing is showing,
    // restore running — streaming…", child asleep at 0:00 CPU).
    let msg = {
        let l = runlog.lock();
        let Ok(l) = l else { return };
        let (lp, dp) = l.paths();
        let lp = lp.map(|p| p.display().to_string()).unwrap_or_else(|| "(none)".into());
        match dest_log_err {
            Some(e) => format!(
                "⚠ restore day-dir log could NOT be written ({e}) — only the local log exists: {lp}"
            ),
            None => {
                let dp = dp.map(|p| p.display().to_string()).unwrap_or_else(|| "(none)".into());
                format!("run log: local {lp} · dest {dp}")
            }
        }
    };
    crate::plan::emit(sink, &crate::plan::RunEvent::Note(msg));
}

fn cmd_restore_native_inner(
    a: &RestoreArgs,
    day: std::path::PathBuf,
    runlog: &std::sync::Arc<std::sync::Mutex<runlog::RunLog>>,
    dest_log_err: Option<&str>,
) -> Result<()> {
    // Stage (g): the WHOLE bare-metal pipeline in one invocation — the
    // TUI/ISO front door. Provision (a–c) → content (d) → finalize (e+f).
    // The selection is validated against the day BEFORE anything
    // destructive runs. (--json-events is rejected up front by
    // `validate_restore_flags` — the bare-metal stages stream text.)
    if let Some(disk) = a.baremetal {
        return cmd_restore_baremetal(&day, disk, a, runlog, dest_log_err);
    }
    // Bare-metal provisioning mode (stages a+b+c, Kyo's locked design
    // 2026-12-18): --disk wipes the target, recreates the captured GPT
    // layout + filesystems + btrfs subvolume layout, then stops. Content
    // re-targeting is the separate --content step (stage d) — the two stay
    // separate invocations so the destructive step stays atomic. The Q③
    // session above (run lock, signal handlers, stale-mount sweep) covers
    // this path.
    if let Some(disk) = a.disk {
        return restore::native::provision::run_provision(&day, disk, a.yes);
    }
    // Bare-metal content re-targeting (stage d): mount the captured
    // partitions of the provisioned disk and run the engine pipeline into
    // them (btrfs-send placeholders cleared, default subvol re-pointed).
    if let Some(disk) = a.content {
        return restore::native::provision_content::run_content(&day, disk, a.yes, None, None);
    }
    // Bare-metal post-provisioning (stage e): mount the restored root +
    // boot/ESP partitions, chroot-rebuild initramfs/boot config, queue the
    // SELinux relabel.
    if let Some(disk) = a.finalize {
        return restore::native::provision_boot::run_finalize(&day, disk, a.yes);
    }
    // #04 (bedroom-pc field test): the borg step needs BORG_PASSPHRASE —
    // `keel run` loads it from the profile's env_file, restore never did.
    // Load BEFORE the plan renders so every borg-touching step sees it.
    load_profile_secrets(a.profile)?;
    let d = restore::load_day(&day)?;
    // 8e.2: the TUI's per-source selection arrives as a JSON file. Read it
    // once, then delete it — it's a one-shot handoff, not a config file.
    let selection = match a.selection {
        Some(p) => {
            let raw = std::fs::read_to_string(p)
                .with_context(|| format!("reading --selection {}", p.display()))?;
            let sf: restore::native::dryrun::SelectionFile = serde_json::from_str(&raw)
                .with_context(|| format!("parsing --selection {}", p.display()))?;
            let _ = std::fs::remove_file(p);
            Some(sf.sources)
        }
        None => None,
    };
    let opts = restore::native::dryrun::NativeOpts {
        target_dir: a.target_dir.map(std::path::Path::to_path_buf),
        source: a.source.map(str::to_string),
        method: a.method.map(str::to_string),
        selection,
    };
    // Increment 2 (Kyo 2026-12-19): machine mode — ONE JSON RunEvent per
    // line on stdout, exactly like `keel run --json-events`; the TUI
    // restore child consumes it and draws the bars (capture parity). The
    // plan render + status lines become events; announce/diagnostics stay
    // on stderr. Implies --yes (a machine consumer already confirmed).
    // No Done event fires — completion rides the exit code (the TUI's
    // finish_restore owns the outcome, interruption included).
    if a.json_events {
        let sink: crate::plan::EventArc = std::sync::Arc::new(std::sync::Mutex::new(
            |e: &crate::plan::RunEvent| {
                let mut out = std::io::stdout();
                if let Ok(s) = serde_json::to_string(e) {
                    let _ = writeln!(out, "{s}");
                    let _ = out.flush();
                }
            },
        ));
        let sink = runlog::wrap(sink, runlog.clone());
        crate::plan::emit(&sink, &crate::plan::RunEvent::DayDir(day.display().to_string()));
        note_log_paths(&sink, runlog, dest_log_err);
        let prepared = restore::native::exec::prepare(&d, &opts)?;
        prepared.announce();
        return prepared.with_sink(sink).run();
    }
    // Plain (non-JSON) path: stdout is free text — print the log paths.
    {
        let l = runlog.lock();
        if let Ok(l) = l {
            let (lp, dp) = l.paths();
            println!("run log: local {} · dest {}", lp.map(|p| p.display().to_string()).unwrap_or_else(|| "(none)".into()), dp.map(|p| p.display().to_string()).unwrap_or_else(|| "(none)".into()));
        }
    }
    let text = restore::native::dryrun::render(&d, &opts)?;
    println!("{text}");
    if !a.yes {
        if !std::io::stdin().is_terminal() {
            println!("(plan only — re-run with --yes to execute)");
            return Ok(());
        }
        // Probe + announce BEFORE the prompt: the user consents knowing
        // exactly what will run and what gets skipped for lack of root.
        let prepared = restore::native::exec::prepare(&d, &opts)?;
        prepared.announce();
        print!("Proceed? [y/N] ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let t = line.trim();
        if !t.eq_ignore_ascii_case("y") && !t.eq_ignore_ascii_case("yes") {
            println!("aborted — nothing was restored");
            return Ok(());
        }
        prepared.run()
    } else {
        restore::native::exec::execute(&d, &opts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restore::native::{NativeMethod, NativeSource};
    use crate::restore::native::dryrun::SelectedSource;

    fn nsrc(name: &str, engines: &[(&str, bool, bool)]) -> NativeSource {
        NativeSource {
            name: name.into(),
            captured: "/x".into(),
            category: "os".into(),
            kind: "tree".into(),
            subvol: None,
            methods: engines
                .iter()
                .map(|(e, ok, present)| NativeMethod {
                    engine: (*e).into(),
                    ok: *ok,
                    payload: None,
                    payload_present: *present,
                    repo: None,
                    archive: None,
                    snapshot: None,
                    error: if *ok { None } else { Some("failed at backup time".into()) },
                    raw_bytes: None,
                })
                .collect(),
            bare_metal: false,
            esp: false,
        }
    }

    fn day(sources: Vec<NativeSource>) -> restore::native::NativeDay {
        restore::native::NativeDay {
            day_dir: std::path::PathBuf::from("/day"),
            host: "testbox".into(),
            completed_utc: "2026-12-19T00:00:00Z".into(),
            complete: true,
            sources,
        }
    }

    fn sel(name: &str, method: &str) -> SelectedSource {
        SelectedSource { name: name.into(), method: method.into(), target: None }
    }

    /// All-empty RestoreArgs — the flag-validation tests flip single fields.
    fn ra() -> RestoreArgs<'static> {
        RestoreArgs {
            profile: None,
            scan: None,
            discover: false,
            day: None,
            out: None,
            emit_script: false,
            native: false,
            target_dir: None,
            source: None,
            method: None,
            selection: None,
            disk: None,
            content: None,
            finalize: None,
            baremetal: None,
            yes: false,
            json_events: false,
        }
    }

    // Increment 2 (2026-12-19): --json-events flag validation (pure — no IO).
    #[test]
    fn json_events_requires_native() {
        let mut a = ra();
        a.json_events = true;
        let e = validate_restore_flags(&a).unwrap_err();
        let t = format!("{e:#}");
        assert!(t.contains("--json-events") && t.contains("--native"), "{t}");
    }

    #[test]
    fn json_events_allows_baremetal_rejects_step_modes() {
        // Kyo field report 2026-12-19: live-env restores force baremetal —
        // the TUI spawns THAT child with --json-events (content-stage
        // bars). --baremetal must be allowed now.
        let mut a = ra();
        a.native = true;
        a.json_events = true;
        a.baremetal = Some(std::path::Path::new("/dev/null"));
        assert!(validate_restore_flags(&a).is_ok(), "--json-events + --baremetal must pass");
        // …but every single-stage flag still bails (CLI stepping stones;
        // the TUI never spawns them with events).
        for set in [
            "disk",
            "content",
            "finalize",
        ] {
            let mut b = ra();
            b.native = true;
            b.json_events = true;
            match set {
                "disk" => b.disk = Some(std::path::Path::new("/dev/null")),
                "content" => b.content = Some(std::path::Path::new("/dev/null")),
                _ => b.finalize = Some(std::path::Path::new("/dev/null")),
            }
            assert!(validate_restore_flags(&b).is_err(), "--json-events + --{set} must bail");
        }
    }

    #[test]
    fn json_events_rejects_scan() {
        let mut a = ra();
        a.scan = Some(std::path::Path::new("/tmp"));
        a.json_events = true;
        let e = validate_restore_flags(&a).unwrap_err();
        assert!(format!("{e:#}").contains("--scan"), "{e:#}");
    }

    // e1 (2026-12-19): --discover is a list-and-exit mode like --scan —
    // every other restore flag must bail, and --scan+--discover bail too.
    #[test]
    fn discover_rejects_every_other_flag() {
        for set in [
            "scan", "day", "native", "emit_script", "out", "target_dir", "source",
            "method", "selection", "disk", "content", "finalize", "baremetal",
        ] {
            let mut a = ra();
            a.discover = true;
            match set {
                "scan" => a.scan = Some(std::path::Path::new("/tmp")),
                "day" => a.day = Some(std::path::Path::new("/tmp/day")),
                "native" => a.native = true,
                "emit_script" => a.emit_script = true,
                "out" => a.out = Some(std::path::Path::new("/tmp/o")),
                "target_dir" => a.target_dir = Some(std::path::Path::new("/tmp/t")),
                "source" => a.source = Some("1"),
                "method" => a.method = Some("tar"),
                "selection" => a.selection = Some(std::path::Path::new("/tmp/s")),
                "disk" => a.disk = Some(std::path::Path::new("/dev/null")),
                "content" => a.content = Some(std::path::Path::new("/dev/null")),
                "finalize" => a.finalize = Some(std::path::Path::new("/dev/null")),
                "baremetal" => a.baremetal = Some(std::path::Path::new("/dev/null")),
                _ => unreachable!(),
            }
            let e = validate_restore_flags(&a).unwrap_err();
            let t = format!("{e:#}");
            assert!(t.contains("--discover"), "--discover + --{set} must name the mode: {t}");
        }
        // --yes / --json-events ride along the same rule
        let mut a = ra();
        a.discover = true;
        a.yes = true;
        assert!(validate_restore_flags(&a).is_err(), "--discover + --yes must bail");
        let mut a = ra();
        a.discover = true;
        a.json_events = true;
        assert!(validate_restore_flags(&a).is_err(), "--discover + --json-events must bail");
    }

    #[test]
    fn discover_alone_passes() {
        let mut a = ra();
        a.discover = true;
        assert!(validate_restore_flags(&a).is_ok());
    }

    #[test]
    fn json_events_with_native_passes() {
        let mut a = ra();
        a.native = true;
        a.json_events = true;
        a.day = Some(std::path::Path::new("/tmp/day"));
        assert!(validate_restore_flags(&a).is_ok());
    }

    #[test]
    fn validate_selection_accepts_restorable_picks() {
        let d = day(vec![
            nsrc("rootfs", &[("btrfs-send", true, true), ("tar", true, true)]),
            nsrc("home", &[("squashfs", true, true)]),
        ]);
        let sel = vec![sel("rootfs", "tar"), sel("home", "squashfs")];
        assert!(validate_selection(&d, &sel).is_ok());
    }

    #[test]
    fn validate_selection_rejects_unknown_name() {
        let d = day(vec![nsrc("rootfs", &[("tar", true, true)])]);
        let e = validate_selection(&d, &[sel("nosuch", "tar")]).unwrap_err();
        assert!(format!("{e:#}").contains("nosuch"), "{e:#}");
    }

    #[test]
    fn validate_selection_rejects_unknown_method() {
        let d = day(vec![nsrc("rootfs", &[("tar", true, true)])]);
        let e = validate_selection(&d, &[sel("rootfs", "borg")]).unwrap_err();
        let t = format!("{e:#}");
        assert!(t.contains("borg") && t.contains("tar"), "{t}");
    }

    #[test]
    fn validate_selection_rejects_unrestorable_method() {
        let d = day(vec![nsrc("rootfs", &[("tar", true, false)])]); // payload pruned
        let e = validate_selection(&d, &[sel("rootfs", "tar")]).unwrap_err();
        assert!(format!("{e:#}").contains("not restorable"), "{e:#}");
        let d2 = day(vec![nsrc("rootfs", &[("borg", false, false)])]); // failed capture
        let e2 = validate_selection(&d2, &[sel("rootfs", "borg")]).unwrap_err();
        assert!(format!("{e2:#}").contains("not restorable"), "{e2:#}");
    }
}
