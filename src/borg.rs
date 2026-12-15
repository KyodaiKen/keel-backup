//! borg engine: deduplicated, incremental archives from a consistent snapshot.
//!
//! Conventions (intentionally compatible with the legacy `start-backup`
//! repos on the rotating SSD):
//! - one shared repo per mount point, archives from all hosts intermixed
//! - archive names: `<host>-<source>-<UTC ts>` (e.g. `feline-home-2026-11-23-21-58-00`)
//! - passphrase comes from a file (`BORG_PASSPHRASE` in-process env — never
//!   argv, never logs), typically the existing `/home/kyo/bp.txt`
//! - `BORG_RELOCATED_REPO_ACCESS_IS_OK=yes`: the repo lives on a drive that
//!   moves between machines by design (the legacy transfer script sets the
//!   same flag for exactly this reason)
//!
//! Security posture (safest unattended mode):
//! - new repos are created with `repokey`: the key sits with the
//!   repo (on the SSD) and the passphrase lives elsewhere (passphrase file).
//!   Stealing the SSD alone yields nothing.
//! - keel NEVER invents a passphrase for an existing repo — that would be a
//!   silent data-loss footgun. It refuses with a clear error instead.
//! - bootstrap (no repo yet, no passphrase file): a 256-bit random
//!   passphrase is generated, stored `0400`, and a loud notice is printed.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use crate::detect::hostname;
use crate::engine;

/// `repo/config` exists → borg considers the repo initialized.
pub fn repo_exists(repo: &Path) -> bool {
    repo.join("config").is_file()
}

/// True when the given pattern list would be empty.
pub fn valid_excludes(excludes: &[String]) -> Result<()> {
    for e in excludes {
        if e.trim().is_empty() {
            bail!("empty exclude pattern in profile (excludes: [''])");
        }
    }
    Ok(())
}

/// Load the passphrase from its file, or bootstrap one when (and only when)
/// the repo does not exist yet.
///
/// Returns `(passphrase, bootstrapped)`. The passphrase value is never
/// logged by keel — only the file path.
pub fn load_or_bootstrap_passphrase(file: &Path, repo: &Path) -> Result<(String, bool)> {
    if file.is_file() {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("reading passphrase file {}", file.display()))?;
        let p = text.trim();
        if p.is_empty() {
            bail!("passphrase file {} is empty", file.display());
        }
        return Ok((p.to_string(), false));
    }
    if repo_exists(repo) {
        bail!(
            "passphrase file {} is missing, but repo {} already exists — \
             keel will not invent a passphrase for a live repo (you would never \
             unlock it). Restore the file (e.g. your bp.txt) or point \
             `methods.borg.passphrase_file` at the right one.",
            file.display(),
            repo.display()
        );
    }
    // Bootstrap: repo and file are both absent → generate a strong passphrase.
    let mut buf = [0u8; 32];
    let mut f = std::fs::File::open("/dev/urandom")
        .context("opening /dev/urandom for passphrase bootstrap")?;
    use std::io::Read as _;
    f.read_exact(&mut buf)
        .context("reading 256 bits from /dev/urandom")?;
    let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();

    let mut out = std::fs::File::create(file)
        .with_context(|| format!("creating passphrase file {}", file.display()))?;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    out.write_all(hex.as_bytes())
        .and_then(|_| out.write_all(b"\n"))
        .and_then(|_| out.flush())
        .with_context(|| format!("writing passphrase file {}", file.display()))?;
    // chmod 0400 — owner (root) read-only.
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o400))
        .with_context(|| format!("setting 0400 on {}", file.display()))?;
    Ok((hex, true))
}

/// Base environment shared by every borg invocation here.
fn borg_env(passphrase: &str) -> Vec<(&str, &str)> {
    vec![
        ("BORG_PASSPHRASE", passphrase),
        // The repo is on a drive that moves between machines by design.
        ("BORG_RELOCATED_REPO_ACCESS_IS_OK", "yes"),
        // Defensive parity with the legacy transfer script; harmless for
        // encrypted repos.
        ("BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK", "yes"),
    ]
}

