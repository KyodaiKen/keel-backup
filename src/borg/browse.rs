//! The restore-TUI browse side: `borg mount` of one archive into a mount
//! point (env-only passphrase posture — keel never injects the value) plus
//! the shared restore env extras. Split out of the monolithic borg.rs
//! (refactor phase 1, 2026-12-25).

// The mount/browse helpers below are TUI-only; their imports go with them
// (restore_env_extras, the CLI-shared part, needs none of them).
#[cfg(feature = "tui")]
use std::path::Path;
#[cfg(feature = "tui")]
use std::process::Command;

#[cfg(feature = "tui")]
use anyhow::{bail, Context, Result};

#[cfg(feature = "tui")]
use super::passphrase::require_restore_passphrase;

/// Env shared by every restore-side borg invocation — same conventions as
/// capture: the repo lives on a drive that moves between machines by design.
pub fn restore_env_extras() -> Vec<(&'static str, &'static str)> {
    vec![
        ("BORG_RELOCATED_REPO_ACCESS_IS_OK", "yes"),
        ("BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK", "yes"),
    ]
}

// ---------------------------------------------------------------------------
// Mount / browse (P8 Inc 8e.3): `borg mount` for browsing an archive in
// the restore TUI. Same env-only passphrase posture as restore — keel
// never injects the value; the borg child inherits whatever is already in
// the environment.
// ---------------------------------------------------------------------------

/// The `borg mount` argv for browsing one archive — pure, for tests.
#[cfg(feature = "tui")]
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
#[cfg(feature = "tui")]
pub(crate) fn mounts_contain(mounts_text: &str, mnt: &str) -> bool {
    mounts_text
        .lines()
        .any(|l| l.split_whitespace().nth(1).is_some_and(|f| f == mnt))
}

/// Why `mnt` cannot serve as a browse mount point — or `None` when it is
/// usable: already mounted (per /proc/mounts), not a directory, or an
/// existing NON-EMPTY dir (something lives there — never hide it under a
/// mount). A missing path is usable; [`mount_for_browse`] creates it.
#[cfg(feature = "tui")]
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
#[cfg(feature = "tui")]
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
#[cfg(feature = "tui")]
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

    #[test]
    fn restore_env_extras_match_capture_conventions() {
        let v = restore_env_extras();
        assert!(v.contains(&("BORG_RELOCATED_REPO_ACCESS_IS_OK", "yes")));
        assert!(v.contains(&("BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK", "yes")));
    }

    /// P8 8e.3: the mount argv shape — `borg mount <repo>::<archive> <mnt>`.
    #[test]
    #[cfg(feature = "tui")]
    fn mount_argv_shape() {
        let a = mount_argv("/repo", "host-home-2026-12-14", "/tmp/keel-browse-x");
        assert_eq!(a, vec!["mount", "/repo::host-home-2026-12-14", "/tmp/keel-browse-x"]);
    }

    /// P8 8e.3: /proc/mounts field-2 matching (synthetic text, hermetic).
    #[test]
    #[cfg(feature = "tui")]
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
    #[cfg(feature = "tui")]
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
