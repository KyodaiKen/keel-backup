//! Profile store: where profiles live, listing, path resolution, loading,
//! and the per-profile env file.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use super::schema::Profile;
use super::sources::SourceSpec;

/// Home dirs to search for profiles. Under sudo the INVOKING user's home
/// comes first, then `$HOME` (the target user's, usually /root): keel's
/// config belongs to whoever STARTED keel — `sudo keel` must find the
/// operator's profiles, and new profiles save there too, NOT into /root
/// (bug 20a7115:4 — profiles created under sudo landed in
/// /root/.config/keel/profiles). Only a genuine root run (no SUDO_USER, or
/// SUDO_USER=root, or an unresolvable user) keeps `$HOME` alone.
fn profile_homes() -> Vec<PathBuf> {
    profile_homes_for(
        std::env::var_os("HOME")
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(Path::new),
        std::env::var("SUDO_USER").ok().as_deref(),
        &user_home_via_getent,
    )
}

/// Pure seam for [`profile_homes`]: given the env's HOME, SUDO_USER and a
/// user→home resolver (getent in production), the home list with the
/// invoking user's home FIRST under sudo. Tests pin the order here.
fn profile_homes_for(
    home: Option<&Path>,
    sudo_user: Option<&str>,
    resolve: &dyn Fn(&str) -> Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = Vec::new();
    if let Some(user) = sudo_user.filter(|u| !u.is_empty() && *u != "root") {
        if let Some(hb) = resolve(user) {
            homes.push(hb);
        }
    }
    if let Some(h) = home {
        let hp = h.to_path_buf();
        if !homes.contains(&hp) {
            homes.push(hp);
        }
    }
    homes
}

/// Resolve a user's (name or UID) home directory via `getent` — NSS-aware,
/// unlike a raw /etc/passwd parse (which misses LDAP/systemd-homed users).
fn user_home_via_getent(user: &str) -> Option<PathBuf> {
    let out = std::process::Command::new("getent").args(["passwd", user]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let line = std::str::from_utf8(&out.stdout).ok()?.trim_end();
    // passwd field 6 = home directory
    line.split(':').nth(5).filter(|h| !h.is_empty()).map(PathBuf::from)
}

/// True when ANY profile exists for this user — the default
/// `~/.config/keel/profile.yaml` or any named `~/.config/keel/profiles/*.yaml`.
/// The TUI onboarding (#14) auto-seeds only when this is false: a machine
/// that already has profiles (even named ones the default lookup doesn't
/// load) is not "fresh", and seeding a generic profile there would be noise
/// next to the operator's real ones.
#[cfg(feature = "tui")]
pub fn has_any() -> bool {
    if resolve_path(None).is_ok() {
        return true;
    }
    for home in profile_homes() {
        let dir = home.join(".config/keel/profiles");
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.ends_with(".yaml") || n.ends_with(".yml") {
                    return true;
                }
            }
        }
    }
    false
}

/// One profile the TUI profile switcher (#18) can switch between. `name` is
/// the display label and the `--profile` argument that selects it (the file
/// stem for named profiles, `default` for `profile.yaml`). `is_default` marks
/// the `profile.yaml` the bare `keel` loads when given no `--profile`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_default: bool,
}

/// Enumerate the profiles under one `.config/keel` directory: the default
/// `profile.yaml` (when present) first, then every named `profiles/*.{yaml,yml}`
/// sorted by name. The seam the switcher tests use — [`list_available`] is the
/// HOME-driven wrapper.
pub fn list_available_in(keel_dir: &Path) -> Vec<ProfileEntry> {
    let mut out: Vec<ProfileEntry> = Vec::new();
    let dflt = keel_dir.join("profile.yaml");
    if dflt.is_file() {
        out.push(ProfileEntry {
            name: "default".into(),
            path: dflt,
            is_default: true,
        });
    }
    let dir = keel_dir.join("profiles");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut named: Vec<ProfileEntry> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
                if (ext == "yaml" || ext == "yml") && p.is_file() {
                    let name = p.file_stem()?.to_string_lossy().into_owned();
                    Some(ProfileEntry {
                        name,
                        path: p,
                        is_default: false,
                    })
                } else {
                    None
                }
            })
            .collect();
        named.sort_by(|a, b| a.name.cmp(&b.name));
        out.extend(named);
    }
    out
}

