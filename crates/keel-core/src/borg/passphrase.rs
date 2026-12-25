//! Passphrase handling for borg: the capture-side env-first
//! resolution (#11c, Kyo 2026-12-15 — `BORG_PASSPHRASE`/`BORG_PASSCOMMAND` win,
//! `passphrase_file` is the legacy raw-file fallback + bootstrap target) and the
//! restore-side env-only gate (keel never prompts nor injects on restore).
//! Split out of the monolithic borg.rs (refactor phase 1, 2026-12-25).

use std::path::Path;

use anyhow::{bail, Context, Result};

/// `repo/config` exists → borg considers the repo initialized.
pub(crate) fn repo_exists(repo: &Path) -> bool {
    repo.join("config").is_file()
}

/// Where the capture-side passphrase came from (#11c).
#[derive(Debug, PartialEq)]
pub(crate) enum PassSource {
    /// `BORG_PASSPHRASE` already in the process env (profile `env_file`).
    Env,
    /// Legacy raw `passphrase_file` (one line, e.g. bp.txt).
    File,
}

/// Resolution outcome of [`resolve_capture_pass`].
#[derive(Debug, PartialEq)]
pub(crate) enum PassResolution {
    /// Explicit passphrase value; the `PassSource` says where it came from.
    Value(String, PassSource),
    /// `BORG_PASSCOMMAND` is set (and no `BORG_PASSPHRASE`): borg
    /// authenticates itself from the inherited environment — keel must NOT
    /// set `BORG_PASSPHRASE` (an empty value in [`borg_env`] is skipped).
    HandOff,
    /// No passphrase source anywhere and the repo does not exist yet: keel
    /// may bootstrap one into `passphrase_file`.
    Bootstrap,
}

