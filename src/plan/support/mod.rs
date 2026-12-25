//! Run support: destination mounting, restore-script generation, artifact
//! sealing (chmod 600), retention pruning.
//!
//! REFACTOR phase 1 (2026-12-25): the monolithic support.rs moved into
//! submodules — [`mounts`] (the destination mount verification cluster)
//! and [`artifacts`] (RESTORE.sh generation + sealing). The day dir,
//! engine labels/descriptions, the `sh` helper and retention pruning
//! stay here. Pure code movement — behavior unchanged.

mod artifacts;
mod mounts;

// Named re-exports keep the pre-split `crate::plan::support::X` paths
// working (run.rs + build.rs). day_dir_for, engine_label, describe_
// method, sh and prune_old live here directly.
pub(crate) use artifacts::{seal_artifacts, sudo_owner, write_restore_script};
pub(crate) use mounts::{mount_destination, nested_send_targets};

use std::path::PathBuf;

use anyhow::Result;

use crate::detect::hostname;
use crate::profile::{Destination, Profile};

use super::types::{Method, MethodKind, Plan};

/// day_dir = `<mount_point>/<backups_dir>/<date>/<host>` — the ONE source of
/// truth, shared by plan build (initial value) and the run pipeline.
/// UX1 fix (Kyo 2026-12-22 offline field test): `mount_destination` may
/// REWRITE `dest.mount_point` (adopted an existing mount at a different
/// target), so `run` recomputes the day dir AFTER that call — otherwise the
/// payloads land in the stale path (the live env's overlay) and are lost on
/// reboot. Pure fn of the destination + clock, so build and run stay in sync.
pub(crate) fn day_dir_for(dest: &Destination) -> PathBuf {
    let backups_dir = if dest.backups_dir.is_empty() {
        "backups"
    } else {
        &dest.backups_dir
    };
    dest.mount_point
        .join(backups_dir)
        .join(&crate::engine::date_local())
        .join(&hostname())
}

pub(crate) fn engine_label(k: MethodKind) -> String {
    match k {
        MethodKind::Btrfs => "btrfs-send".into(),
        MethodKind::Borg => "borg".into(),
        MethodKind::Tar => "tar".into(),
        MethodKind::Squashfs => "squashfs".into(),
        MethodKind::Plain => "plain".into(),
    }
}

pub(crate) fn describe_method(m: &Method, profile: &Profile) -> String {
    match m.kind {
        MethodKind::Btrfs => "stream".into(),
        MethodKind::Borg => {
            if let Some(bc) = &profile.methods.borg {
                format!("borg {}", bc.repo.display())
            } else {
                "borg".into()
            }
        }
        MethodKind::Tar => "tar+zstd (whole tree, excludes applied)".into(),
        MethodKind::Squashfs => "squashfs image (zstd, excludes expanded per depth)".into(),
        MethodKind::Plain => "plain files (capture dir is the backup)".into(),
    }
}

/// Small shell helper for the `chmod`/`chown` coreutils (keel's style: shell out).
pub(crate) fn sh(args: &[String]) -> Result<String, String> {
    let out = std::process::Command::new(&args[0])
        .args(&args[1..])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::new())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Prune old day directories for THIS host, keeping the newest `keep`.
pub(crate) fn prune_old(plan: &Plan, keep: u32) -> Option<String> {
    // day_dir = <backups_root>/YYYY-MM-DD/<host>
    let Some(date_dir) = plan.day_dir.parent() else {
        return None;
    };
    let Some(backups_root) = date_dir.parent() else {
        return None;
    };
    let Ok(rd) = std::fs::read_dir(backups_root) else {
        return None;
    };
    let host = hostname();
    let mut dates: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .map(|n| {
                    let b: Vec<char> = n.to_string_lossy().chars().collect();
                    b.len() == 10
                        && b[4] == '-'
                        && b[7] == '-'
                        && b[0].is_ascii_digit()
                        && b[5].is_ascii_digit()
                })
                .unwrap_or(false)
        })
        .filter(|p| p.join(&host).is_dir())
        .collect();
    dates.sort();
    let drop_n = dates.len().saturating_sub(keep as usize);
    let drop: Vec<PathBuf> = dates.into_iter().take(drop_n).collect();
    let mut removed = Vec::new();
    for d in &drop {
        let hostdir = d.join(&host);
        let _ = std::fs::remove_dir_all(&hostdir);
        let _ = std::fs::remove_dir(d);
        removed.push(hostdir.display().to_string());
    }
    if removed.is_empty() {
        None
    } else {
        Some(format!(
            "retention: pruned {} old backup(s), e.g. {}",
            removed.len(),
            removed.first().map(String::as_str).unwrap_or("")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn day_dir_for_follows_rewritten_mount_point() {
        // UX1 fix (Kyo 2026-12-22 offline field test): mount_destination
        // can ADOPT an existing mount at a different target and rewrite
        // `dest.mount_point`. The day dir must follow the REWRITTEN value —
        // the old flow froze it at build time and the offline run wrote its
        // payloads into the live env's overlay (lost on reboot).
        let mut dest = Destination {
            candidates: vec![],
            mount_point: "/mnt/backup".into(),
            backups_dir: "backups".into(),
            min_free: None,
        };
        let stale = day_dir_for(&dest);
        assert!(stale.starts_with("/mnt/backup/backups/"));
        // Simulate the adoption: mount_point rewritten to the live mount.
        dest.mount_point = "/run/media/liveuser/Borg4TLexar".into();
        let fresh = day_dir_for(&dest);
        assert!(
            fresh.starts_with("/run/media/liveuser/Borg4TLexar/backups/"),
            "day_dir must follow the adopted mount point, got {}",
            fresh.display()
        );
        // Same layout otherwise: <mp>/<backups_dir>/<date>/<host>.
        let host = crate::detect::hostname();
        assert_eq!(fresh.file_name().unwrap(), host.as_str());
        assert_eq!(fresh.parent().unwrap().parent().unwrap(), Path::new("/run/media/liveuser/Borg4TLexar/backups"));
        // backups_dir is honoured (custom name + empty-string default).
        dest.backups_dir = "dd".into();
        assert!(day_dir_for(&dest).starts_with("/run/media/liveuser/Borg4TLexar/dd/"));
        dest.backups_dir = String::new();
        assert!(day_dir_for(&dest).starts_with("/run/media/liveuser/Borg4TLexar/backups/"));
    }

}
