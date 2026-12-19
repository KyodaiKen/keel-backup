//! Native restore dry-run: renders the per-source restore plan — method,
//! payload, captured path, default target, and the engine command that
//! *would* run. Execution lives in `exec` (8b+); this is the reviewable
//! output of `keel restore --native` and the pre-execution preview with
//! `--yes`.
//!
//! The command strings mirror what the RESTORE.sh generator does per engine
//! (gen/content.rs), so the dry-run never lies about the pipeline shape.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use super::{NativeDay, NativeMethod, NativeSource};

/// One source inside a [`SelectionFile`]: the TUI restore tab's per-source
/// pick — which method to use and an optional target override. The child
/// (`keel restore --native --selection <FILE>`) re-resolves every entry
/// against the day on disk, so a stale selection fails fast instead of
/// restoring something the user didn't pick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SelectedSource {
    pub(crate) name: String,
    pub(crate) method: String,
    /// None = the captured path from the manifest.
    pub(crate) target: Option<std::path::PathBuf>,
}

/// The `--selection` file: JSON, written by the TUI restore tab (one entry
/// per INCLUDED source), consumed once by the restore child and deleted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SelectionFile {
    pub(crate) sources: Vec<SelectedSource>,
}

/// CLI-level selection for one native restore invocation.
#[derive(Debug, Default)]
pub(crate) struct NativeOpts {
    /// Global target override: every source restores here (instead of its
    /// captured path).
    pub(crate) target_dir: Option<std::path::PathBuf>,
    /// Restrict to one source: 1-based index or exact name.
    pub(crate) source: Option<String>,
    /// Restrict to one method engine (only meaningful with `source`).
    pub(crate) method: Option<String>,
    /// Per-source selection (8e.2, the TUI): exactly these sources with
    /// these methods/targets. Mutually exclusive with the three flags above
    /// — [`validate_opts`] enforces it.
    pub(crate) selection: Option<Vec<SelectedSource>>,
}

/// The selection shapes can't be mixed: `--selection` IS the selection, the
/// three CLI flags narrow it further. Called by both `build_steps` and
/// `render` so the plan and the run agree on what's valid.
pub(crate) fn validate_opts(opts: &NativeOpts) -> Result<()> {
    if opts.selection.is_some()
        && (opts.source.is_some() || opts.method.is_some() || opts.target_dir.is_some())
    {
        bail!("--selection cannot be combined with --source/--method/--target-dir");
    }
    Ok(())
}

/// Resolve `--source` to an index (1-based). Accepts a decimal number or
/// an exact source name; anything else is an error listing the options.
pub(crate) fn resolve_source(day: &NativeDay, sel: &str) -> Result<usize> {
    if let Ok(n) = sel.parse::<usize>() {
        if n >= 1 && n <= day.sources.len() {
            return Ok(n - 1);
        }
        bail!("--source {sel}: no source #{n} (day has {})", day.sources.len());
    }
    day.sources
        .iter()
        .position(|s| s.name == sel)
        .map(|i| Ok(i))
        .unwrap_or_else(|| {
            let names: Vec<String> = day.sources.iter().enumerate().map(|(i, s)| format!("{}={}", i + 1, s.name)).collect();
            bail!("--source {sel}: no such source — options: {}", names.join(", "))
        })
}

/// Default target for a source: a per-source selection override first,
/// then the `--target-dir` override, else the captured path from the
/// manifest. Shared with `exec` so the preview and the run can never
/// disagree about where a source lands.
pub(crate) fn target_of(src: &NativeSource, opts: &NativeOpts) -> String {
    if let Some(sel) = &opts.selection {
        if let Some(e) = sel.iter().find(|s| s.name == src.name) {
            if let Some(t) = &e.target {
                return t.display().to_string();
            }
        }
    }
    match &opts.target_dir {
        Some(t) => t.display().to_string(),
        None => src.captured.clone(),
    }
}