/// True when `text` looks like an env file (a non-comment `KEY=*** line
/// with a plausible shell-identifier key). Used ONLY to refuse env-shaped
/// `passphrase_file` values — keel never extracts values from it (#11 trap).
fn looks_like_env_file(text: &str) -> bool {
    text.lines().any(|l| {
        let l = l.trim();
        let Some((k, _v)) = l.split_once('=') else { return false };
        if l.is_empty() || l.starts_with('#') {
            return false;
        }
        let k = k.trim();
        !k.is_empty()
            && !k.chars().next().is_some_and(|c| c.is_ascii_digit())
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// #11c passphrase resolution for the capture side — PURE core (takes the
/// env sources directly, no `std::env` access), so it is unit-testable.
///
/// Order (env-first, Kyo 2026-12-15): `BORG_PASSPHRASE` env → `BORG_PASSCOMMAND`
/// env (hand-off) → legacy raw `passphrase_file` (env-shaped content is
/// REFUSED, never parsed) → bootstrap (repo missing) or refuse (live repo).
pub(crate) fn resolve_capture_pass(
    env_pass: Option<String>,
    env_command: Option<String>,
    file: &Path,
    repo_exists: bool,
) -> Result<PassResolution> {
    if let Some(p) = env_pass.filter(|v| !v.trim().is_empty()) {
        return Ok(PassResolution::Value(p, PassSource::Env));
    }
    if env_command.filter(|v| !v.trim().is_empty()).is_some() {
        return Ok(PassResolution::HandOff);
    }
    if file.is_file() {
        let text = std::fs::read_to_string(file)
            .with_context(|| format!("reading passphrase file {}", file.display()))?;
        if looks_like_env_file(&text) {
            bail!(
                "passphrase_file {} looks like an ENV FILE (KEY=*** lines) — \
                 keel will not send the whole file as a passphrase. Put \
                 `BORG_PASSPHRASE=*** in the profile's `env_file:` \
                 (keel loads it literally, `$`-safe), then clear \
                 `passphrase_file` (empty is fine), or point \
                 `passphrase_file` at a raw one-line file.",
                file.display()
            );
        }
        let p = text.trim();
        if p.is_empty() {
            bail!("passphrase file {} is empty", file.display());
        }
        return Ok(PassResolution::Value(p.to_string(), PassSource::File));
    }
    if repo_exists {
        bail!(
            "no borg passphrase available: repo already exists, but \
             BORG_PASSPHRASE is not in the environment (profile `env_file:`) \
             and passphrase file {} is missing — keel will not invent a \
             passphrase for a live repo (you would never unlock it). Set \
             `BORG_PASSPHRASE` via `env_file:` or restore the file.",
            file.display()
        );
    }
    if file.as_os_str().is_empty() {
        bail!(
            "no borg passphrase source and `methods.borg.passphrase_file` is \
             unset — set `BORG_PASSPHRASE` via the profile's `env_file:`, or \
             set `passphrase_file` as the storage for a keel-generated one"
        );
    }
    Ok(PassResolution::Bootstrap)
}

/// Generate a 256-bit random passphrase, write it `0400` to `file`, return
/// the value. Bootstrap only — reached exclusively via [`PassResolution::Bootstrap`].
pub(super) fn bootstrap_passphrase(file: &Path) -> Result<String> {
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
    Ok(hex)
}

/// Env-agnostic passphrase resolution for `file`/`repo` — the thin legacy
/// core (no env sources); [`create`] uses the env-aware [`resolve_capture_pass`].
/// Returns `(passphrase, bootstrapped)`; the value is never logged.
/// Test-only since the #11 (c) refactor: production always goes through the
/// env-aware path, but the tests exercise this thin wrapper.
#[cfg(test)]
pub(crate) fn load_or_bootstrap_passphrase(file: &Path, repo: &Path) -> Result<(String, bool)> {
    match resolve_capture_pass(None, None, file, repo_exists(repo))? {
        PassResolution::Value(p, _) => Ok((p, false)),
        PassResolution::HandOff => bail!("internal: hand-off without env sources"),
        PassResolution::Bootstrap => Ok((bootstrap_passphrase(file)?, true)),
    }
}

/// Base environment shared by every borg invocation here. An EMPTY
/// passphrase means hand-off (`BORG_PASSCOMMAND` inherited from our env) —
/// `BORG_PASSPHRASE` is then left unset on purpose; setting it empty would
/// shadow the hand-off.
pub(super) fn borg_env(passphrase: &str) -> Vec<(&str, &str)> {
    let mut v = vec![
        // The repo is on a drive that moves between machines by design.
        ("BORG_RELOCATED_REPO_ACCESS_IS_OK", "yes"),
        // Defensive parity with the legacy transfer script; harmless for
        // encrypted repos.
        ("BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK", "yes"),
    ];
    if !passphrase.is_empty() {
        v.insert(0, ("BORG_PASSPHRASE", passphrase));
    }
    // borg's JSON output (`--log-json` / `--json`) depends on the locale
    // being UTF-8 — borg bug #2273: Python picks the stderr/stdout encoding
    // from the locale, and "C"/"ASCII" locales mangle (or crash on) the
    // non-ASCII paths a home directory full of umlauts contains. keel runs
    // under sudo (which strips LANG/LC_* by default) or from a TUI whose
    // env may carry no locale at all — so when NOTHING in our env declares
    // UTF-8, force C.UTF-8 (present on every glibc system keel targets;
    // an explicit UTF-8 locale in the env always wins).
    let locale_utf8 = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .any(|v| {
            let u = v.to_ascii_uppercase();
            u.contains("UTF-8") || u.contains("UTF8")
        });
    if !locale_utf8 {
        v.push(("LC_ALL", "C.UTF-8"));
    }
    v
}

// ---------------------------------------------------------------------------
// Restore side (P8 Inc 8d): passphrase resolution for the native borg restore.
// ---------------------------------------------------------------------------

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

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

    // ---- #11c: env-first passphrase resolution (pure core) ----

    fn tmp_env_file(name: &str, content: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("keel-11c-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join(name);
        std::fs::write(&f, content).unwrap();
        f
    }

    #[test]
    fn resolve_env_pass_wins_over_file() {
        let f = tmp_env_file("bp1", "file-pass\n");
        let r = resolve_capture_pass(Some("env-pass".into()), None, &f, true).unwrap();
        assert_eq!(r, PassResolution::Value("env-pass".into(), PassSource::Env));
    }

    #[test]
    fn resolve_env_empty_counts_as_unset() {
        let f = tmp_env_file("bp2", "file-pass\n");
        let r = resolve_capture_pass(Some(String::new()), None, &f, true).unwrap();
        assert_eq!(r, PassResolution::Value("file-pass".into(), PassSource::File));
    }

    #[test]
    fn resolve_passcommand_handoff_beats_file() {
        // env-first: a hand-off source wins over the legacy file fallback.
        let f = tmp_env_file("bp3", "file-pass\n");
        let r = resolve_capture_pass(None, Some("cat /run/secrets/borg".into()), &f, true).unwrap();
        assert_eq!(r, PassResolution::HandOff);
        // empty command counts as unset → file fallback
        let r = resolve_capture_pass(None, Some(String::new()), &f, true).unwrap();
        assert_eq!(r, PassResolution::Value("file-pass".into(), PassSource::File));
    }

    #[test]
    fn resolve_env_shaped_file_is_refused_not_parsed() {
        // The #11 trap: an env file pointed at as passphrase_file must be
        // REFUSED with guidance — never sent whole, never value-extracted.
        let f = tmp_env_file("bp4", "# comment\nBORG_PASSPHRASE=***\n");
        let e = resolve_capture_pass(None, None, &f, true).unwrap_err().to_string();
        assert!(e.contains("ENV FILE"), "{e}");
        assert!(e.contains("env_file"), "{e}");
    }

    #[test]
    fn resolve_bootstrap_and_refuse_branches() {
        let dir = std::env::temp_dir().join(format!("keel-11c-miss-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("nope");
        // no sources + repo missing + file path set → Bootstrap
        assert_eq!(resolve_capture_pass(None, None, &missing, false).unwrap(), PassResolution::Bootstrap);
        // no sources + LIVE repo → refuse ("will not invent")
        let e = resolve_capture_pass(None, None, &missing, true).unwrap_err().to_string();
        assert!(e.contains("will not invent a passphrase"), "{e}");
        // no sources + repo missing + EMPTY file path → actionable refusal
        let e = resolve_capture_pass(None, None, Path::new(""), false).unwrap_err().to_string();
        assert!(e.contains("passphrase_file"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn looks_like_env_file_shapes() {
        assert!(looks_like_env_file("BORG_PASSPHRASE=***\n"));
        assert!(looks_like_env_file("# c\nA_1=x\n"));
        // raw passphrases never look like env files
        assert!(!looks_like_env_file("64-hex-chars-are-fine-no-equals-here0000000000\n"));
        assert!(!looks_like_env_file("\n# only comments\n"));
        assert!(!looks_like_env_file("=novalue\n")); // empty key
        assert!(!looks_like_env_file("9bad=x\n")); // key starts with digit
    }

    #[test]
    fn borg_env_skips_empty_passphrase() {
        // hand-off: no BORG_PASSPHRASE key at all (an empty one would shadow
        // the inherited BORG_PASSCOMMAND)
        let v = borg_env("");
        assert!(!v.iter().any(|(k, _)| *k == "BORG_PASSPHRASE"));
        assert!(v.contains(&("BORG_RELOCATED_REPO_ACCESS_IS_OK", "yes")));
        // normal: key present
        let v = borg_env("sec");
        assert!(v.contains(&("BORG_PASSPHRASE", "sec")));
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

}
