//! The capability registry: what THIS system can back up, and why.
//! Every entry carries an applicability verdict plus a human-readable reason
//! and evidence (`keel doctor`, TUI capabilities tab).

use std::path::Path;

use super::disks::disk_for_mountpoint;
use super::sys::euid;
use super::sys::fs_type;
use super::sys::which;

/// One backup capability as seen by the current system.
#[derive(Debug, Clone)]
pub struct Capability {
    /// Stable id, e.g. `btrfs-send`.
    /// Read by the TUI capabilities tab (render/panels.rs); headless builds
    /// never read it — and struct-literal fields take no cfg, so this is a
    /// targeted allow rather than a cfg gate (Phase 2 warning cleanup).
    #[cfg_attr(not(feature = "tui"), allow(dead_code))]
    pub id: &'static str,
    /// Human title.
    pub title: String,
    /// True when this system could use this capability.
    pub applicable: bool,
    /// Why it is applicable / hidden (one line, shown in the "i" view).
    pub reason: String,
    /// Concrete evidence (fstypes, binary paths, mounts).
    pub evidence: Vec<String>,
    /// True when the keel engine for it is implemented in this version.
    /// Applicable-but-unimplemented engines are visible but not selectable.
    pub implemented: bool,
}

/// The full capability verdict for the current system.
pub fn registry() -> Vec<Capability> {
    let mut caps = Vec::new();

    let root_fs = fs_type(Path::new("/"));
    let home_fs = fs_type(Path::new("/home"));
    let btrfs_bin = which("btrfs");
    let zstd_bin = which("zstd");
    let tar_bin = which("tar");
    let squash_bin = which("mksquashfs");
    let borg_bin = which("borg");
    let pg_bin = which("pg_dump");
    let podman_bin = which("podman");
    let sfdisk_bin = which("sfdisk");
    let root = euid() == 0;

    let any_btrfs = matches!(root_fs.as_deref(), Some("btrfs")) || matches!(home_fs.as_deref(), Some("btrfs"));

    caps.push(Capability {
        id: "btrfs-send",
        title: "btrfs send/receive — subvolume streams".into(),
        applicable: any_btrfs && btrfs_bin.is_some() && zstd_bin.is_some() && root,
        reason: if any_btrfs && btrfs_bin.is_some() && zstd_bin.is_some() && root {
            format!("btrfs on /: {}, /home: {}; tools present",
                    matches!(root_fs.as_deref(), Some("btrfs")),
                    matches!(home_fs.as_deref(), Some("btrfs")))
        } else if !any_btrfs {
            "no btrfs mounts on this system".into()
        } else if !root {
            "btrfs found but keel needs root to snapshot (re-run via sudo)".into()
        } else {
            "btrfs tools or zstd missing".into()
        },
        evidence: vec![
            format!("/ fstype = {:?}", root_fs),
            format!("/home fstype = {:?}", home_fs),
            format!("btrfs = {:?}", btrfs_bin),
            format!("zstd = {:?}", zstd_bin),
            format!("euid = {}", euid()),
        ],
        implemented: true,
    });

    caps.push(Capability {
        id: "tar-zstd",
        title: "tar + zstd — whole-tree archive".into(),
        applicable: tar_bin.is_some() && zstd_bin.is_some(),
        reason: if tar_bin.is_some() && zstd_bin.is_some() {
            "fallback engine for non-COW filesystems (ext4, xfs without reflinks…)".into()
        } else {
            "tar or zstd missing".into()
        },
        evidence: vec![format!("tar = {:?}", tar_bin), format!("zstd = {:?}", zstd_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "squashfs",
        title: "mksquashfs — read-only image".into(),
        applicable: squash_bin.is_some(),
        reason: if squash_bin.is_some() {
            "image engine for home/extra payloads".into()
        } else {
            "mksquashfs missing".into()
        },
        evidence: vec![format!("mksquashfs = {:?}", squash_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "borg",
        title: "borg — deduplicated, incremental archives".into(),
        applicable: borg_bin.is_some(),
        reason: if borg_bin.is_some() {
            "repo + passphrase file configured per profile (methods.borg); passphrase is never hardcoded".into()
        } else {
            "borg binary missing".into()
        },
        evidence: vec![format!("borg = {:?}", borg_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "pg-dump",
        title: "pg_dump -Fc — PostgreSQL".into(),
        applicable: pg_bin.is_some(),
        reason: if pg_bin.is_some() {
            "databases are listed in the profile".into()
        } else {
            "pg_dump missing (no PostgreSQL tools found)".into()
        },
        evidence: vec![format!("pg_dump = {:?}", pg_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "podman-save",
        title: "podman commit+save — container state".into(),
        applicable: podman_bin.is_some(),
        reason: if podman_bin.is_some() {
            "containers are listed in the profile".into()
        } else {
            "podman missing".into()
        },
        evidence: vec![format!("podman = {:?}", podman_bin)],
        implemented: true,
    });

    caps.push(Capability {
        id: "systemd-state",
        title: "systemctl list-unit-files — unit state snapshot".into(),
        applicable: which("systemctl").is_some(),
        reason: if which("systemctl").is_some() {
            "enabled/masked unit list captured for bare-metal restore".into()
        } else {
            "systemctl missing (not a systemd host?)".into()
        },
        evidence: vec![format!("systemctl = {:?}", which("systemctl"))],
        implemented: true,
    });

    caps.push(Capability {
        id: "gpt",
        title: "GPT / bare-metal layout dump".into(),
        applicable: sfdisk_bin.is_some(),
        reason: if sfdisk_bin.is_some() {
            "partition table + drive metadata for bare-metal restore".into()
        } else {
            "sfdisk missing".into()
        },
        evidence: {
            let mut v = vec![format!("sfdisk = {:?}", sfdisk_bin)];
            if let Some(d) = disk_for_mountpoint("/") {
                v.push(format!("disk holding / = /dev/{}", d));
            }
            v
        },
        implemented: true,
    });

    caps.push(Capability {
        id: "efi",
        title: "UEFI / boot partition archive".into(),
        applicable: Path::new("/boot/efi").is_dir() || Path::new("/boot").is_dir(),
        reason: if Path::new("/boot/efi").is_dir() {
            "/boot/efi present".into()
        } else if Path::new("/boot").is_dir() {
            "/boot present (no /boot/efi found)".into()
        } else {
            "no /boot directory".into()
        },
        evidence: vec![
            format!("/boot/efi = {:?}", Path::new("/boot/efi").is_dir()),
            format!("/boot = {:?}", Path::new("/boot").is_dir()),
            format!("efibootmgr = {:?}", which("efibootmgr")),
        ],
        implemented: true,
    });

    caps.push(Capability {
        id: "creds",
        title: "credentials snapshot (shadow, sudoers.d, machine-id)".into(),
        applicable: Path::new("/etc/shadow").exists(),
        reason: if Path::new("/etc/shadow").exists() {
            "/etc/shadow present (root can read it)".into()
        } else {
            "no /etc/shadow found".into()
        },
        evidence: vec![format!("/etc/shadow = {:?}", Path::new("/etc/shadow").exists())],
        implemented: true,
    });

    caps
}
