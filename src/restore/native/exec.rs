//! Native restore execution (P8 Inc 8b): tar / plain / squashfs run via
//! `std::process::Command`, with the same progress-bar idiom `keel run`
//! uses (indicatif MultiProgress, one bar per step). btrfs-send (8c) and
//! borg (8d) are reported as deferred with a pointer — never silently
//! fallen back to another engine (the methods differ semantically: a btrfs
//! stream recreates subvolume structure, tar does not).
//!
//! Pipeline shapes mirror the RESTORE.sh generator (gen/content.rs) and the
//! dry-run renderer, so the preview never lies about the run:
//! `zstd -dc <art> | tar -x -C <target> --numeric-owner` (+ `--same-owner`
//! when root), `unsquashfs -d <target> <art>`, `cp -a <dir>/. <target>/`.
//! The tar pipeline is the restore-direction twin of `engine::tar`'s capture
//! pipeline (pump thread counting raw bytes).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use super::dryrun::{self, NativeOpts};
use super::{DEFERRED_ENGINES, NativeDay, NativeMethod};
use crate::detect::which;
use crate::engine::proc::stderr_text;

/// Spinner frames, same set as `cmd_run`'s bars.
const TICKS: &str = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏";

/// One resolved restore job: source → method → payload → target.
#[derive(Debug)]
struct Step {
    name: String,
    engine: String,
    /// Artifact (tar/squashfs/btrfs stream) or capture dir (plain). None
    /// for borg (the repo is the payload) — deferred engines never need it.
    payload: Option<PathBuf>,
    /// Resolved target dir (`--target-dir` override, else captured path).
    target: PathBuf,
    /// Manifest `raw_bytes` — the finite progress-bar total for tar.
    raw_total: Option<u64>,
}

/// Resolve the selection into concrete steps. Pure — no binaries run, no
/// dirs are created; the selection tests live here.
///
/// Rules:
/// - bare-metal sources (gpt/efi) are skipped — RESTORE.sh territory;
/// - an explicit `--source` selection must be fully restorable, else bail
///   (the user asked for exactly that thing — silent skips would confuse);
/// - full-day mode skips sources without a restorable method (the plan
///   printed before the run already said so) and KEEPS deferred engines as
///   steps — `execute` reports them as deferred instead of killing the run.
fn build_steps(day: &NativeDay, opts: &NativeOpts) -> Result<Vec<Step>> {
    let sel_idx = match &opts.source {
        Some(s) => Some(dryrun::resolve_source(day, s)?),
        None => None,
    };
    if opts.method.is_some() && sel_idx.is_none() {
        bail!("--method needs --source (a method belongs to one source)");
    }

    let mut steps = Vec::new();
    for (i, src) in day.sources.iter().enumerate() {
        if let Some(si) = sel_idx {
            if i != si {
                continue;
            }
        }
        if src.bare_metal {
            if sel_idx.is_some() {
                bail!(
                    "source '{}' is a bare-metal item (gpt/efi) — RESTORE.sh territory, native restore has nothing to do here",
                    src.name
                );
            }
            continue;
        }
        // `--method` only ever arrives together with `--source` (checked
        // above), so the explicit-method branch is always an explicit pick
        // and must fail fast; the preferred pick is restorable by definition.
        let m: &NativeMethod = match (&opts.method, src.preferred_method()) {
            (Some(want), _) => {
                let mm = src.methods.iter().find(|m| m.engine == *want).ok_or_else(|| {
                    anyhow::anyhow!(
                        "--method {want}: source '{}' has no such method — options: {}",
                        src.name,
                        src.methods.iter().map(|m| m.engine.as_str()).collect::<Vec<_>>().join(", ")
                    )
                })?;
                if !mm.ok {
                    bail!(
                        "source '{}': method {} failed at backup time{}",
                        src.name,
                        mm.engine,
                        mm.error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default()
                    );
                }
                if !mm.payload_present {
                    bail!("source '{}': method {} — payload missing (pruned?)", src.name, mm.engine);
                }
                mm
            }
            (None, Some(mm)) => mm,
            (None, None) => {
                if sel_idx.is_some() {
                    bail!(
                        "source '{}': no restorable method — every method failed or its payload is gone",
                        src.name
                    );
                }
                continue;
            }
        };
        steps.push(Step {
            name: src.name.clone(),
            engine: m.engine.clone(),
            payload: m.payload.clone(),
            target: PathBuf::from(dryrun::target_of(src, opts)),
            raw_total: m.raw_bytes,
        });
    }
    Ok(steps)
}

