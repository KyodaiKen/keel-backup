//! The borg create pipeline: `borg init` (only if needed) + `borg create` of
//! one snapshot, with `--progress`/`--log-json` stderr parsing that feeds the
//! TUI bar (field bug 250454e:1), the stats collection, and the borg-safe
//! archive naming. Split out of the monolithic borg.rs (refactor phase 1,
//! 2026-12-25).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use super::passphrase::{borg_env, bootstrap_passphrase, repo_exists, resolve_capture_pass, PassResolution};
use crate::detect::hostname;
use crate::engine;

/// True when the given pattern list would be empty.
pub(crate) fn valid_excludes(excludes: &[String]) -> Result<()> {
    for e in excludes {
        if e.trim().is_empty() {
            bail!("empty exclude pattern in profile (excludes: [''])");
        }
    }
    Ok(())
}

fn run_borg(args: &[String], passphrase: &str, stderr_label: &str) -> Result<()> {
    // Run-log detail (no-op outside a `keel run`): the full borg argv — the
    // passphrase travels via env (borg_env), never in argv, so this is safe.
    crate::runlog::note(&format!("spawn: borg {}", args.join(" ")));
    let mut cmd = Command::new("borg");
    cmd.args(args);
    for (k, v) in borg_env(passphrase) {
        cmd.env(k, v);
    }
    let o = cmd
        .output()
        .with_context(|| format!("failed to spawn `borg {stderr_label}`"))?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        bail!("`borg {}` failed ({}): {}", stderr_label, o.status.code().map(|c| c.to_string()).unwrap_or_default(), err.trim());
    }
    Ok(())
}

pub(crate) struct BorgCreateConfig {
    pub repo: PathBuf,
    pub passphrase_file: PathBuf,
    /// Snapshot to archive (a read-only snapshot of the live subvolume).
    pub snapshot: PathBuf,
    /// Archive name (no `::`), e.g. `feline-home-2026-11-23-21-58-00`.
    pub archive: String,
    /// Compression spec, e.g. `zstd,6`.
    pub compression: String,
    /// borg exclude patterns (`-e`), passed verbatim. borg matches them
    /// against the FULL path (borg 1.4.5, verified empirically 2026-12-14):
    /// a bare relative name matches nothing — the portable `**/name` form
    /// is the one that works at any depth. `re:` regex patterns are
    /// borg-only (tar/squashfs would treat them as literal globs).
    pub excludes: Vec<String>,
}

/// One parsed `archive_progress` object → `Some((raw, written))`.
///
/// written = deduplicated_size (what lands on the repo disk), falling
/// back to compressed_size when absent. Keys may be missing — the
/// `finished: true` marker line carries none (probed 2026-12-17, borg
/// 1.4.5) — in which case there is nothing to report and we return None
/// (the caller simply fires no event; the --json stats close the run).
pub(crate) fn borg_progress_from(v: &serde_json::Value) -> Option<(u64, u64)> {
    if v.get("type").and_then(|t| t.as_str()) != Some("archive_progress") {
        return None;
    }
    let raw = v.get("original_size").and_then(|x| x.as_u64())?;
    let written = v
        .get("deduplicated_size")
        .and_then(|x| x.as_u64())
        .or_else(|| v.get("compressed_size").and_then(|x| x.as_u64()))
        .unwrap_or(0);
    Some((raw, written))
}

/// Final archive stats, from `borg create --json`'s stdout object
/// (`archive.stats`). The authoritative end state: the last
/// `archive_progress` line carries `finished: true` WITHOUT any size keys
/// (probed 2026-12-17, borg 1.4.5), so live events can't provide it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BorgStats {
    /// Size of files + metadata before compression — the bar's "raw" side.
    pub(crate) original_size: u64,
    /// Size after compression (all data, duplicates included).
    pub(crate) compressed_size: u64,
    /// Size deduplicated against the repo — what actually lands on the
    /// backup disk (the bar's "written" side).
    pub deduplicated_size: u64,
    /// Number of regular files archived.
    pub(crate) nfiles: u64,
}

