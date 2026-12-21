//! Native restore execution (P8 Inc 8b–8d): tar / plain / squashfs /
//! btrfs-send / borg run via `std::process::Command`, with the same
//! progress-bar idiom `keel run` uses (indicatif MultiProgress, one bar per
//! step). No engine is deferred anymore; the deferred machinery stays for
//! future ones. Engines never silently fall back to another engine (the
//! methods differ semantically: a btrfs stream recreates subvolume
//! structure, tar does not).
//!
//! Pipeline shapes mirror the RESTORE.sh generator (gen/content.rs) and the
//! dry-run renderer, so the preview never lies about the run:
//! `zstd -dc <art> | tar -x -C <target> --numeric-owner --xattrs --xattrs-include='*'` (+ `--same-owner`
//! when root), squashfs = `mount -o ro,loop` + `rsync -aHAX --numeric-ids`
//! with a no-xattr retry pass (unsquashfs only as the non-root fallback),
//! `cp -a <dir>/. <target>/`.
//! The tar pipeline is the restore-direction twin of `engine::tar`'s capture
//! pipeline (pump thread counting raw bytes).
//!
//! Root handling (Kyo, 2026-12-15): targets are write-probed in `prepare`
//! as the current uid; steps that need root are gracefully SKIPPED — the
//! warning lists them BEFORE the confirm prompt, runtime shows `⊘` lines,
//! and the runnable rest proceeds if the user wishes. Skips alone never
//! make the exit code non-zero (failed/deferred do).
//!
//! Layout (32 KB rule): selection (`Step`/`build_steps`) lives here; the
//! orchestration (`Prepared`/`prepare`/`execute`, target probing) in
//! `prepared`; the engine runners in `runners`.

use std::path::PathBuf;

use anyhow::{bail, Result};

use super::dryrun::{self, NativeOpts};
use super::{NativeDay, NativeMethod};

mod prepared;
mod runners;

pub(crate) use prepared::{execute, prepare};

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
    /// btrfs-send only: the subvolume name to place the received stream
    /// under (manifest `subvol:`) — the rename target of `keel_recv_rename`.
    subvol: Option<String>,
    /// borg only: repo holding the archive (the repo IS the payload —
    /// `payload` stays None).
    repo: Option<String>,
    /// borg only: archive name inside the repo.
    archive: Option<String>,
    /// borg only: leading path components to strip on extract — the
    /// snapshot path's component count (the archive stores the FULL capture
    /// path; field bug 2026-12-18). 0 = keel/2 or unknown shape → extract
    /// as-is.
    strip: usize,
    /// Manifest `raw_bytes` — the finite progress-bar total for tar.
    raw_total: Option<u64>,
    /// Kyo 2026-12-19 (total-bar fix): the payload STREAM file's on-disk
    /// size — what flows into the decoder (zstd), the unit the tar/btrfs
    /// progress counters moved to. Stat'd at build time ("evaluate the
    /// total at the start", Kyo); None = absent/unstatable (count-up).
    /// Only tar/btrfs-send consume it — squashfs keeps the raw estimate
    /// (its "decoder" is the kernel; rsync bytes are raw units).
    payload_size: Option<u64>,
    /// True for the ESP source (`/boot/efi`): vfat cannot hold xattrs (the
    /// policy's genfscon synthesizes dosfs_t), so its tar extract keeps the
    /// defaults — `--xattrs-include='*'` there would spam a per-file ENOTSUP
    /// warning (field bug 2026-12-18).
    esp: bool,
}

/// Increment 2 (Kyo 2026-12-19): JSON event context for ONE step — the
/// sink + this step's index. When Some, the runner reports progress as
/// `RunEvent::Progress` (the TUI draws the bars, capture parity) instead of
/// the > text lines, and stdout stays JSON-clean; the runner also RETURNS
/// the bytes moved so `Prepared` can emit `SourceDone` (the run-total bar's
/// numerator). None = the b1 text-line mode or the TTY bars.
pub(crate) struct StepEvents {
    pub sink: crate::plan::EventArc,
    pub idx: usize,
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
    dryrun::validate_opts(opts)?;
    // 8e.2: the TUI's per-source selection replaces the CLI flags entirely
    // — every entry is resolved (and re-validated) against the day on disk.
    if let Some(sel) = &opts.selection {
        return build_steps_selected(day, sel);
    }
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
            subvol: src.subvol.clone(),
            repo: m.repo.clone(),
            archive: m.archive.clone(),
            strip: crate::restore::model::borg_strip_components(&src.kind, m.snapshot.as_deref()),
            raw_total: m.raw_bytes,
            payload_size: payload_size_of(m),
            esp: src.esp,
        });
    }
    Ok(steps)
}