/// The selection entry for a source (8e.2), if any. First match wins —
/// duplicate names in one selection file are rejected by `build_steps`.
fn selection_entry<'a>(src: &NativeSource, opts: &'a NativeOpts) -> Option<&'a SelectedSource> {
    opts.selection
        .as_deref()
        .and_then(|sel| sel.iter().find(|s| s.name == src.name))
}

/// The engine command that would run for `m` restoring `src` into `target`
/// (dry-run text; 8b executes equivalents via std::process::Command).
fn would_run(m: &NativeMethod, src: &NativeSource, target: &str) -> String {
    let art = m.payload.as_deref().map(|p| p.display().to_string()).unwrap_or_default();
    match m.engine.as_str() {
        "btrfs-send" => {
            let mut cmd = format!("zstd -dc {art} | btrfs receive {target}");
            if let Some(sv) = &src.subvol {
                if !sv.is_empty() {
                    // btrfs-progs cannot rename a received subvolume — the
                    // receive lands under a generated name and the restore
                    // renames it (CoW snapshot + delete, the keel_recv_rename
                    // idiom from helpers.rs).
                    cmd.push_str(&format!("  # then rename received subvol to '{sv}' (CoW snapshot + delete)"));
                }
            }
            cmd
        }
        "tar" => {
            // --xattrs-include='*': tar 1.35 extract restores ONLY user.*
            // xattrs by default (xattrs.c: xattrs_kw_included,
            // archiving=false) — security.selinux would be silently masked
            // → unlabeled_t death spiral (field bug 2026-12-18). ESP (vfat)
            // keeps the defaults: genfscon synthesizes dosfs_t and the flag
            // would spam a per-file ENOTSUP warning.
            let inc = if src.captured.trim_end_matches('/') == "/boot/efi" {
                ""
            } else {
                " --xattrs-include='*'"
            };
            format!("zstd -dc {art} | tar -x -C {target} --numeric-owner --xattrs{inc}")
        }
        "squashfs" => format!("mount -t squashfs -o ro,loop {art} <mnt> && rsync -aHAX --numeric-ids --no-i-r --whole-file <mnt>/ {target}/ && umount <mnt>"),
        "borg" => {
            let repo = m.repo.as_deref().unwrap_or("<repo>");
            let arch = m.archive.as_deref().unwrap_or("<archive>");
            // borg extract has NO -C (verified against borg 1.4.5): it
            // extracts into the cwd — the runner sets current_dir, so the
            // plan shows the cd shape, never a fictional flag.
            //
            // The archive stores the FULL capture path, so strip = the
            // snapshot path's component count (`/.keel-rootfs` → 1,
            // `/mnt/.keel-x` → 2; field bug 2026-12-18) unpacks the
            // contents directly into the target. keel/2 (no kind:) has an
            // unknown archive shape → extract as-is and say so.
            let strip = crate::restore::model::borg_strip_components(&src.kind, m.snapshot.as_deref());
            let mut cmd = format!("cd {target} && borg extract --progress {repo}::{arch}");
            if strip > 0 {
                cmd.push_str(&format!(" --strip-components {strip}"));
            }
            cmd.push_str("  # needs BORG_PASSPHRASE or BORG_PASSCOMMAND in the environment");
            if strip == 0 {
                cmd.push_str("; keel/2 manifest — archive shape unknown, extracting as-is");
            }
            cmd
        }
        "plain" => format!("cp -a {art}/. {target}/"),
        other => format!("<no native command known for engine '{other}'>"),
    }
}

