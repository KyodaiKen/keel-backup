//! The `keel restore` CLI surface — split out of main.rs (2026-12-18) so
//! the bare-metal provisioning stages can land without growing main.rs
//! further. Day scan (`--scan`), script mode (default: generate
//! RESTORE.sh) and native restore (`--native`).

use anyhow::{bail, Context, Result};
use std::io::{IsTerminal as _, Write as _};

use crate::{mounts, profile, restore};

/// One `keel restore` invocation — day scan, script mode (default) or native.
pub(crate) struct RestoreArgs<'a> {
    pub(crate) profile: Option<&'a str>,
    pub(crate) scan: Option<&'a std::path::Path>,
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
    pub(crate) yes: bool,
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
    // Flag validation: the two modes are mutually exclusive, and the
    // native-only flags mean nothing without --native (never silently
    // ignored).
    if a.scan.is_some() {
        // --scan lists day dirs and exits — it is not a restore mode, so
        // no other restore flag may ride along (never silently ignored).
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
            ("--yes", a.yes),
        ] {
            if given {
                bail!("{flag} cannot be combined with --scan — --scan only lists day dirs");
            }
        }
        return cmd_restore_scan(a.scan.expect("checked above"));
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
        ("--yes", a.yes),
    ] {
        if given && !a.native {
            bail!("{flag} needs --native (script mode just writes RESTORE.sh)");
        }
    }
    // --disk = bare-metal provisioning mode (stages a+b+c): it recreates
    // the layout and stops — content re-targeting is --content (stage d),
    // a separate invocation so the destructive step stays atomic.
    if a.disk.is_some()
        && (a.target_dir.is_some() || a.source.is_some() || a.method.is_some() || a.selection.is_some() || a.content.is_some() || a.finalize.is_some())
    {
        bail!("--disk (provisioning mode) recreates the layout only — run `--native --content <disk>` afterwards for the content (stage d)");
    }
    // The bare-metal flow runs in order — --disk (a–c), then --content
    // (d), then --finalize (e) — never together (the confirm prompts
    // differ and each step assumes the previous one landed).
    if a.disk.is_some() && a.content.is_some() {
        bail!("--disk and --content are separate steps — run --disk first, then --content <disk>");
    }
    if a.content.is_some() && a.finalize.is_some() {
        bail!("--content and --finalize are separate steps — run --content first, then --finalize <disk>");
    }
    if a.out.is_some() && a.native {
        bail!("--out is script-mode only (where to write RESTORE.sh)");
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
        return restore::native::provision_content::run_content(&day, disk, a.yes);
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