/// Execute the resolved plan: per step, tool check → target mkdir → engine
/// run (with a progress bar) → status line. Failures and deferrals never
/// stop the remaining sources; the summary at the end decides the exit code.
pub(crate) fn execute(day: &NativeDay, opts: &NativeOpts) -> Result<()> {
    let steps = build_steps(day, opts)?;
    if steps.is_empty() {
        println!("nothing to restore — no source has a restorable method");
        return Ok(());
    }

    let uid = current_uid();
    if uid != Some(0) {
        eprintln!(
            "note: running as {} (not root) — tar extracts without --same-owner (files get your uid); \
             squashfs restores skip xattrs (SELinux labels); plain copies may warn about ownership; \
             targets you don't own will fail",
            uid.map(|u| u.to_string()).unwrap_or_else(|| "?".into())
        );
    }
    let root = uid == Some(0);

    let mp = MultiProgress::new();
    let mut done: Vec<String> = Vec::new();
    let mut deferred: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for step in &steps {
        // Deferred engines: report with the pointer to their increment.
        if let Some((_, inc)) = DEFERRED_ENGINES.iter().find(|(e, _)| *e == step.engine) {
            let line = format!("✘ {} — {}: native execution lands in {inc}", step.name, step.engine);
            println!("{line}");
            deferred.push(step.name.clone());
            continue;
        }

        let need: &[&str] = match step.engine.as_str() {
            "tar" => &["zstd", "tar"],
            "squashfs" => &["unsquashfs"],
            "plain" => &["cp"],
            other => {
                let msg = format!("no native command known for engine '{other}'");
                println!("✘ {}: {msg}", step.name);
                failed.push(step.name.clone());
                continue;
            }
        };
        if let Some(t) = need.iter().find(|t| which(t).is_none()) {
            let msg = format!("required tool '{t}' not found in PATH");
            println!("✘ {}: {msg}", step.name);
            failed.push(step.name.clone());
            continue;
        }
        if step.payload.is_none() {
            let msg = "manifest lists no payload for this method".to_string();
            println!("✘ {}: {msg}", step.name);
            failed.push(step.name.clone());
            continue;
        }
        if let Err(e) = std::fs::create_dir_all(&step.target) {
            let msg = format!("creating target {}: {e}", step.target.display());
            println!("✘ {}: {msg}", step.name);
            failed.push(step.name.clone());
            continue;
        }

        let res = match step.engine.as_str() {
            "tar" => run_tar(step, root, &mp),
            "squashfs" => run_squashfs(step, root, &mp),
            "plain" => run_plain(step, &mp),
            _ => unreachable!("engines filtered above"),
        };
        match res {
            Ok(()) => {
                println!("✔ {} ({}) → {}", step.name, step.engine, step.target.display());
                done.push(step.name.clone());
            }
            Err(e) => {
                println!("✘ {}: {e:#}", step.name);
                failed.push(step.name.clone());
            }
        }
    }

    println!();
    println!(
        "restored: {} · deferred: {} · failed: {}",
        done.len(),
        deferred.len(),
        failed.len()
    );
    if !failed.is_empty() || !deferred.is_empty() {
        bail!(
            "restore incomplete — {} failed, {} deferred to a later increment (see above)",
            failed.len(),
            deferred.len()
        );
    }
    Ok(())
}