fn run_borg(args: &[String], passphrase: &str, stderr_label: &str) -> Result<()> {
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

pub struct BorgCreateConfig {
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

/// `borg init` (only if needed) + `borg create` of one snapshot into the repo.
///
/// Returns `(passphrase, bootstrapped)` so the caller can issue a loud
/// notice when a new passphrase was generated, and reuse the passphrase for
/// the end-of-run `borg prune`.
pub fn create(cfg: &BorgCreateConfig) -> Result<(String, bool)> {
    valid_excludes(&cfg.excludes)?;
    let (passphrase, bootstrapped) = load_or_bootstrap_passphrase(&cfg.passphrase_file, &cfg.repo)?;

    let repo_parent = cfg.repo.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(repo_parent)
        .with_context(|| format!("creating parent for borg repo {}", cfg.repo.display()))?;

    if !repo_exists(&cfg.repo) {
        let mut init_args: Vec<String> = vec!["init".into(), "--encryption=repokey".into()];
        init_args.push(cfg.repo.to_string_lossy().to_string());
        run_borg(&init_args, &passphrase, "init")?;
    }

    let mut args: Vec<String> = vec!["create".to_string(), "--stats".to_string()];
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
    let o = cmd
        .output()
        .context("failed to spawn `borg create`")?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        let out = String::from_utf8_lossy(&o.stdout);
        bail!(
            "`borg create {}` failed ({}):\n{}",
            cfg.archive,
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            if err.trim().is_empty() { out.trim() } else { err.trim() }
        );
    }
    Ok((passphrase, bootstrapped))
}

/// Prune the shared repo to the configured retention. Run once per keel run,
/// after all archives are in (the repo is shared across hosts and sources).
///
/// Retention semantics (Kyo, 2026-12-14): a `0` disables that granularity's
/// rule (borg treats an explicit 0 like omitting it — verified empirically,
/// borg 1.4.5), and ALL THREE zero disables pruning entirely — `borg prune`
/// errors out when given no keep option at all, so keel must not invoke it.
/// Returns `Ok(false)` in that case: the repo is kept in full.
pub fn prune(
    repo: &Path,
    keep_daily: u32,
    keep_weekly: u32,
    keep_monthly: u32,
    passphrase: &str,
) -> Result<bool> {
    let Some(args) = prune_args(repo, keep_daily, keep_weekly, keep_monthly) else {
        return Ok(false); // pruning disabled — repo kept in full
    };
    run_borg(&args, passphrase, "prune")?;
    Ok(true)
}

/// The `borg prune` argv, or `None` when pruning is disabled (all keeps 0).
/// Zero-valued keeps are omitted from the argv — borg treats an explicit
/// `--keep-X=0` identically to omitting it (verified empirically, 1.4.5),
/// and a prune with no keep options at all is an ERROR, hence the None case.
pub fn prune_args(
    repo: &Path,
    keep_daily: u32,
    keep_weekly: u32,
    keep_monthly: u32,
) -> Option<Vec<String>> {
    if keep_daily == 0 && keep_weekly == 0 && keep_monthly == 0 {
        return None;
    }
    let mut args: Vec<String> = vec!["prune".into()];
    if keep_daily > 0 {
        args.push(format!("--keep-daily={keep_daily}"));
    }
    if keep_weekly > 0 {
        args.push(format!("--keep-weekly={keep_weekly}"));
    }
    if keep_monthly > 0 {
        args.push(format!("--keep-monthly={keep_monthly}"));
    }
    args.push(repo.to_string_lossy().to_string());
    Some(args)
}

/// `host-name-timestamp` archive name (UTC timestamp, matching keel's other
/// artifacts). Borg forbids `:` and `/` in archive names — both are absent
/// from hostnames/source names by construction; defend anyway.
pub fn archive_name(source_label: &str) -> String {
    let host: String = hostname().chars().filter(|c| *c != ':' && *c != '/').collect();
    let name: String = source_label.chars().filter(|c| *c != ':' && *c != '/').collect();
    format!("{host}-{name}-{}", engine::ts_utc())
}

// ---------------------------------------------------------------------------
// Restore side (P8 Inc 8d): passphrase resolution for the native borg restore.
// ---------------------------------------------------------------------------

/// Env shared by every restore-side borg invocation — same conventions as
/// capture: the repo lives on a drive that moves between machines by design.
pub fn restore_env_extras() -> Vec<(&'static str, &'static str)> {
    vec![
        ("BORG_RELOCATED_REPO_ACCESS_IS_OK", "yes"),
        ("BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK", "yes"),
    ]
}

/// Shown when a borg restore step runs without any passphrase source in the
/// environment (Kyo 2026-12-15: env-only — keel neither prompts nor
/// injects; the borg child inherits whatever is already in the env).
const RESTORE_PASSPHRASE_HELP: &str = "\
borg restore needs a passphrase, but neither \
BORG_PASSPHRASE nor BORG_PASSCOMMAND is set — keel does not prompt for it. Set one \
in your environment and re-run, e.g.:

    BORG_PASSPHRASE='your-passphrase' keel restore --day <day-dir> --native

or export it for the whole session:

    export BORG_PASSPHRASE='your-passphrase'

BORG_PASSCOMMAND is the askpass alternative — a command whose stdout prints the
passphrase, e.g.:

    export BORG_PASSCOMMAND='cat /path/to/your/passfile'";

/// Passphrase gate for native restore (Kyo 2026-12-15: env-only). The
/// passphrase must ALREADY be in keel's environment — `BORG_PASSPHRASE` or
/// `BORG_PASSCOMMAND` (askpass) — and the borg child inherits it from there
/// (the proven path; keel never injects the value itself, never prompts).
/// Empty env values count as unset. Missing source → the help message.
pub fn require_restore_passphrase() -> Result<()> {
    resolve_restore_passphrase(
        std::env::var("BORG_PASSPHRASE").ok(),
        std::env::var("BORG_PASSCOMMAND").ok(),
    )
}

/// Pure gate core (see [`require_restore_passphrase`]) — takes both env
/// sources directly, no env access, so it is unit-testable.
pub(crate) fn resolve_restore_passphrase(
    env_pass: Option<String>,
    env_command: Option<String>,
) -> Result<()> {
    if env_pass.filter(|v| !v.is_empty()).is_some() || env_command.filter(|v| !v.is_empty()).is_some() {
        return Ok(()); // borg handles auth itself via the inherited env
    }
    bail!("{}", RESTORE_PASSPHRASE_HELP)
}

// ---------------------------------------------------------------------------
// Mount / browse (P8 Inc 8e.3): `borg mount` for browsing an archive in
// the restore TUI. Same env-only passphrase posture as restore — keel
// never injects the value; the borg child inherits whatever is already in
// the environment.
// ---------------------------------------------------------------------------

/// The `borg mount` argv for browsing one archive — pure, for tests.
pub(crate) fn mount_argv(repo: &str, archive: &str, mnt: &str) -> Vec<String> {
    vec![
        "mount".into(),
        format!("{repo}::{archive}"),
        mnt.to_string(),
    ]
}

/// Does /proc/mounts text carry an entry for `mnt` (field 2)? Pure, for
/// tests. keel's mount points never contain whitespace, and /proc/mounts
/// escapes whitespace as octal (\040 …), so plain splitting is enough.
pub(crate) fn mounts_contain(mounts_text: &str, mnt: &str) -> bool {
    mounts_text
        .lines()
        .any(|l| l.split_whitespace().nth(1).is_some_and(|f| f == mnt))
}

/// Why `mnt` cannot serve as a browse mount point — or `None` when it is
/// usable: already mounted (per /proc/mounts), not a directory, or an
/// existing NON-EMPTY dir (something lives there — never hide it under a
/// mount). A missing path is usable; [`mount_for_browse`] creates it.
pub(crate) fn browse_mount_busy(mnt: &Path) -> Option<String> {
    if let Ok(text) = std::fs::read_to_string("/proc/mounts") {
        if mounts_contain(&text, &mnt.to_string_lossy()) {
            return Some(format!("{} is already a mount point", mnt.display()));
        }
    }
    if !mnt.exists() {
        return None;
    }
    if !mnt.is_dir() {
        return Some(format!("{} exists but is not a directory", mnt.display()));
    }
    match std::fs::read_dir(mnt) {
        Ok(mut rd) => {
            if rd.next().is_some() {
                Some(format!("{} is not empty", mnt.display()))
            } else {
                None
            }
        }
        Err(e) => Some(format!("cannot inspect {}: {e}", mnt.display())),
    }
}

/// Mount `repo::archive` at `mnt` for browsing. Blocks ~1-3 s (same
/// tolerance as the prepare phase). Refuses when the mount point is busy;
/// on borg failure the mount-point dir is removed again (back to the prior
/// state) so nothing litters.
pub(crate) fn mount_for_browse(repo: &str, archive: &str, mnt: &Path) -> Result<()> {
    if let Some(why) = browse_mount_busy(mnt) {
        bail!("{why}");
    }
    std::fs::create_dir_all(mnt).with_context(|| format!("creating {}", mnt.display()))?;
    // Env-only passphrase gate (Kyo 2026-12-15): missing BORG_PASSPHRASE /
    // BORG_PASSCOMMAND → help message, no spawn. The child inherits what
    // is set — keel never injects the value itself.
    require_restore_passphrase()?;
    let argv = mount_argv(repo, archive, &mnt.to_string_lossy());
    let mut cmd = Command::new("borg");
    cmd.args(&argv);
    for (k, v) in restore_env_extras() {
        cmd.env(k, v);
    }
    let o = cmd.output().context("failed to spawn `borg mount`")?;
    if !o.status.success() {
        // Nothing mounted — drop the dir we made (remove_dir only works
        // when empty, which is exactly the failure case).
        let _ = std::fs::remove_dir(mnt);
        let err = String::from_utf8_lossy(&o.stderr);
        bail!(
            "`borg mount {repo}::{archive}` failed ({}): {}",
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    Ok(())
}

/// Unmount a browse mount: `fusermount3 -u` → `fusermount -u` → bare
/// `umount` (first binary found in PATH that succeeds; the fusermount*
/// pair is the unprivileged path). On success the (now empty) mount-point
/// dir is removed too.
pub(crate) fn unmount_for_browse(mnt: &Path) -> Result<()> {
    let mnt_s = mnt.to_string_lossy().to_string();
    for bin in ["fusermount3", "fusermount"] {
        if let Some(path) = crate::detect::which(bin) {
            if let Ok(o) = Command::new(&path).arg("-u").arg(&mnt_s).output() {
                if o.status.success() {
                    let _ = std::fs::remove_dir(mnt);
                    return Ok(());
                }
            }
        }
    }
    // Last resort: bare umount (root, or a mount we own).
    let um = crate::detect::which("umount").context("no fusermount3/fusermount/umount in PATH")?;
    let o = Command::new(um).arg(&mnt_s).output().context("failed to spawn `umount`")?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        bail!(
            "umount {} failed ({}): {}",
            mnt_s,
            o.status.code().map(|c| c.to_string()).unwrap_or_default(),
            err.trim()
        );
    }
    let _ = std::fs::remove_dir(mnt);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// Retention semantics (Kyo, 2026-12-14): a 0 disables that
    /// granularity's rule (omitted from the argv — borg treats an explicit
    /// 0 identically, verified empirically on 1.4.5); ALL THREE zero disable
    /// pruning entirely (None — keel must not invoke `borg prune`, which
    /// errors out when given no keep option at all).
    #[test]
    fn prune_args_zero_semantics() {
        let repo = std::path::Path::new("/repo");
        // All zero → pruning disabled.
        assert!(prune_args(repo, 0, 0, 0).is_none());
        // Zero keeps are omitted; nonzero ones present.
        let a = prune_args(repo, 7, 0, 2).unwrap();
        assert_eq!(a[0], "prune");
        assert!(a.contains(&"--keep-daily=7".to_string()));
        assert!(a.contains(&"--keep-monthly=2".to_string()));
        assert!(
            !a.iter().any(|x| x.contains("weekly")),
            "zero keeps must be omitted, got {a:?}"
        );
        assert_eq!(*a.last().unwrap(), "/repo");
        // All set → all three flags.
        let b = prune_args(repo, 1, 2, 3).unwrap();
        assert!(b.contains(&"--keep-daily=1".to_string()));
        assert!(b.contains(&"--keep-weekly=2".to_string()));
        assert!(b.contains(&"--keep-monthly=3".to_string()));
    }

    #[test]
    fn passphrase_missing_repo_missing_bootstraps() {
        let dir = std::env::temp_dir().join(format!("keel-bp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bp");
        let repo = dir.join("repo");
        let (p, bootstrapped) = load_or_bootstrap_passphrase(&file, &repo).unwrap();
        assert!(bootstrapped);
        assert_eq!(p.len(), 64); // 32 bytes → 64 hex chars
        assert!(file.is_file());
        let meta = std::fs::metadata(&file).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(meta.permissions().mode() & 0o777, 0o400);
        // Second call must reuse the file, not bootstrap.
        let (p2, boot2) = load_or_bootstrap_passphrase(&file, &repo).unwrap();
        assert!(!boot2);
        assert_eq!(p, p2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn passphrase_missing_repo_exists_refuses() {
        let dir = std::env::temp_dir().join(format!("keel-bp-test2-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        std::fs::write(dir.join("repo").join("config"), b"dummy").unwrap();
        let file = dir.join("bp");
        let e = load_or_bootstrap_passphrase(&file, &dir.join("repo")).unwrap_err();
        assert!(e.to_string().contains("will not invent a passphrase"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn passphrase_file_used_verbatim() {
        let dir = std::env::temp_dir().join(format!("keel-bp-test3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bp");
        let mut f = std::fs::File::create(&file).unwrap();
        f.write_all(b"my-secret-pass\n").unwrap();
        let (p, bootstrapped) = load_or_bootstrap_passphrase(&file, &dir.join("repo")).unwrap();
        assert!(!bootstrapped);
        assert_eq!(p, "my-secret-pass"); // trailing newline trimmed
        std::fs::remove_dir_all(&dir).ok();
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
            let (passphrase, _) = create(&BorgCreateConfig {
                repo: repo.clone(),
                passphrase_file: bp.clone(),
                snapshot: snap.clone(),
                archive: archive.to_string(),
                compression: "auto".to_string(),
                excludes: ex,
            })
            .expect("borg create failed");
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

    /// Passphrase gate for native borg restore (Kyo 2026-12-15: env-only —
    /// no keyboard prompt, no injection; the child inherits the env). The
    /// pure core takes both sources directly — no env manipulation, no TTY.
    #[test]
    fn restore_passphrase_env_only_gate() {
        // env passphrase set → the child inherits it, keel does nothing
        assert!(resolve_restore_passphrase(Some("e".into()), None).is_ok());
        // askpass command set → borg runs it itself
        assert!(resolve_restore_passphrase(None, Some("cmd".into())).is_ok());
        // both set → still fine
        assert!(resolve_restore_passphrase(Some("e".into()), Some("c".into())).is_ok());
        // neither set → the help message (names both variables)
        let err = resolve_restore_passphrase(None, None).unwrap_err().to_string();
        assert!(err.contains("BORG_PASSPHRASE"), "{err}");
        assert!(err.contains("BORG_PASSCOMMAND"), "{err}");
        assert!(err.contains("export"), "{err}");
        // empty env values count as unset
        assert!(resolve_restore_passphrase(Some(String::new()), None).is_err());
        assert!(resolve_restore_passphrase(None, Some(String::new())).is_err());
        assert!(resolve_restore_passphrase(Some(String::new()), Some(String::new())).is_err());
    }

    #[test]
    fn restore_env_extras_match_capture_conventions() {
        let v = restore_env_extras();
        assert!(v.contains(&("BORG_RELOCATED_REPO_ACCESS_IS_OK", "yes")));
        assert!(v.contains(&("BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK", "yes")));
    }

    /// P8 8e.3: the mount argv shape — `borg mount <repo>::<archive> <mnt>`.
    #[test]
    fn mount_argv_shape() {
        let a = mount_argv("/repo", "host-home-2026-12-14", "/tmp/keel-browse-x");
        assert_eq!(a, vec!["mount", "/repo::host-home-2026-12-14", "/tmp/keel-browse-x"]);
    }

    /// P8 8e.3: /proc/mounts field-2 matching (synthetic text, hermetic).
    #[test]
    fn mounts_contain_field_two() {
        let text = "sysfs /sys sysfs rw 0 0\n\
fuseportal /tmp/keel-browse-home-1 fuse.fuseportal rw 0 0\n\
/dev/sda2 / ext4 rw 0 0\n";
        assert!(mounts_contain(text, "/tmp/keel-browse-home-1"));
        assert!(mounts_contain(text, "/sys"));
        assert!(mounts_contain(text, "/"));
        // A path that merely CONTAINS another as a substring must not match.
        assert!(!mounts_contain(text, "/tmp/keel-browse-home"));
        assert!(!mounts_contain(text, "/tmp/keel-browse-home-2"));
        assert!(!mounts_contain("", "/"));
    }

    /// P8 8e.3: busy-check semantics — missing dir usable, empty dir
    /// usable, non-empty dir refused.
    #[test]
    fn browse_mount_busy_dirs() {
        let base = std::env::temp_dir().join(format!("keel-8e3-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let empty = base.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(browse_mount_busy(&empty).is_none(), "empty dir must be usable");
        let full = base.join("full");
        std::fs::create_dir_all(&full).unwrap();
        std::fs::write(full.join("x"), b"x").unwrap();
        let why = browse_mount_busy(&full).unwrap();
        assert!(why.contains("not empty"), "{why}");
        // Missing path → usable (mount_for_browse creates it).
        assert!(browse_mount_busy(&base.join("nope")).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }
}