/// Render the full dry-run plan. Pure text — the CLI prints it, tests
/// assert on it.
pub(crate) fn render(day: &NativeDay, opts: &NativeOpts) -> Result<String> {
    validate_opts(opts)?;
    // Selection: which sources (and which single method) to show.
    let sel_idx = match &opts.source {
        Some(s) => Some(resolve_source(day, s)?),
        None => None,
    };
    if opts.method.is_some() && sel_idx.is_none() {
        bail!("--method needs --source (a method belongs to one source)");
    }

    let mut out = String::new();
    let warn = if day.complete { "" } else { "  ⚠ day marked INCOMPLETE — partial backup\n" };
    out.push_str(&format!(
        "keel restore --native — plan for {}\nhost: {} · completed: {} · sources: {}{}\n",
        day.day_dir.display(),
        day.host,
        day.completed_utc,
        day.sources.len(),
        warn
    ));

    for (i, src) in day.sources.iter().enumerate() {
        if let Some(si) = sel_idx {
            if i != si {
                continue;
            }
        }
        // 8e.2: a selection file replaces the whole loop's filtering — only
        // its sources (with exactly their method) are shown.
        let sel_entry = selection_entry(src, opts);
        if opts.selection.is_some() && sel_entry.is_none() {
            continue;
        }
        let kind = if src.kind.is_empty() { "keel/2".to_string() } else { src.kind.clone() };
        out.push_str(&format!("\n[{}] {} · {} · {}\n", i + 1, src.name, kind, src.category));
        out.push_str(&format!("    captured: {}\n", src.captured));
        out.push_str(&format!("    target:   {}\n", target_of(src, opts)));

        if src.bare_metal {
            out.push_str("    note:     bare-metal item — RESTORE.sh territory (GPT/disk layout);\n");
            out.push_str("              native restore has nothing to do here\n");
            continue;
        }

        // Method lines: the preferred one first is marked, others listed
        // with their state (ok/failed, payload present/missing).
        let preferred = src.preferred_method();
        let mut shown_method = false;
        for m in &src.methods {
            if let Some(want) = &opts.method {
                if m.engine != *want {
                    continue;
                }
            }
            if let Some(e) = sel_entry {
                if m.engine != e.method {
                    continue;
                }
            }
            shown_method = true;
            let mark = if preferred == Some(m) { "→" } else { " " };
            let state = if !m.ok {
                format!("✘ failed{}", m.error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default())
            } else if !m.payload_present {
                "✘ payload missing (pruned?)".to_string()
            } else {
                // Deferred engines get their increment right on the state
                // line — the plan must not promise what this build cannot run.
                let deferred = super::DEFERRED_ENGINES
                    .iter()
                    .find(|(e, _)| *e == m.engine)
                    .map(|(_, inc)| format!(" · exec: {inc}"))
                    .unwrap_or_default();
                format!("✔ ok{deferred}")
            };
            out.push_str(&format!("    {mark} method: {:<11}{state}\n", m.engine));
            match (&m.payload, &m.repo) {
                (Some(p), _) => {
                    let size = std::fs::metadata(p).map(|md| human_bytes(md.len())).unwrap_or_default();
                    out.push_str(&format!("         artifact: {}{}\n", p.display(), if size.is_empty() { String::new() } else { format!(" ({size})") }));
                }
                (None, Some(r)) => out.push_str(&format!("         repo:     {r} :: {}\n", m.archive.as_deref().unwrap_or("?"))),
                (None, None) => {}
            }
            if m.restorable() && (preferred == Some(m) || opts.method.is_some() || sel_entry.is_some()) {
                out.push_str(&format!("         would run: {}", would_run(m, src, &target_of(src, opts))));
                if preferred == Some(m) && opts.method.is_none() {
                    out.push('\n');
                }
            }
        }
        if !shown_method {
            // A selection entry whose method vanished from the manifest
            // (stale file) — the run bails on it too; the preview must not
            // silently show an empty source.
            let want = opts.method.as_deref().or_else(|| sel_entry.map(|e| e.method.as_str()));
            bail!(
                "{}: source '{}' has no method '{}' — options: {}",
                if opts.method.is_some() { "--method" } else { "selection" },
                src.name,
                want.unwrap_or("?"),
                src.methods.iter().map(|m| m.engine.as_str()).collect::<Vec<_>>().join(", ")
            );
        }
        if preferred.is_none() && opts.method.is_none() && sel_entry.is_none() {
            out.push_str("    note:     no restorable method — every method failed or its payload is gone\n");
        }
    }

    // Restorable summary + what --yes would do (8b: execute).
    let restorable: Vec<&str> = day
        .sources
        .iter()
        .enumerate()
        .filter(|(i, _)| sel_idx.map(|si| *i == si).unwrap_or(true))
        .filter(|(_, s)| selection_entry(s, opts).is_some() || opts.selection.is_none())
        .filter(|(_, s)| s.restorable())
        .map(|(_, s)| s.name.as_str())
        .collect();
    out.push_str(&format!(
        "\nrestorable now: {} source(s){}\n",
        restorable.len(),
        if restorable.is_empty() { String::new() } else { format!(" — {}", restorable.join(", ")) }
    ));
    Ok(out)
}