/// `zstd -dc <art> | tar -x -C <target> --numeric-owner [--same-owner]`.
/// The pump thread counts extracted raw bytes (the progress position); both
/// children's stderr is kept for the error message.
fn run_tar(step: &Step, root: bool, mp: &MultiProgress) -> Result<()> {
    let art = step.payload.as_deref().context("no payload for tar step")?;
    let finite = step.raw_total.filter(|t| *t > 0);
    let bar = mp.add(ProgressBar::new(finite.unwrap_or(u64::MAX)));
    bar.set_style(
        ProgressStyle::with_template(match finite {
            Some(_) => "{spinner} {msg}  |  {bytes} / {total}  ETA {eta}  →  {prefix}",
            None => "{spinner} {msg}  |  {bytes} extracted  →  {prefix}",
        })
        .unwrap()
        .tick_chars(TICKS),
    );
    bar.set_message(format!("restoring {} (tar)", step.name));
    bar.set_prefix(step.target.display().to_string());

    let mut zstd = Command::new("zstd")
        .arg("-dc")
        .arg(art)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn zstd")?;

    // Options FIRST (GNU tar rejects options after positional args, `-C`
    // included) — same rule as the capture side in engine::tar.
    let mut targs: Vec<String> = vec![
        "-x".to_string(),
        "-C".to_string(),
        step.target.to_string_lossy().to_string(),
        "--numeric-owner".to_string(),
    ];
    if root {
        targs.push("--same-owner".to_string());
    }
    let mut tar = Command::new("tar")
        .args(&targs)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn tar")?;

    let mut z_out = zstd.stdout.take().expect("stdout piped");
    let mut t_in = tar.stdin.take().expect("stdin piped");
    let raw = Arc::new(AtomicU64::new(0));

    // Pump thread: decompressed bytes → tar, counting as they flow.
    let raw_pump = raw.clone();
    let pump = std::thread::spawn(move || {
        let mut buf = [0u8; 1 << 16];
        loop {
            match z_out.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if t_in.write_all(&buf[..n]).is_err() {
                        break; // tar died
                    }
                    raw_pump.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
        // t_in dropped here → tar sees EOF.
    });

    // Progress: poll until the decompressor finishes.
    loop {
        if zstd.try_wait().ok().flatten().is_some() {
            break;
        }
        bar.set_position(raw.load(Ordering::Relaxed));
        std::thread::sleep(Duration::from_millis(120));
    }

    let t_err_h = tar.stderr.take();
    let t_status = tar.wait().context("waiting for tar")?;
    let t_err = t_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    let pump_res = pump.join();
    let z_err_h = zstd.stderr.take();
    let z_status = zstd.wait().context("waiting for zstd")?;
    let z_err = z_err_h.map(|mut h| stderr_text(&mut h)).unwrap_or_default();

    bar.set_position(raw.load(Ordering::Relaxed));
    bar.finish_and_clear();

    if pump_res.is_err() {
        bail!("pipe pump thread panicked while extracting {}", art.display());
    }
    if !t_status.success() {
        bail!(
            "`tar -x` failed ({}): {}",
            t_status.code().map(|c| c.to_string()).unwrap_or_default(),
            t_err.trim()
        );
    }
    if !z_status.success() {
        bail!("zstd decompression failed: {}", z_err.trim());
    }
    Ok(())
}

/// `unsquashfs -d <target> <art>` — spinner, no byte signal (the tool
/// writes files directly; its own progress goes to stdout, discarded).
/// Non-root gets `-no-xattrs`: security.* labels need CAP_FSETID, and
/// without the flag unsquashfs extracts everything yet exits non-zero on
/// the first SELinux xattr — a "failure" that isn't one (the tool's own
/// suggested workaround). Root keeps full fidelity.
fn run_squashfs(step: &Step, root: bool, mp: &MultiProgress) -> Result<()> {
    let art = step.payload.as_deref().context("no payload for squashfs step")?;
    let bar = mp.add(ProgressBar::new_spinner());
    bar.set_style(ProgressStyle::default_spinner().tick_chars(TICKS));
    bar.set_message(format!("restoring {} (squashfs)", step.name));

    let mut c = Command::new("unsquashfs");
    if !root {
        c.arg("-no-xattrs");
    }
    let mut u = c
        .arg("-d")
        .arg(&step.target)
        .arg(art)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn unsquashfs")?;
    loop {
        if u.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    let st = u.wait().context("waiting for unsquashfs")?;
    let err = u.stderr.take().map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    bar.finish_and_clear();
    if !st.success() {
        bail!(
            "`unsquashfs -d {}` failed ({}): {}",
            step.target.display(),
            st.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    Ok(())
}

/// `cp -a <dir>/. <target>/` — the dry-run's plain shape. As non-root, cp
/// may fail to preserve ownership of root-owned files (exit 1 with a
/// warning) even though the copy landed; the stderr goes into the error so
/// the user sees exactly what happened.
fn run_plain(step: &Step, mp: &MultiProgress) -> Result<()> {
    let dir = step.payload.as_deref().context("no payload for plain step")?;
    let bar = mp.add(ProgressBar::new_spinner());
    bar.set_style(ProgressStyle::default_spinner().tick_chars(TICKS));
    bar.set_message(format!("restoring {} (plain)", step.name));

    let mut cp = Command::new("cp")
        .arg("-a")
        .arg(dir.join("."))
        .arg(&step.target)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn cp")?;
    loop {
        if cp.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    let st = cp.wait().context("waiting for cp")?;
    let err = cp.stderr.take().map(|mut h| stderr_text(&mut h)).unwrap_or_default();
    bar.finish_and_clear();
    if !st.success() {
        bail!(
            "`cp -a` failed ({}): {}",
            st.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    Ok(())
}

/// Effective uid via `id -u` — keel already shells out to date/find/df for
/// detection, so this needs no libc dependency and works on Linux + BSD.
fn current_uid() -> Option<u32> {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use crate::restore::native::load_day;

    fn synth(tag: &str, manifest: &str, files: &[&str]) -> PathBuf {
        let day = std::env::temp_dir().join(format!("keel-exec-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&day);
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        for f in files {
            let p = day.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![0u8; 64]).unwrap();
        }
        day
    }

    /// Full-day manifest: root (btrfs-send preferred, deferred), home (tar),
    /// creds (plain), gpt (bare-metal), gone (payload pruned).
    fn full_manifest() -> String {
        "\
host: testbox
completed_utc: 2026-12-14T22:00:00Z
complete: true
entries:
- name: root
  source: /
  category: os
  kind: tree
  subvol: root
  methods:
  - engine: tar
    ok: true
    stream_rel: os/rootfs.tar.zst
    raw_bytes: 4096
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
    raw_bytes: 4096
- name: home
  source: /home
  category: home
  kind: tree
  methods:
  - engine: tar
    ok: true
    stream_rel: home/home.tar.zst
    raw_bytes: 2048
- name: creds
  source: creds
  category: extra
  kind: creds
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: extra/creds
- name: gpt
  source: /dev/nvme0n1
  category: os
  kind: gpt
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: boot/gpt-test
- name: gone
  source: /srv
  category: data
  kind: tree
  methods:
  - engine: tar
    ok: true
    stream_rel: srv/gone.tar.zst
".to_string()
    }

    const ALL_FILES: &[&str] = &[
        "os/rootfs.tar.zst",
        "os/rootfs.zst",
        "home/home.tar.zst",
        "extra/creds/shadow",
        "boot/gpt-test/gpt.txt",
        // srv/gone.tar.zst deliberately absent → source `gone` not restorable
    ];

    #[test]
    fn build_steps_full_day_selection() {
        let day = synth("full", &full_manifest(), ALL_FILES);
        let d = load_day(&day).unwrap();
        let steps = build_steps(&d, &NativeOpts::default()).unwrap();
        // bare-metal (gpt) + no-restorable (gone) skipped; deferred
        // btrfs-send root KEPT (execute reports the pointer, not a crash).
        let names: Vec<&str> = steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["root", "home", "creds"]);
        assert_eq!(steps[0].engine, "btrfs-send", "root prefers btrfs-send (ENGINE_ORDER)");
        assert_eq!(steps[1].engine, "tar");
        assert_eq!(steps[1].raw_total, Some(2048), "manifest raw_bytes feeds the bar total");
        assert_eq!(steps[2].engine, "plain");
        // targets: captured paths without override
        assert_eq!(steps[0].target, PathBuf::from("/"));
        assert_eq!(steps[2].target, PathBuf::from("creds"));
        std::fs::remove_dir_all(&day).ok();
    }

    #[test]
    fn build_steps_explicit_selection_and_bails() {
        let day = synth("expl", &full_manifest(), ALL_FILES);
        let d = load_day(&day).unwrap();

        // by name + method override → single tar step
        let steps = build_steps(&d, &NativeOpts { source: Some("root".into()), method: Some("tar".into()), ..Default::default() }).unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].engine, "tar");
        // by 1-based index, target override
        let steps = build_steps(&d, &NativeOpts { source: Some("2".into()), target_dir: Some(PathBuf::from("/mnt/rescue")), ..Default::default() }).unwrap();
        assert_eq!(steps[0].name, "home");
        assert_eq!(steps[0].target, PathBuf::from("/mnt/rescue"));

        // --method without --source
        let err = build_steps(&d, &NativeOpts { method: Some("tar".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("--method needs --source"));
        // unknown method on the source
        let err = build_steps(&d, &NativeOpts { source: Some("home".into()), method: Some("borg".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("no such method"));
        // bare-metal source explicitly picked
        let err = build_steps(&d, &NativeOpts { source: Some("gpt".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("bare-metal"));
        // source with pruned payload explicitly picked
        let err = build_steps(&d, &NativeOpts { source: Some("gone".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("no restorable method"));
        std::fs::remove_dir_all(&day).ok();
    }

    #[test]
    fn build_steps_failed_method_bails_when_explicit() {
        let manifest = full_manifest().replace(
            "  - engine: tar\n    ok: true\n    stream_rel: home/home.tar.zst\n    raw_bytes: 2048\n",
            "  - engine: tar\n    ok: false\n    error: disk full\n    stream_rel: home/home.tar.zst\n",
        );
        let day = synth("failed", &manifest, ALL_FILES);
        let d = load_day(&day).unwrap();
        // explicit pick of the failed method → fail fast with the backup-time error
        let err = build_steps(&d, &NativeOpts { source: Some("home".into()), method: Some("tar".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("failed at backup time"));
        assert!(err.to_string().contains("disk full"));
        // full-day: home simply drops out (no restorable method)
        let steps = build_steps(&d, &NativeOpts::default()).unwrap();
        assert!(!steps.iter().any(|s| s.name == "home"));
        std::fs::remove_dir_all(&day).ok();
    }

    #[test]
    fn deferred_engines_report_their_increment() {
        // borg-only source (repo exists → restorable) + btrfs-send-only source
        let repo = std::env::temp_dir().join(format!("keel-exec-borgrepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let manifest = format!(
            "\
host: testbox
completed_utc: 2026-12-14T22:00:00Z
complete: true
entries:
- name: home
  source: /home
  category: home
  kind: tree
  methods:
  - engine: borg
    ok: true
    stream_rel: null
    archive: home-2026-12-14
    repo: {repo}
- name: root
  source: /
  category: os
  kind: tree
  subvol: root
  methods:
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
",
            repo = repo.display()
        );
        let day = synth("deferred", &manifest, &["os/rootfs.zst"]);
        let d = load_day(&day).unwrap();
        let steps = build_steps(&d, &NativeOpts::default()).unwrap();
        assert_eq!(steps.len(), 2, "deferred engines stay as steps");
        // execute must refuse to run them and say where they land
        let dest = std::env::temp_dir().join(format!("keel-exec-def-dest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dest);
        let err = execute(&d, &NativeOpts { target_dir: Some(dest.clone()), ..Default::default() }).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("1 failed") || msg.contains("deferred"), "summary counts deferrals: {msg}");
        assert!(msg.contains("restore incomplete"));
        // explicit pick of a deferred engine → same honest refusal
        let err = build_steps(&d, &NativeOpts { source: Some("home".into()), ..Default::default() }).unwrap();
        assert_eq!(err[0].engine, "borg");
        std::fs::remove_dir_all(&day).ok();
        std::fs::remove_dir_all(&repo).ok();
        std::fs::remove_dir_all(&dest).ok();
    }

    /// Recursive tree comparison: dirs, file bytes, symlink targets.
    fn assert_tree_eq(a: &Path, b: &Path) {
        let mut stack = vec![PathBuf::new()];
        while let Some(rel) = stack.pop() {
            let (pa, pb) = (a.join(&rel), b.join(&rel));
            let ma = std::fs::symlink_metadata(&pa).unwrap_or_else(|_| panic!("{} missing in source tree", pa.display()));
            let mb = std::fs::symlink_metadata(&pb).unwrap_or_else(|_| panic!("{} missing after restore — extraction differs", pb.display()));
            assert_eq!(ma.is_dir(), mb.is_dir(), "{:?}: dir mismatch", rel);
            assert_eq!(ma.is_symlink(), mb.is_symlink(), "{:?}: symlink mismatch", rel);
            if ma.is_dir() {
                for e in std::fs::read_dir(&pa).unwrap() {
                    stack.push(rel.join(e.unwrap().file_name()));
                }
            } else if ma.is_symlink() {
                assert_eq!(std::fs::read_link(&pa).unwrap(), std::fs::read_link(&pb).unwrap(), "{:?}: symlink target", rel);
            } else {
                assert_eq!(std::fs::read(&pa).unwrap(), std::fs::read(&pb).unwrap(), "{:?}: content", rel);
            }
        }
    }

    /// Live: real tar+zstd artifact → native tar extraction into a temp
    /// target, tree-compared. Gated on the tools (and on zstd actually
    /// working — the devenv image once shipped a broken mix).
    #[test]
    fn live_tar_restore_extracts_tree() {
        if which("tar").is_none() {
            return;
        }
        let zstd_ok = Command::new("sh")
            .args(["-c", "echo x | zstd -q -c | zstd -dc >/dev/null 2>&1"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !zstd_ok {
            return;
        }
        let base = std::env::temp_dir().join(format!("keel-exec-live-tar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // source tree → real artifact via the capture-direction shape
        let tree = base.join("tree");
        std::fs::create_dir_all(tree.join("a/c")).unwrap();
        std::fs::write(tree.join("a/b.txt"), b"hello b").unwrap();
        std::fs::write(tree.join("a/c/d.txt"), b"hello d").unwrap();
        std::fs::write(tree.join("rootfile"), b"root").unwrap();
        let day = base.join("day");
        std::fs::create_dir_all(day.join("os")).unwrap();
        let art = day.join("os/rootfs.tar.zst");
        let sh = format!(
            "tar -cf - -C '{}' . | zstd -q -o '{}'",
            tree.to_string_lossy().replace('\'', "'\\''"),
            art.to_string_lossy().replace('\'', "'\\''")
        );
        let o = Command::new("sh").args(["-c", &sh]).output().expect("tar | zstd");
        assert!(o.status.success(), "artifact creation failed: {}", String::from_utf8_lossy(&o.stderr));

        let manifest = "\
host: testbox
completed_utc: 2026-12-14T22:00:00Z
complete: true
entries:
- name: rootfs
  source: /
  category: os
  kind: tree
  methods:
  - engine: tar
    ok: true
    stream_rel: os/rootfs.tar.zst
    raw_bytes: 999999
";
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        let d = load_day(&day).unwrap();

        let dest = base.join("dest"); // does NOT exist yet → executor must create it
        execute(&d, &NativeOpts { target_dir: Some(dest.clone()), ..Default::default() }).expect("tar restore failed");
        assert_tree_eq(&tree, &dest);
        std::fs::remove_dir_all(&base).ok();
    }

    /// Live: plain capture dir (nested + dotfile + symlink) → `cp -a`
    /// restore, tree-compared. cp is POSIX — no gating needed.
    #[test]
    fn live_plain_restore_copies_tree() {
        let base = std::env::temp_dir().join(format!("keel-exec-live-plain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cap = base.join("day/extra/creds");
        std::fs::create_dir_all(cap.join("sudoers.d")).unwrap();
        std::fs::write(cap.join("shadow"), b"s:x:1:1::/:" ).unwrap();
        std::fs::write(cap.join(".hidden"), b"h").unwrap();
        std::fs::write(cap.join("sudoers.d/kyo"), b"kyo ALL=(ALL) ALL").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("shadow", cap.join("shadow-link")).unwrap();
        let day = base.join("day");

        let manifest = "\
host: testbox
completed_utc: 2026-12-14T22:00:00Z
complete: true
entries:
- name: creds
  source: creds
  category: extra
  kind: creds
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: extra/creds
";
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        let d = load_day(&day).unwrap();
        let dest = base.join("dest");
        execute(&d, &NativeOpts { target_dir: Some(dest.clone()), ..Default::default() }).expect("plain restore failed");
        assert_tree_eq(&cap, &dest);
        std::fs::remove_dir_all(&base).ok();
    }

    /// Live: real squashfs image → `unsquashfs -d` restore. Gated on
    /// mksquashfs+unsquashfs (both missing in the devenv container — this
    /// one only runs on hosts with squashfs-tools).
    #[test]
    fn live_squashfs_restore_extracts() {
        if which("mksquashfs").is_none() || which("unsquashfs").is_none() {
            return;
        }
        let base = std::env::temp_dir().join(format!("keel-exec-live-squashfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let tree = base.join("tree");
        std::fs::create_dir_all(tree.join("usr/share")).unwrap();
        std::fs::write(tree.join("usr/share/msg.txt"), b"squashed").unwrap();
        let day = base.join("day");
        std::fs::create_dir_all(day.join("os")).unwrap();
        let art = day.join("os/data.squashfs");
        let sh = format!(
            "mksquashfs '{}' '{}' -no-progress -quiet",
            tree.to_string_lossy().replace('\'', "'\\''"),
            art.to_string_lossy().replace('\'', "'\\''")
        );
        let o = Command::new("sh").args(["-c", &sh]).output().expect("mksquashfs");
        assert!(o.status.success(), "mksquashfs failed: {}", String::from_utf8_lossy(&o.stderr));

        let manifest = "\
host: testbox
completed_utc: 2026-12-14T22:00:00Z
complete: true
entries:
- name: data
  source: /srv/data
  category: data
  kind: tree
  methods:
  - engine: squashfs
    ok: true
    stream_rel: os/data.squashfs
";
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        let d = load_day(&day).unwrap();
        let dest = base.join("dest");
        execute(&d, &NativeOpts { target_dir: Some(dest.clone()), ..Default::default() }).expect("squashfs restore failed");
        assert_tree_eq(&tree, &dest);
        std::fs::remove_dir_all(&base).ok();
    }
}