/// Every profile available to switch between for this user: the default
/// `profile.yaml` plus the named `profiles/*.yaml`, across [`profile_homes`]
/// (deduplicated by path). Used by the TUI profile switcher (#18).
#[cfg(feature = "tui")]
pub fn list_available() -> Vec<ProfileEntry> {
    let mut out: Vec<ProfileEntry> = Vec::new();
    for home in profile_homes() {
        for e in list_available_in(&home.join(".config/keel")) {
            if !out.iter().any(|x| x.path == e.path) {
                out.push(e);
            }
        }
    }
    out
}

/// The default profile path for this user: `<first home from
/// [`profile_homes`]>/.config/keel/profile.yaml` — under sudo the invoking
/// user's home, so an onboarding seed (keel #14) never lands in /root
/// (bug 20a7115:4). Also where [`resolve_path`] falls back to when
/// nothing else is given.
#[cfg(feature = "tui")]
pub fn default_path() -> PathBuf {
    profile_homes()
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config/keel/profile.yaml")
}

/// The path a named profile (#18) saves to: `<first home>/.config/keel/
/// profiles/<name>.yaml`. Mirrors [`default_path`]'s home selection — under
/// sudo the INVOKING user's home (bug 20a7115:4) — so a created profile
/// lands where [`resolve_path`] / [`list_available`] look, not in /root.
#[cfg(feature = "tui")]
pub fn named_path(name: &str) -> PathBuf {
    profile_homes()
        .into_iter()
        .next()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config/keel/profiles")
        .join(format!("{name}.yaml"))
}

/// The most recently modified profile under one `.config/keel` directory
/// (default `profile.yaml` + named `profiles/*.yaml`), by mtime. The seam
/// the #02 tests use — [`most_recently_modified`] is the HOME-driven wrapper.
pub fn most_recently_modified_in(keel_dir: &Path) -> Option<PathBuf> {
    list_available_in(keel_dir)
        .into_iter()
        .filter_map(|e| {
            let m = std::fs::metadata(&e.path).ok()?.modified().ok()?;
            Some((m, e.path))
        })
        .max_by_key(|(m, _)| *m)
        .map(|(_, p)| p)
}

/// The most recently modified profile across all [`profile_homes`] — the
/// #02 auto-pick when no default exists: keel starts on the profile the user
/// touched last instead of refusing to start.
pub fn most_recently_modified() -> Option<PathBuf> {
    profile_homes()
        .iter()
        .filter_map(|h| most_recently_modified_in(&h.join(".config/keel")))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

/// Resolve a profile reference to a file path.
///
/// Order: explicit `--profile` (file path or name) → `$KEEL_PROFILE` (same)
/// → `~/.config/keel/profile.yaml` → (#02, Kyo 2026-12-15) the MOST
/// RECENTLY MODIFIED profile when nothing was referenced at all, so a user
/// with only named profiles can start right away (the picker switches).
/// The mtime fallback deliberately does NOT apply when an explicit/env
/// reference was given but unresolvable — that silent-fallback trap is #14,
/// fixed separately; extending it here would make #14 worse.
pub fn resolve_path(explicit: Option<&str>) -> Result<PathBuf> {
    let candidates: Vec<PathBuf> = {
        let mut v = Vec::new();
        let homes = profile_homes();
        for ref_ in [explicit, std::env::var("KEEL_PROFILE").ok().as_deref()].into_iter().flatten()
        {
            let p = PathBuf::from(ref_);
            if p.is_file() {
                v.push(p);
            } else {
                for home in &homes {
                    for ext in ["yaml", "yml"] {
                        let named = home.join(".config/keel/profiles").join(format!("{ref_}.{ext}"));
                        if named.is_file() {
                            v.push(named);
                        }
                    }
                }
            }
        }
        if v.is_empty() {
            for home in &homes {
                let dflt = home.join(".config/keel/profile.yaml");
                if dflt.is_file() {
                    v.push(dflt);
                }
            }
        }
        // #02: no reference given AND no default anywhere → auto-pick the
        // most recently modified profile instead of refusing to start.
        if v.is_empty() && explicit.is_none() && std::env::var("KEEL_PROFILE").is_err() {
            if let Some(p) = most_recently_modified() {
                v.push(p);
            }
        }
        v
    };
    candidates
        .into_iter()
        .next()
        .context("no profile found — pass --profile <path-or-name>, or create one with `keel suggest > profile.yaml`")
}

/// Load and parse the profile.
pub fn load(explicit: Option<&str>) -> Result<(PathBuf, Profile)> {
    let path = resolve_path(explicit)?;
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading profile {}", path.display()))?;
    let profile: Profile =
        serde_yaml::from_str(&text).with_context(|| format!("parsing profile {}", path.display()))?;
    Ok((path, profile))
}

/// True when the profile backs up `/` (a tree source at the root) but has no
/// `kind: gpt` companion source (#6). A root backup without the GPT dump
/// cannot recreate the partition table on a fresh disk — doctor warns on this.
pub fn root_source_without_gpt(prof: &Profile) -> bool {
    let has_root = prof
        .sources
        .iter()
        .any(|s| matches!(s, SourceSpec::Tree { path, .. } if path == std::path::Path::new("/")));
    let has_gpt = prof.sources.iter().any(|s| matches!(s, SourceSpec::Gpt { .. }));
    has_root && !has_gpt
}

/// Load an `env_file` (KEY=VALUE lines) into the process environment.
/// Returns the key names (never the values) for logging.
pub fn load_env_file(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading env file {}", path.display()))?;
    let mut keys = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .with_context(|| format!("bad line in env file {}: {line:?}", path.display()))?;
        let k = k.trim();
        if !k.is_empty() {
            let mut v = v.trim();
            if (v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\'')) {
                v = &v[1..v.len() - 1];
            }
            std::env::set_var(k, v);
            keys.push(k.to_string());
        }
    }
    Ok(keys)
}