/// Kyo 2026-12-19 (total-bar fix): the decoder-input total for a step —
/// the payload stream file's size (stat'd now = "at the start"), the unit
/// the tar/btrfs restore counters moved to ("the data read is our progress
/// indication itself"). Only the stream engines consume it; squashfs keeps
/// the manifest raw estimate (kernel decoder — rsync bytes are raw units),
/// borg/plain have no payload stream (count-up).
fn payload_size_of(m: &NativeMethod) -> Option<u64> {
    if !matches!(m.engine.as_str(), "tar" | "btrfs-send") {
        return None;
    }
    m.payload
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|md| md.len())
}

/// The selection branch of `build_steps` (8e.2): one step per selection
/// entry, resolved by name against the day and re-validated exactly like
/// the explicit `--source --method` path (the file may be stale — a
/// hand-edited selection or a day changed under the TUI). Duplicate names
/// would restore the same source twice — rejected.
fn build_steps_selected(day: &NativeDay, sel: &[dryrun::SelectedSource]) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    for s in sel {
        if seen.contains(&s.name.as_str()) {
            bail!("selection: source '{}' listed twice", s.name);
        }
        seen.push(&s.name);
        let src = day
            .sources
            .iter()
            .find(|x| x.name == s.name)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "selection: no source '{}' in this day — options: {}",
                    s.name,
                    day.sources.iter().map(|x| x.name.as_str()).collect::<Vec<_>>().join(", ")
                )
            })?;
        if src.bare_metal {
            bail!(
                "selection: '{}' is a bare-metal item (gpt/efi) — RESTORE.sh territory, native restore has nothing to do here",
                src.name
            );
        }
        let m = src
            .methods
            .iter()
            .find(|m| m.engine == s.method)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "selection: source '{}' has no method '{}' — options: {}",
                    src.name,
                    s.method,
                    src.methods.iter().map(|m| m.engine.as_str()).collect::<Vec<_>>().join(", ")
                )
            })?;
        if !m.ok {
            bail!(
                "source '{}': method {} failed at backup time{}",
                src.name,
                m.engine,
                m.error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default()
            );
        }
        if !m.payload_present {
            bail!("source '{}': method {} — payload missing (pruned?)", src.name, m.engine);
        }
        let target = s
            .target
            .clone()
            .unwrap_or_else(|| PathBuf::from(&src.captured));
        steps.push(Step {
            name: src.name.clone(),
            engine: m.engine.clone(),
            payload: m.payload.clone(),
            target,
            subvol: src.subvol.clone(),
            repo: m.repo.clone(),
            archive: m.archive.clone(),
            strip: crate::restore::model::borg_strip_components(&src.kind, m.snapshot.as_deref()),
            raw_total: m.raw_bytes,
            payload_size: payload_size_of(m),
            esp: src.esp,
        });
    }
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;
    use crate::detect::which;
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
        assert_eq!(steps[0].subvol.as_deref(), Some("root"), "btrfs rename target rides along");
        assert_eq!(steps[1].engine, "tar");
        assert_eq!(steps[1].raw_total, Some(2048), "manifest raw_bytes feeds the bar total");
        assert_eq!(steps[2].engine, "plain");
        assert_eq!(steps[2].subvol, None, "non-btrfs steps carry no subvol");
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
    fn borg_steps_carry_repo_and_archive() {
        // 8d: borg is no longer deferred — steps carry repo+archive (the
        // repo IS the payload, `payload` stays None) and the deferred list
        // is empty.
        assert!(
            super::super::DEFERRED_ENGINES.is_empty(),
            "no engines deferred since 8d"
        );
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
    snapshot: /.keel-home
    repo: {repo}
",
            repo = repo.display()
        );
        let day = synth("borgstep", &manifest, &[]);
        let d = load_day(&day).unwrap();
        let steps = build_steps(&d, &NativeOpts::default()).unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].engine, "borg");
        assert_eq!(steps[0].repo.as_deref(), Some(repo.to_str().unwrap()));
        assert_eq!(steps[0].archive.as_deref(), Some("home-2026-12-14"));
        assert!(steps[0].payload.is_none(), "the repo is the payload");
        assert_eq!(steps[0].strip, 1, "strip = snapshot path component count (/.keel-home → 1)");
        std::fs::remove_dir_all(&day).ok();
        std::fs::remove_dir_all(&repo).ok();
    }

    #[test]
    fn btrfs_send_is_no_longer_deferred() {
        // 8c guard: btrfs-send steps are runnable now — they must NOT be
        // classified deferred (the dry-run marker + executor pointer keys
        // off DEFERRED_ENGINES, so this pins the regression).
        assert!(
            !super::super::DEFERRED_ENGINES.iter().any(|(e, _)| *e == "btrfs-send"),
            "btrfs-send executed since 8c"
        );
        let day = synth("btrfs-live", &full_manifest(), ALL_FILES);
        let d = load_day(&day).unwrap();
        let steps = build_steps(&d, &NativeOpts { source: Some("root".into()), method: Some("btrfs-send".into()), ..Default::default() }).unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].engine, "btrfs-send");
        assert_eq!(steps[0].subvol.as_deref(), Some("root"));
        std::fs::remove_dir_all(&day).ok();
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

    /// Increment 2 (Kyo 2026-12-19): events mode — a plain restore with a
    /// sink attached emits the protocol sequence SourceStart → SourceOk →
    /// SourceDone + the summary Note. NO SourceTotal (plain counts up — a
    /// total without Progress would stall the bar at 0) and NO Done
    /// (completion rides the exit code). The content still lands.
    #[test]
    fn events_mode_emits_protocol_sequence() {
        use crate::plan::{EventArc, RunEvent};
        let base = std::env::temp_dir().join(format!("keel-exec-events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cap = base.join("day/extra/creds");
        std::fs::create_dir_all(cap.join("sub")).unwrap();
        std::fs::write(cap.join("f.txt"), b"payload").unwrap();
        std::fs::write(cap.join("sub/g.txt"), b"g").unwrap();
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
        let events: std::sync::Arc<std::sync::Mutex<Vec<RunEvent>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: EventArc = {
            let ev = events.clone();
            std::sync::Arc::new(std::sync::Mutex::new(move |e: &RunEvent| {
                ev.lock().unwrap().push(e.clone())
            }))
        };
        let opts = NativeOpts { target_dir: Some(dest.clone()), ..Default::default() };
        prepare(&d, &opts).expect("prepare").with_sink(sink).run().expect("run");
        // the content actually landed
        assert!(dest.join("f.txt").is_file(), "payload missing");
        assert!(dest.join("sub/g.txt").is_file(), "nested payload missing");
        let ev = events.lock().unwrap();
        let kinds: Vec<&str> = ev
            .iter()
            .map(|e| match e {
                RunEvent::Note(_) => "Note",
                RunEvent::SourceStart { .. } => "SourceStart",
                RunEvent::SourceTotal { .. } => "SourceTotal",
                RunEvent::SourceOk { .. } => "SourceOk",
                RunEvent::SourceFail { .. } => "SourceFail",
                RunEvent::SourceDone { .. } => "SourceDone",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["SourceStart", "SourceOk", "SourceDone", "Note"], "{kinds:?}");
        assert!(matches!(&ev[0], RunEvent::SourceStart { idx: 0, engine, .. } if engine == "plain"), "{:#?}", ev[0]);
        assert!(matches!(&ev[2], RunEvent::SourceDone { idx: 0, .. }), "{:#?}", ev[2]);
        assert!(matches!(&ev[3], RunEvent::Note(s) if s.contains("restored: 1")), "{:#?}", ev[3]);
        std::fs::remove_dir_all(&base).ok();
    }

    /// Live: real squashfs image → restore. Gated on mksquashfs+unsquashfs
    /// (both missing in the devenv container — this one only runs on hosts
    /// with squashfs-tools). Non-root: run_squashfs takes the unsquashfs
    /// -no-xattrs fallback path (mount needs root).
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

    /// 8e.2: the selection-file branch — one step per entry, resolved by
    /// name; the selection's method (not the preferred pick) and the
    /// per-source target override win; captured path is the fallback.
    #[test]
    fn build_steps_selected_happy() {
        let day = synth("selhappy", &full_manifest(), ALL_FILES);
        let d = load_day(&day).unwrap();
        let sel = vec![
            dryrun::SelectedSource { name: "root".into(), method: "tar".into(), target: None },
            dryrun::SelectedSource { name: "home".into(), method: "tar".into(), target: Some(PathBuf::from("/mnt/rescue/home")) },
            dryrun::SelectedSource { name: "creds".into(), method: "plain".into(), target: None },
        ];
        let steps = build_steps(&d, &NativeOpts { selection: Some(sel), ..Default::default() }).unwrap();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0].engine, "tar", "the selection's method, not the preferred btrfs-send");
        assert_eq!(steps[0].target, PathBuf::from("/"), "None = captured path");
        assert_eq!(steps[1].target, PathBuf::from("/mnt/rescue/home"));
        assert_eq!(steps[2].engine, "plain");
        // mutual exclusion is checked before anything else
        let one = || vec![dryrun::SelectedSource { name: "root".into(), method: "tar".into(), target: None }];
        let err = build_steps(&d, &NativeOpts { selection: Some(one()), source: Some("1".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("--selection cannot be combined"), "{err}");
        std::fs::remove_dir_all(&day).ok();
    }

    /// Every stale-selection failure mode bails with a naming message —
    /// the child must never restore something the user didn't pick.
    #[test]
    fn build_steps_selected_bails() {
        let day = synth("selbail", &full_manifest(), ALL_FILES);
        let d = load_day(&day).unwrap();
        let one = |name: &str, method: &str| {
            vec![dryrun::SelectedSource { name: name.into(), method: method.into(), target: None }]
        };
        // unknown name — options listed
        let err = build_steps(&d, &NativeOpts { selection: Some(one("nope", "tar")), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("no source 'nope'"), "{err}");
        assert!(err.to_string().contains("root"), "options listed: {err}");
        // duplicate name would restore the same source twice
        let dup = vec![
            dryrun::SelectedSource { name: "root".into(), method: "tar".into(), target: None },
            dryrun::SelectedSource { name: "root".into(), method: "tar".into(), target: None },
        ];
        let err = build_steps(&d, &NativeOpts { selection: Some(dup), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("listed twice"), "{err}");
        // unknown method on the source
        let err = build_steps(&d, &NativeOpts { selection: Some(one("root", "borg")), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("has no method 'borg'"), "{err}");
        // bare-metal
        let err = build_steps(&d, &NativeOpts { selection: Some(one("gpt", "plain")), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("bare-metal"), "{err}");
        // payload pruned
        let err = build_steps(&d, &NativeOpts { selection: Some(one("gone", "tar")), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("payload missing"), "{err}");
        // method failed at backup time
        let manifest = full_manifest().replace(
            "  - engine: tar\n    ok: true\n    stream_rel: home/home.tar.zst\n    raw_bytes: 2048\n",
            "  - engine: tar\n    ok: false\n    error: disk full\n    stream_rel: home/home.tar.zst\n",
        );
        let day2 = synth("selfailed", &manifest, ALL_FILES);
        let d2 = load_day(&day2).unwrap();
        let err = build_steps(&d2, &NativeOpts { selection: Some(one("home", "tar")), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("failed at backup time"), "{err}");
        assert!(err.to_string().contains("disk full"), "{err}");
        std::fs::remove_dir_all(&day).ok();
        std::fs::remove_dir_all(&day2).ok();
    }
}