/// `borg init` (only if needed) + `borg create` of one snapshot into the repo.
///
/// Progress (field bug 250454e:1): the old synchronous `Command::output()`
/// emitted NOTHING for the whole archive — the TUI bar froze while the ETA
/// counted up. borg's documented frontend API (internals/frontends.html)
/// is `--progress` + `--log-json`: a stream of JSON lines on stderr whose
/// `archive_progress` objects carry `original_size` / `compressed_size` /
/// `deduplicated_size` / `nfiles` / `path` as the archive grows. This runs
/// borg with those flags plus `--json`, parses the stderr stream line by
/// line, and feeds `on_progress(raw, written)` — raw = original_size (bytes
/// processed), written = deduplicated_size (bytes landing on the repo disk,
/// falling back to compressed_size when absent). The final stats come from
/// the `--json` object on stdout, NOT the progress lines.
///
/// Returns `(passphrase, bootstrapped, stats)` so the caller can issue a
/// loud notice when a new passphrase was generated, reuse the passphrase
/// for the end-of-run `borg prune`, and record the archive sizes.
pub(crate) fn create(
    cfg: &BorgCreateConfig,
    on_progress: &dyn Fn(u64, u64),
) -> Result<(String, bool, Option<BorgStats>)> {
    valid_excludes(&cfg.excludes)?;
    // #11c: env-first resolution. The profile's `env_file` is already loaded
    // into this process's env before any borg step (plan/run.rs loads it at
    // the top of `run`), so BORG_PASSPHRASE/BORG_PASSCOMMAND set there win;
    // `passphrase_file` is the legacy raw-file fallback + bootstrap target.
    let repo_was_missing = !repo_exists(&cfg.repo);
    let resolution = resolve_capture_pass(
        std::env::var("BORG_PASSPHRASE").ok(),
        std::env::var("BORG_PASSCOMMAND").ok(),
        &cfg.passphrase_file,
        !repo_was_missing,
    )?;

    let repo_parent = cfg.repo.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(repo_parent)
        .with_context(|| format!("creating parent for borg repo {}", cfg.repo.display()))?;

    let (passphrase, bootstrapped) = match resolution {
        PassResolution::Value(p, _) => (p, false),
        // borg authenticates itself from the inherited BORG_PASSCOMMAND.
        PassResolution::HandOff => (String::new(), false),
        PassResolution::Bootstrap => (bootstrap_passphrase(&cfg.passphrase_file)?, true),
    };

    if repo_was_missing {
        let mut init_args: Vec<String> = vec!["init".into(), "--encryption=repokey".into()];
        init_args.push(cfg.repo.to_string_lossy().to_string());
        run_borg(&init_args, &passphrase, "init")?;
    }

    let mut args: Vec<String> = vec![
        "create".to_string(),
        "--json".to_string(),
        "--log-json".to_string(),
        "--progress".to_string(),
        // Stay inside the source's filesystem. For CoW-snapshot sources this
        // is a no-op (mount points appear as empty dirs inside the snapshot),
        // but for live-tree fallback sources (non-btrfs, e.g. /boot) it keeps
        // borg out of foreign mounts — /boot/efi (vfat) would otherwise be
        // captured twice (here + the dedicated efi source). Field ask
        // 2026-12-17: "--one-file-system set for both?".
        "--one-file-system".to_string(),
    ];
    args.push(format!("-C{}", cfg.compression));
    for e in &cfg.excludes {
        args.push("-e".into());
        args.push(e.clone());
    }
    args.push(format!("{}::{}", cfg.repo.display(), cfg.archive));
    args.push(cfg.snapshot.to_string_lossy().to_string());

    let mut cmd = Command::new("borg");
    cmd.args(&args);
    for (k, v) in borg_env(&passphrase) {
        cmd.env(k, v);
    }
    // stdout must NEVER be inherited: under `keel run --json-events` the
    // TUI's JSON protocol owns our stdout — borg's `--json` object would
    // corrupt the event stream. Pipe and drain both ends.
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .context("failed to spawn `borg create`")?;
    crate::engine::cleanup::register_child(child.id());
    let stdout_h = child.stdout.take().expect("stdout piped");
    let stderr_h = child.stderr.take().expect("stderr piped");

    // stdout drain thread: the --json object is small, but a full pipe
    // would block borg — read it to completion regardless.
    let out_join = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut s = String::new();
        let mut h = stdout_h;
        let _ = h.read_to_string(&mut s);
        s
    });

    // stderr: one JSON object per line (`--log-json`). `archive_progress`
    // lines drive the bar; ERROR/CRITICAL log messages and non-JSON lines
    // (borg prints argument-parse failures as plain text BEFORE the logging
    // setup) are collected for the error message.
    let mut err_lines: Vec<String> = Vec::new();
    {
        use std::io::BufRead as _;
        let reader = std::io::BufReader::new(stderr_h);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
                err_lines.push(line); // plain text: pre-logging failure
                continue;
            };
            let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if ty == "archive_progress" {
                if let Some((raw, written)) = borg_progress_from(&v) {
                    on_progress(raw, written);
                }
            } else if ty == "log_message" {
                let lvl = v.get("levelname").and_then(|x| x.as_str()).unwrap_or("");
                if lvl == "ERROR" || lvl == "CRITICAL" {
                    if let Some(m) = v.get("message").and_then(|x| x.as_str()) {
                        err_lines.push(m.to_string());
                    }
                }
            }
        }
    }

    let stdout_text = out_join.join().unwrap_or_default();
    let status = child.wait().context("waiting for `borg create`")?;
    if !status.success() {
        let err = if err_lines.is_empty() {
            stdout_text.trim().to_string()
        } else {
            err_lines.join("\n")
        };
        bail!(
            "`borg create {}` failed ({}):\n{}",
            cfg.archive,
            status.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    // Authoritative end state: the --json object's archive.stats. Missing
    // or unparsable costs the manifest sizes only, never the run.
    let stats = serde_json::from_str::<serde_json::Value>(&stdout_text)
        .ok()
        .and_then(|v| v.get("archive").and_then(|a| a.get("stats").cloned()))
        .map(|s| BorgStats {
            original_size: s.get("original_size").and_then(|x| x.as_u64()).unwrap_or(0),
            compressed_size: s.get("compressed_size").and_then(|x| x.as_u64()).unwrap_or(0),
            deduplicated_size: s.get("deduplicated_size").and_then(|x| x.as_u64()).unwrap_or(0),
            nfiles: s.get("nfiles").and_then(|x| x.as_u64()).unwrap_or(0),
        });
    Ok((passphrase, bootstrapped, stats))
}

/// `host-name-timestamp` archive name (UTC timestamp, matching keel's other
/// artifacts). Borg forbids `:` and `/` in archive names — both are absent
/// from hostnames/source names by construction; defend anyway.
pub(crate) fn archive_name(source_label: &str) -> String {
    let host: String = hostname().chars().filter(|c| *c != ':' && *c != '/').collect();
    let name: String = source_label.chars().filter(|c| *c != ':' && *c != '/').collect();
    format!("{host}-{name}-{}", engine::ts_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `borg_progress_from` against the REAL probe output of 2026-12-17
    /// (borg 1.4.5, `--log-json --progress`): the mid-run line carries the
    /// cumulative sizes; the `finished: true` marker carries NO size keys
    /// (→ None, no event); other types never match.
    #[test]
    fn borg_progress_lines_parse_as_pinned_by_probe() {
        let mid: serde_json::Value = serde_json::from_str(
            r#"{"original_size": 13176040, "compressed_size": 11386863, "deduplicated_size": 503, "nfiles": 277, "type": "archive_progress", "path": ""}"#,
        ).unwrap();
        assert_eq!(borg_progress_from(&mid), Some((13176040, 503)));

        // finished marker: no sizes → nothing to report
        let fin: serde_json::Value =
            serde_json::from_str(r#"{"time": 1797516445.3, "type": "archive_progress", "finished": true}"#).unwrap();
        assert_eq!(borg_progress_from(&fin), None);

        // dedup absent → compressed fallback
        let nod: serde_json::Value = serde_json::from_str(
            r#"{"original_size": 99, "compressed_size": 50, "type": "archive_progress"}"#,
        ).unwrap();
        assert_eq!(borg_progress_from(&nod), Some((99, 50)));

        // other types never produce progress
        let other: serde_json::Value =
            serde_json::from_str(r#"{"type": "progress_message", "message": "x"}"#).unwrap();
        assert_eq!(borg_progress_from(&other), None);
        let garbage = serde_json::Value::String("not an object".into());
        assert_eq!(borg_progress_from(&garbage), None);
    }

    #[test]
    fn archive_names_are_borg_safe() {
        let n = archive_name("home");
        assert!(!n.contains(':'));
        assert!(!n.contains('/'));
        let parts: Vec<&str> = n.split('-').collect();
        assert!(parts.len() >= 6); // host + name + 4 ts fields minimum (name may itself contain '-')
        assert_eq!(parts[parts.len() - 1].len(), 2); // seconds
    }

    /// Live: real borg exclude semantics through keel's own `create()`.
    /// Gated on the borg binary (skips where it's missing).
    ///
    /// Pinned empirically 2026-12-14 (borg 1.4.5): borg matches `-e`
    /// patterns against the FULL path, so a bare relative name (`blobs`)
    /// matches nothing; the portable `**/name` form matches any path
    /// ending in `/name` at any depth — the same form GNU tar honours
    /// (see live_tar_exclude_semantics in engine/tar.rs) and that keel
    /// expands to a depth ladder for squashfs.
    #[test]
    fn live_borg_exclude_semantics() {
        if crate::detect::which("borg").is_none() {
            return;
        }
        let base = std::env::temp_dir().join(format!("keel-live-borg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let snap = base.join("snap");
        for d in ["keep", "a/blobs", "a/b/c/blobs", "blobs"] {
            std::fs::create_dir_all(snap.join(d)).unwrap();
        }
        std::fs::write(snap.join("keep/data.txt"), b"keep").unwrap();
        std::fs::write(snap.join("a/blobs/x"), b"x").unwrap();
        std::fs::write(snap.join("a/b/c/blobs/y"), b"y").unwrap();
        std::fs::write(snap.join("blobs/z"), b"z").unwrap();
        std::fs::write(snap.join("rootfile"), b"r").unwrap();

        let repo = base.join("repo");
        let bp = base.join("bp.txt");

        // Create one archive with the given excludes; return the
        // `borg list --short` lines.
        let listed = |excludes: &[&str], archive: &str| -> Vec<String> {
            let ex: Vec<String> = excludes.iter().map(|s| s.to_string()).collect();
            let (passphrase, _, stats) = create(
                &BorgCreateConfig {
                    repo: repo.clone(),
                    passphrase_file: bp.clone(),
                    snapshot: snap.clone(),
                    archive: archive.to_string(),
                    compression: "auto".to_string(),
                    excludes: ex,
                },
                &|_raw, _written| {},
            )
            .expect("borg create failed");
            // The --json stats must land (manifest sizes + done line).
            let s = stats.expect("borg create --json must yield archive.stats");
            assert!(s.original_size > 0, "stats empty: {s:?}");
            assert!(s.deduplicated_size <= s.compressed_size || s.nfiles == 0);
            let o = Command::new("borg")
                .args(["list", "--short", &format!("{}::{archive}", repo.display())])
                .env("BORG_PASSPHRASE", passphrase)
                .output()
                .expect("borg list");
            assert!(
                o.status.success(),
                "borg list failed: {}",
                String::from_utf8_lossy(&o.stderr)
            );
            String::from_utf8_lossy(&o.stdout).lines().map(|l| l.to_string()).collect()
        };
        let has_blob = |ls: &[String]| ls.iter().any(|l| l.split('/').any(|c| c == "blobs"));

        // Portable form: every `blobs` excluded at any depth, rest kept.
        let ls = listed(&["**/blobs"], "s1");
        assert!(!has_blob(&ls), "`**/blobs` must exclude at any depth: {ls:?}");
        assert!(
            ls.iter().any(|l| l.ends_with("keep/data.txt")),
            "keep/data.txt missing: {ls:?}"
        );
        assert!(
            ls.iter().any(|l| l.ends_with("rootfile")),
            "rootfile missing: {ls:?}"
        );

        // Bare name: borg matches the FULL path, so it matches nothing —
        // the asymmetry that makes `**/name` the portable keel form.
        let ls = listed(&["blobs"], "s2");
        assert!(
            has_blob(&ls),
            "bare `blobs` must NOT exclude in borg (full-path matching): {ls:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

}