/// Expand a leading `~/` in a profile-supplied path (e.g. `env_file`).
///
/// Under `sudo`, `HOME` is reset to the target user's home (/root), but the
/// `~` in a profile belongs to the user who STARTED keel (field-test bug
/// #11: `~/secrets/keel.env` resolved to `/root/secrets/keel.env` → "not
/// found"). `SUDO_UID` names the invoking user when elevated; otherwise
/// plain `HOME` is the right answer.
pub fn expand_home(p: &Path) -> PathBuf {
    expand_home_with(p, invoking_home().as_deref())
}

fn invoking_home() -> Option<PathBuf> {
    if let Some(uid) = std::env::var_os("SUDO_UID") {
        if let Some(home) = uid.to_str().and_then(user_home_via_getent) {
            return Some(home);
        }
        // getent failed (unknown uid?) — fall through to HOME rather than guess.
    }
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

fn expand_home_with(p: &Path, home: Option<&Path>) -> PathBuf {
    if let Some(rest) = p.to_str().and_then(|s| s.strip_prefix("~/")) {
        if let Some(home) = home {
            return home.join(rest);
        }
    }
    p.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn most_recently_modified_in_picks_newest() {
        use std::time::{Duration, SystemTime};
        let dir =
            std::env::temp_dir().join(format!("keel-02-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("profiles")).unwrap();
        let touch = |rel: &str, age: Duration| {
            let p = dir.join(rel);
            std::fs::write(&p, "name: x\n").unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            f.set_modified(SystemTime::now() - age).unwrap();
            p
        };

        // Empty dir → None.
        assert_eq!(most_recently_modified_in(&dir), None);

        // Only the default → the default.
        let dflt = touch("profile.yaml", Duration::from_secs(60));
        assert_eq!(most_recently_modified_in(&dir), Some(dflt.clone()));

        // A NEWER named profile beats the default (and beats the alphabetically
        // first named one — #02 says mtime, not sort order).
        let older = touch("profiles/zzz-old.yaml", Duration::from_secs(3600));
        let newer = touch("profiles/aaa-new.yaml", Duration::from_secs(10));
        assert_eq!(most_recently_modified_in(&dir), Some(newer.clone()));
        // Sanity: the older one exists and is indeed older.
        assert!(older.is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_source_without_gpt_flags_missing_companion() {
        // root backed up, no gpt → warn
        let no_gpt = r#"
name: x
destination:
  mount_point: /m
sources:
  - path: /
    category: os
    name: rootfs
"#;
        let p: Profile = serde_yaml::from_str(no_gpt).unwrap();
        assert!(root_source_without_gpt(&p));

        // root + gpt companion → ok
        let with_gpt = r#"
name: x
destination:
  mount_point: /m
sources:
  - path: /
    category: os
    name: rootfs
  - kind: gpt
"#;
        let p: Profile = serde_yaml::from_str(with_gpt).unwrap();
        assert!(!root_source_without_gpt(&p));

        // gpt only (no root) → not our concern
        let gpt_only = r#"
name: x
destination:
  mount_point: /m
sources:
  - kind: gpt
"#;
        let p: Profile = serde_yaml::from_str(gpt_only).unwrap();
        assert!(!root_source_without_gpt(&p));

        // non-root tree only → not our concern
        let other = r#"
name: x
destination:
  mount_point: /m
sources:
  - path: /home
    category: home
"#;
        let p: Profile = serde_yaml::from_str(other).unwrap();
        assert!(!root_source_without_gpt(&p));
    }

    #[test]
    fn profile_homes_puts_invoking_user_first_under_sudo() {
        // Bug 20a7115:4 — under sudo, HOME is /root but keel's config
        // belongs to whoever started it. The FIRST home is where new
        // profiles save (default_path/named_path) and where lookups find
        // them first.
        let resolve = |u: &str| match u {
            "kyo" => Some(PathBuf::from("/home/kyo")),
            _ => None,
        };
        // sudo kyo: invoking user first, /root second (still searched).
        assert_eq!(
            profile_homes_for(Some(Path::new("/root")), Some("kyo"), &resolve),
            vec![PathBuf::from("/home/kyo"), PathBuf::from("/root")]
        );
        // Genuine root run (no SUDO_USER) → $HOME alone.
        assert_eq!(
            profile_homes_for(Some(Path::new("/root")), None, &resolve),
            vec![PathBuf::from("/root")]
        );
        // root elevating further (SUDO_USER=root) → $HOME alone.
        assert_eq!(
            profile_homes_for(Some(Path::new("/root")), Some("root"), &resolve),
            vec![PathBuf::from("/root")]
        );
        // Unresolvable sudo user (getent miss) → fall back to $HOME.
        assert_eq!(
            profile_homes_for(Some(Path::new("/root")), Some("ghost"), &resolve),
            vec![PathBuf::from("/root")]
        );
        // Empty SUDO_USER → same as no SUDO_USER.
        assert_eq!(
            profile_homes_for(Some(Path::new("/home/kyo")), Some(""), &resolve),
            vec![PathBuf::from("/home/kyo")]
        );
        // Dedupe when HOME already IS the invoking user's home.
        assert_eq!(
            profile_homes_for(Some(Path::new("/home/kyo")), Some("kyo"), &resolve),
            vec![PathBuf::from("/home/kyo")]
        );
        // No HOME at all → just the resolved sudo home.
        assert_eq!(
            profile_homes_for(None, Some("kyo"), &resolve),
            vec![PathBuf::from("/home/kyo")]
        );
    }

    #[test]
    fn expand_home_uses_invoking_user_home_under_sudo() {
        // Field-test bug #11: the elevated run goes through `sudo`, which
        // resets HOME to the target user's home — `~/secrets/keel.env` then
        // resolved to /root/secrets/keel.env ("not found"). The pure helper
        // takes the already-resolved invoking-user home; `invoking_home()`
        // gets it from SUDO_UID+getent when sudo is in play, else HOME.
        assert_eq!(
            expand_home_with(Path::new("~/secrets/keel.env"), Some(Path::new("/home/kyo"))),
            PathBuf::from("/home/kyo/secrets/keel.env")
        );
        // No home resolvable → path untouched (previous behaviour).
        assert_eq!(
            expand_home_with(Path::new("~/secrets/keel.env"), None),
            PathBuf::from("~/secrets/keel.env")
        );
        // Absolute paths pass through unchanged.
        assert_eq!(
            expand_home_with(Path::new("/home/kyo/x"), Some(Path::new("/root"))),
            PathBuf::from("/home/kyo/x")
        );
        // Bare `~` (no slash) is not a file path — left alone.
        assert_eq!(
            expand_home_with(Path::new("~"), Some(Path::new("/home/kyo"))),
            PathBuf::from("~")
        );
    }
}