/// 1.2 GiB-style size for the dry-run artifact column (shared: the
/// piped-mode progress lines in exec/runners.rs use the same shape).
pub(crate) fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::ENGINE_ORDER;
    use crate::restore::native::load_day;

    fn synth(tag: &str, manifest: &str, files: &[&str]) -> std::path::PathBuf {
        let day = std::env::temp_dir().join(format!("keel-dryrun-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&day);
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("manifest.yaml"), manifest).unwrap();
        for f in files {
            let p = day.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![0u8; 2048]).unwrap();
        }
        day
    }

    const MANIFEST: &str = "\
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
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
  - engine: tar
    ok: true
    stream_rel: os/rootfs.tar.zst
- name: home
  source: /home
  category: home
  kind: tree
  methods:
  - engine: tar
    ok: true
    stream_rel: home/home.tar.zst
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
";

    fn day(tag: &str) -> (std::path::PathBuf, NativeDay) {
        let dir = synth(
            tag,
            MANIFEST,
            &["os/rootfs.zst", "os/rootfs.tar.zst", "home/home.tar.zst", "extra/creds/shadow", "boot/gpt-test/gpt.txt"],
        );
        let d = load_day(&dir).unwrap();
        (dir, d)
    }

    #[test]
    fn render_shows_per_source_plan() {
        let (dir, d) = day("full");
        let text = render(&d, &NativeOpts::default()).unwrap();
        // header
        assert!(text.contains("keel restore --native — plan for"));
        assert!(text.contains("host: testbox"));
        // root: btrfs-send preferred with rename note, tar listed as fallback
        assert!(text.contains("[1] root · tree · os"));
        assert!(text.contains("method: btrfs-send"));
        assert!(text.contains("would run: zstd -dc"));
        assert!(text.contains("btrfs receive /"));
        assert!(text.contains("rename received subvol to 'root'"));
        assert!(text.contains("method: tar"));
        // home: tar into /home
        assert!(text.contains("[2] home · tree · home"));
        assert!(text.contains(&format!("would run: zstd -dc {} | tar -x -C /home --numeric-owner --xattrs --xattrs-include='*'", dir.join("home/home.tar.zst").display())));
        // creds: plain copy
        assert!(text.contains("would run: cp -a"));
        // gpt: bare-metal note, no command
        assert!(text.contains("[4] gpt"));
        assert!(text.contains("bare-metal item"));
        // summary
        assert!(text.contains("restorable now: 3 source(s)"));
        assert!(text.contains("root, home, creds"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn render_target_override() {
        let (dir, d) = day("override");
        let opts = NativeOpts { target_dir: Some("/mnt/rescue".into()), ..Default::default() };
        let text = render(&d, &opts).unwrap();
        assert!(text.contains("target:   /mnt/rescue"));
        assert!(text.contains("tar -x -C /mnt/rescue"));
        assert!(!text.contains("tar -x -C /home "), "override replaces captured path");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn render_source_filter_by_name_and_index() {
        let (dir, d) = day("filter");
        let t1 = render(&d, &NativeOpts { source: Some("home".into()), ..Default::default() }).unwrap();
        assert!(t1.contains("[2] home"));
        assert!(!t1.contains("rootfs"), "other sources filtered out");
        let t2 = render(&d, &NativeOpts { source: Some("2".into()), ..Default::default() }).unwrap();
        assert!(t2.contains("[2] home"));
        // unknown selection errors with the option list
        let err = render(&d, &NativeOpts { source: Some("nope".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("1=root, 2=home"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn render_method_filter() {
        let (dir, d) = day("mfilter");
        let text = render(&d, &NativeOpts { source: Some("root".into()), method: Some("tar".into()), ..Default::default() }).unwrap();
        assert!(text.contains("method: tar"));
        assert!(!text.contains("btrfs receive"), "only the filtered method's command shows");
        // method without source errors
        let err = render(&d, &NativeOpts { method: Some("tar".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("--method needs --source"));
        // wrong method name for the source errors with options (8e.2: the
        // unified "has no method" bail covers --method AND the selection)
        let err = render(&d, &NativeOpts { source: Some("home".into()), method: Some("borg".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("has no method 'borg'"), "{err}");
        assert!(err.to_string().contains("options: tar"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn render_failed_and_missing_methods_marked() {
        let manifest = MANIFEST.replace(
            "  - engine: tar\n    ok: true\n    stream_rel: os/rootfs.tar.zst\n",
            "  - engine: tar\n    ok: true\n    stream_rel: os/gone.tar.zst\n  - engine: borg\n    ok: false\n    error: repo unreachable\n",
        );
        let dir = synth("broken", &manifest, &["os/rootfs.zst", "extra/creds/shadow", "boot/gpt-test/gpt.txt"]);
        let d = load_day(&dir).unwrap();
        let text = render(&d, &NativeOpts::default()).unwrap();
        assert!(text.contains("payload missing"));
        assert!(text.contains("✘ failed (repo unreachable)"));
        // btrfs-send still preferred and restorable
        assert!(text.contains("method: btrfs-send ✔ ok"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn render_incomplete_day_warns() {
        let manifest = MANIFEST.replace("complete: true", "complete: false");
        let dir = synth("inc", &manifest, &["os/rootfs.zst", "os/rootfs.tar.zst", "home/home.tar.zst", "extra/creds/shadow", "boot/gpt-test/gpt.txt"]);
        let d = load_day(&dir).unwrap();
        let text = render(&d, &NativeOpts::default()).unwrap();
        assert!(text.contains("INCOMPLETE"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn render_borg_method_honest_shape() {
        // borg extract has NO -C (verified against borg 1.4.5): the plan
        // must show the cwd shape the runner actually uses.
        let repo = std::env::temp_dir().join(format!("keel-dryrun-borgrepo-{}", std::process::id()));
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
",
            repo = repo.display()
        );
        let dir = synth("borgshape", &manifest, &[]);
        let d = load_day(&dir).unwrap();
        let text = render(&d, &NativeOpts { source: Some("home".into()), ..Default::default() }).unwrap();
        assert!(text.contains(&format!("borg extract --progress {}::home-2026-12-14 --strip-components 1", repo.display())), "{text}");
        assert!(text.contains("cd /home &&"), "cwd shape: {text}");
        assert!(!text.contains(" -C "), "no fictional -C flag: {text}");
        assert!(!text.contains("keel/2"), "kind: tree → no keel/2 note: {text}");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&repo).ok();
    }

    #[test]
    fn load_day_normalizes_trailing_slash_repo() {
        // Kyo field-test 2026-12-18: old manifests carry `repo:
        // /mnt/backup/borg-test/` — load_day must hand the executor a
        // clean path so `borg extract` never sees a doubled location.
        let repo = std::env::temp_dir().join(format!("keel-dryrun-borgslash-{}", std::process::id()));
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
    repo: {repo}/
",
            repo = repo.display()
        );
        let dir = synth("borgslash", &manifest, &[]);
        let d = load_day(&dir).unwrap();
        let src = d.sources.iter().find(|s| s.name == "home").unwrap();
        let m = src.methods.iter().find(|m| m.engine == "borg").unwrap();
        assert_eq!(m.repo.as_deref(), Some(repo.to_string_lossy().as_ref()), "repo normalized");
        let text = render(&d, &NativeOpts { source: Some("home".into()), ..Default::default() }).unwrap();
        assert!(!text.contains(&format!("{}/::", repo.display())), "no trailing slash before ::");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&repo).ok();
    }

    #[test]
    fn render_borg_keel2_extracts_as_is_with_warning() {
        // keel/2 manifest (no kind:) — the borg archive shape is unknown,
        // so the plan must NOT strip and must warn instead.
        let repo = std::env::temp_dir().join(format!("keel-dryrun-borgk2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let manifest = format!(
            "\
host: oldbox
completed_utc: 2026-06-01T10:00:00Z
complete: true
entries:
- name: home
  source: /home
  category: home
  methods:
  - engine: borg
    ok: true
    stream_rel: null
    archive: home-2026-06-01
    repo: {repo}
",
            repo = repo.display()
        );
        let dir = synth("borgk2", &manifest, &[]);
        let d = load_day(&dir).unwrap();
        let text = render(&d, &NativeOpts { source: Some("home".into()), ..Default::default() }).unwrap();
        assert!(!text.contains("--strip-components"), "keel/2 → no strip: {text}");
        assert!(text.contains("keel/2 manifest"), "keel/2 → warning note: {text}");
        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&repo).ok();
    }

    #[test]
    fn human_bytes_scales() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KiB");
        assert_eq!(human_bytes(1024u64.pow(3)), "1.0 GiB");
    }

    #[test]
    fn engine_order_is_documented_preference() {
        // Guard: the generator's order (gen/mod.rs) is btrfs-send > squashfs
        // > tar; ENGINE_ORDER must stay a superset in the same relative order.
        let gen_order = ["btrfs-send", "squashfs", "tar"];
        let pos: Vec<usize> = gen_order.iter().map(|e| ENGINE_ORDER.iter().position(|x| x == e).unwrap()).collect();
        assert!(pos.windows(2).all(|w| w[0] < w[1]), "ENGINE_ORDER preserves generator priority");
    }

    /// 8e.2: a selection file replaces the loop filtering — only its
    /// sources with exactly their method show; stale methods bail.
    #[test]
    fn render_selection_shows_only_picked() {
        let (dir, d) = day("selrender");
        let sel = vec![
            SelectedSource { name: "root".into(), method: "tar".into(), target: Some("/mnt/rescue".into()) },
            SelectedSource { name: "creds".into(), method: "plain".into(), target: None },
        ];
        let text = render(&d, &NativeOpts { selection: Some(sel), ..Default::default() }).unwrap();
        assert!(text.contains("[1] root"));
        assert!(text.contains("target:   /mnt/rescue"), "per-source override: {text}");
        assert!(text.contains("method: tar"));
        assert!(!text.contains("btrfs receive"), "only the selected method shows");
        assert!(text.contains("[3] creds"));
        assert!(!text.contains("[2] home"), "unselected sources filtered out");
        assert!(text.contains("restorable now: 2 source(s) — root, creds"), "{text}");
        // stale method → bail naming the options
        let stale = vec![SelectedSource { name: "root".into(), method: "borg".into(), target: None }];
        let err = render(&d, &NativeOpts { selection: Some(stale), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("has no method 'borg'"), "{err}");
        assert!(err.to_string().contains("btrfs-send"), "options listed: {err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// validate_opts: the selection shapes can't mix — both `render` and
    /// `build_steps` gate on it, so plan and run agree.
    #[test]
    fn validate_opts_rejects_mixed_selection_shapes() {
        let sel = || vec![SelectedSource { name: "root".into(), method: "tar".into(), target: None }];
        assert!(validate_opts(&NativeOpts { selection: Some(sel()), ..Default::default() }).is_ok());
        assert!(validate_opts(&NativeOpts { selection: Some(sel()), source: Some("1".into()), ..Default::default() }).is_err());
        assert!(validate_opts(&NativeOpts { selection: Some(sel()), method: Some("tar".into()), ..Default::default() }).is_err());
        assert!(validate_opts(&NativeOpts { selection: Some(sel()), target_dir: Some("/x".into()), ..Default::default() }).is_err());
        let err = validate_opts(&NativeOpts { selection: Some(sel()), source: Some("1".into()), ..Default::default() }).unwrap_err();
        assert!(err.to_string().contains("--selection cannot be combined"), "{err}");
    }
}