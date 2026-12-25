//! e1 (Kyo, 2026-12-19): backup-root DISCOVERY — keel finds the backup
//! roots itself instead of making the user know the path:
//!
//! 1. **mounted candidates** — every real mount point from
//!    `/proc/self/mounts` that passes the cheap [`looks_like_backup_root`]
//!    probe (`<mp>/backups` dir, or a day dir at depth ≤2);
//! 2. **auto-mounted candidates** — as root, unmounted partitions with a
//!    real filesystem (lsblk) are mounted READ-ONLY under
//!    `/mnt/keel-disc-*` (the sweep's territory — [`crate::mounts`]) and
//!    probed too.
//!
//! Each candidate root is then scanned with [`scan_backups`] (the same
//! layout-agnostic walk as `--scan`); roots with ≥1 day dir are returned.
//!
//! Q③ posture: the auto-mount guards are RETURNED to the caller — hold
//! them for as long as the day dirs must stay readable, and they tear
//! down on ANY unwinding exit (normal return, `Err`, panic). The TUI
//! holds them in [`hold_guards`] + [`teardown_held`] (normal quit path);
//! signal deaths and SIGKILL leaks fall to the next run's startup sweep,
//! exactly like every other keel mount.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::mounts::MountGuard;

use super::scan::{scan_backups, FoundDay};

/// Pseudo/virtual filesystem types that never hold a backup root —
/// skipped before the probe so the candidate list stays small. Everything
/// else (ext4/btrfs/xfs/vfat/… AND the live-root types) stays a candidate;
/// the probe decides (a live root has no `backups/` dir, so it costs one
/// failed read_dir).
const PSEUDO_FSTYPES: &[&str] = &[
    "proc", "sysfs", "devtmpfs", "devpts", "tmpfs", "cgroup", "cgroup2",
    "pstore", "debugfs", "tracefs", "securityfs", "configfs", "fusectl",
    "binfmt_misc", "mqueue", "hugetlbfs", "ramfs", "autofs", "efivarfs",
    "bpf",
];

/// Pure: parse `/proc/self/mounts` text → deduplicated candidate mount
/// points. Skips pseudo filesystems, keel's own `/mnt/keel-*` discovery
/// mounts, and malformed lines. Mount order preserved (dedup keeps the
/// first occurrence — bind mounts list the same point twice).
pub(crate) fn mount_candidates(mounts: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for line in mounts.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 3 {
            continue;
        }
        let (mp, fstype) = (f[1], f[2]);
        if PSEUDO_FSTYPES.contains(&fstype) {
            continue;
        }
        // /proc/self/mounts escapes spaces as \040 — a mount point with
        // an escape can't be used verbatim anyway; skip those.
        if mp.contains("\\040") {
            continue;
        }
        let p = PathBuf::from(mp);
        // STRING prefix — Path::starts_with is component-wise and would
        // never match the partial "keel-" component (same trap mounts.rs
        // documents for the sweep).
        if mp.starts_with("/mnt/keel-") {
            continue; // our own discovery mounts — never re-discover
        }
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// The cheap backup-root probe: `<mp>/backups` is a dir (the standard
/// layout — `<root>/backups/<date>/<host>`), OR a day dir sits at depth
/// ≤2 (`<mp>/manifest.yaml` is NOT it — a root is not a day dir — but
/// `<mp>/<x>/manifest.yaml` / `<mp>/<x>/<y>/manifest.yaml` are). Bounded
/// read_dir — no deep walk; the full [`scan_backups`] only runs on a hit.
pub(crate) fn looks_like_backup_root(mp: &Path) -> bool {
    if mp.join("backups").is_dir() {
        return true;
    }
    let Ok(l1) = std::fs::read_dir(mp) else {
        return false;
    };
    for e in l1.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        if p.join("manifest.yaml").is_file() {
            return true; // <mp>/<host>/manifest.yaml
        }
        let Ok(l2) = std::fs::read_dir(&p) else {
            continue;
        };
        for e2 in l2.flatten() {
            if e2.path().join("manifest.yaml").is_file() {
                return true; // <mp>/<date>/<host>/manifest.yaml
            }
        }
    }
    false
}

/// One discovered backup root + its day dirs (newest first —
/// `scan_backups` sorts).
#[derive(Debug, Clone)]
pub(crate) struct DiscoveredRoot {
    pub(crate) root: PathBuf,
    pub(crate) days: Vec<FoundDay>,
    /// keel auto-mounted this root read-only for the discovery (the
    /// caller holds the guard — the mount dies with it).
    pub(crate) auto_mounted: bool,
}

/// Probe + scan every candidate; keep roots with ≥1 day dir, newest-day
/// root first. Unreadable candidates (permission, vanished mount) are
/// skipped silently — one bad subtree must not kill the discovery (same
/// posture as the scan walk itself).
pub(crate) fn discover_in(candidates: &[PathBuf]) -> Vec<DiscoveredRoot> {
    let mut out: Vec<DiscoveredRoot> = Vec::new();
    for mp in candidates {
        if !looks_like_backup_root(mp) {
            continue;
        }
        let Ok(days) = scan_backups(mp) else {
            continue;
        };
        if days.is_empty() {
            continue;
        }
        out.push(DiscoveredRoot {
            root: mp.clone(),
            days,
            auto_mounted: false,
        });
    }
    out.sort_by(|a, b| {
        let ka = a.days.first().and_then(|d| d.completed_utc.as_deref()).unwrap_or("");
        let kb = b.days.first().and_then(|d| d.completed_utc.as_deref()).unwrap_or("");
        kb.cmp(ka).then_with(|| a.root.cmp(&b.root))
    });
    out
}

// ---- the auto-mount phase (root only) ----------------------------------------

/// One unmounted filesystem device that could be auto-mounted for the
/// discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MountCandidate {
    /// /dev/<name>
    pub dev: PathBuf,
    /// lsblk NAME ("sda1", "nvme0n1p2", …) — also the mount-point suffix.
    pub name: String,
    /// lsblk FSTYPE ("ext4", "btrfs", …) — informational (mount detects
    /// the fs itself); kept for the report line.
    pub fstype: String,
    /// lsblk LABEL (bug 3b1e608-2: the offline source picker shows it —
    /// "which partition is my installed system" is a LABEL question).
    pub label: String,
    /// lsblk SIZE in bytes (`lsblk -b`; 0 when the column is absent).
    pub size_bytes: u64,
}

/// Filesystem types that must NOT be auto-mounted: encrypted (no
/// passphrase input here), LVM/RAID members (not filesystems), swap (no
/// dirs to scan), and anything empty.
pub(crate) const SKIP_FSTYPES: &[&str] = &[
    "", "crypto_LUKS", "Lvm2_member", "linux_raid_member", "swap", "BitLocker",
    "vfat_bios_boot",
];

/// Pure: parse `lsblk -P -o NAME,PATH,FSTYPE,LABEL,MOUNTPOINT,TYPE`
/// output → partitions (TYPE="part") with a real filesystem and NO mount
/// point. Whole disks/loops/roms are out via TYPE; crypto/LVM/swap/RAID
/// via FSTYPE. Malformed lines skipped.
pub(crate) fn parse_unmounted_fs(out: &str) -> Vec<MountCandidate> {
    let mut v: Vec<MountCandidate> = Vec::new();
    for line in out.lines() {
        let pairs = parse_pairs(line);
        let get = |k: &str| {
            pairs
                .iter()
                .find(|(kk, _)| kk == k)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        if get("TYPE") != "part" {
            continue;
        }
        let fstype = get("FSTYPE");
        if SKIP_FSTYPES.contains(&fstype.as_str()) {
            continue;
        }
        if !get("MOUNTPOINT").is_empty() {
            continue; // already mounted — the mounts scan covers it
        }
        let name = get("NAME");
        let path = get("PATH");
        if name.is_empty() || path.is_empty() {
            continue;
        }
        let label = get("LABEL");
        let size_bytes = get("SIZE").parse().unwrap_or(0);
        v.push(MountCandidate {
            dev: PathBuf::from(path),
            name,
            fstype,
            label,
            size_bytes,
        });
    }
    v
}

/// One `KEY="***"` pair per entry — the lsblk `-P` format (same shape as
/// the disk picker's parser in tui::restoretab::disks; kept local so the
/// restore layer stays independent of the TUI module tree).
pub(crate) fn parse_pairs(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(pos) = rest.find('=') {
        let key = rest[..pos].trim();
        let after = &rest[pos + 1..];
        let Some(after) = after.strip_prefix('"') else {
            break;
        };
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
            break;
        }
        let Some(end) = after.find('"') else {
            break;
        };
        out.push((key.to_string(), after[..end].to_string()));
        rest = &after[end + 1..];
    }
    out
}

/// The mount point for an auto-mounted candidate: `/mnt/keel-disc-<name>`
/// — inside the sweep's `/mnt/keel-*` territory (uncatchable leaks get
/// swept at the next restore run).
pub(crate) fn discover_mountpoint(name: &str) -> PathBuf {
    Path::new("/mnt").join(format!("keel-disc-{name}"))
}

/// Mount one candidate READ-ONLY. Returns the guard on success (the
/// caller holds it — Q③). Failures return the error string (a doomed
/// auto-mount must never kill the discovery — the caller collects notes).
fn auto_mount_one(c: &MountCandidate) -> std::result::Result<MountGuard, String> {
    let mp = discover_mountpoint(&c.name);
    if mp.exists() {
        // Leftover from a dead run (the sweep will clear it next restore)
        // or already mounted — either way: do not fight it.
        return Err(format!(
            "{} already exists (leftover mount point?) — skipped",
            mp.display()
        ));
    }
    std::fs::create_dir(&mp).map_err(|e| format!("creating {}: {e}", mp.display()))?;
    let out = std::process::Command::new("mount")
        .arg("-o")
        .arg("ro")
        .arg(&c.dev)
        .arg(&mp)
        .output()
        .map_err(|e| format!("spawning mount: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_dir(&mp);
        return Err(format!(
            "mounting {} ro: {}",
            c.dev.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // Track + guard: Drop tears it down on ANY unwinding exit.
    Ok(MountGuard::new(mp, true))
}

/// Full discovery: mounted candidates + (as root) auto-mounted unmounted
/// filesystem devices. Returns the discovered roots, the auto-mount
/// guards (the caller must hold them for as long as the day dirs stay
/// readable — drop = unmount; Q③), and human-readable notes about the
/// auto-mount phase. Non-root: the auto-mount phase is skipped with a
/// note (mounted roots still work).
pub(crate) fn discover(
) -> Result<(Vec<DiscoveredRoot>, Vec<MountGuard>, Vec<String>)> {
    let mounts = std::fs::read_to_string("/proc/self/mounts")
        .context("reading /proc/self/mounts")?;
    let mut candidates = mount_candidates(&mounts);
    let mut guards: Vec<MountGuard> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    if crate::mounts::is_root() {
        let out = std::process::Command::new("lsblk")
            .args(["-b", "-P", "-o", "NAME,PATH,FSTYPE,LABEL,SIZE,MOUNTPOINT,TYPE"])
            .output()
            .context("running lsblk (auto-mount phase)")?;
        let cands = parse_unmounted_fs(&String::from_utf8_lossy(&out.stdout));
        for c in &cands {
            match auto_mount_one(c) {
                Ok(guard) => {
                    let mp = discover_mountpoint(&c.name);
                    candidates.push(mp.clone());
                    guards.push(guard);
                    notes.push(format!(
                        "auto-mounted {} ({}) read-only at {}",
                        c.dev.display(),
                        c.fstype,
                        mp.display()
                    ));
                }
                Err(e) => notes.push(format!("{}: {e}", c.dev.display())),
            }
        }
    } else {
        notes.push(
            "not root — unmounted devices are NOT auto-mounted (mount the backup drive, or re-run as root)".into(),
        );
    }

    let mut roots = discover_in(&candidates);
    // Mark the auto-mounted ones for the report/picker.
    let auto_pts: Vec<PathBuf> = guards
        .iter()
        .map(|g| g.mountpoint().to_path_buf())
        .collect();
    for r in roots.iter_mut() {
        if auto_pts.contains(&r.root) {
            r.auto_mounted = true;
        }
    }
    Ok((roots, guards, notes))
}

// ---- the TUI's held-guards registry ------------------------------------------

#[cfg(feature = "tui")]
use std::sync::Mutex;

#[cfg(feature = "tui")]
static HELD_GUARDS: Mutex<Vec<MountGuard>> = Mutex::new(Vec::new());

/// Hold discovery guards for the process lifetime (the TUI's normal-quit
/// path calls [`teardown_held`]; signal/SIGKILL leaks fall to the next
/// run's startup sweep — same posture as every other keel mount).
#[cfg(feature = "tui")]
pub(crate) fn hold_guards(guards: Vec<MountGuard>) {
    if let Ok(mut v) = HELD_GUARDS.lock() {
        v.extend(guards);
    }
}

/// Release the held guards whose mountpoint matches (each drop tears its
/// mount down — umount + untrack). Returns how many were released. Used
/// when the user re-picks a DIFFERENT offline source (eb158ad#B3): the
/// old mount must go before the new one is held. A busy mount fails its
/// umount silently (same posture as [`teardown_held`]); the next restore
/// run's `/mnt/keel-*` sweep retries what it could not tear down.
#[cfg(feature = "tui")]
pub(crate) fn release_held(mountpoint: &std::path::Path) -> usize {
    let mut released = 0;
    if let Ok(mut v) = HELD_GUARDS.lock() {
        let (keep, rel): (Vec<MountGuard>, Vec<MountGuard>) = v
            .drain(..)
            .partition(|g| g.mountpoint() != mountpoint);
        v.extend(keep);
        released = rel.len();
        drop(rel); // each MountGuard::drop tears its mount down
    }
    released
}

/// Tear down every held discovery guard (drain + drop → umount + untrack).
/// Safe to call repeatedly / with nothing held.
#[cfg(feature = "tui")]
pub(crate) fn teardown_held() {
    if let Ok(mut v) = HELD_GUARDS.lock() {
        let held = std::mem::take(&mut *v);
        drop(held); // each MountGuard::drop tears its mount down
    }
}

/// Number of held guards (tests/reporting).
#[allow(dead_code)]
#[cfg(feature = "tui")]
pub(crate) fn held_count() -> usize {
    HELD_GUARDS.lock().map(|v| v.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("keel-disc-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn day(root: &Path, rel: &str, host: &str, completed: &str) {
        let d = root.join(rel);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("manifest.yaml"),
            format!(
                "host: {host}\ncompleted_utc: {completed}\ncomplete: true\nentries:\n- name: root\n  source: /\n  category: os\n  kind: tree\n  methods: []\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn mount_candidates_filters_pseudo_and_dedups() {
        let m = "\
proc /proc proc nosuid 0 0
sysfs /sys sysfs rw 0 0
tmpfs /dev tmpfs rw 0 0
/dev/nvme0n1p2 / btrfs rw 0 0
/dev/sda1 /mnt/backup ext4 rw 0 0
/dev/sda1 /mnt/backup ext4 rw 0 0
overlay /var/lib/docker/overlay2/x/merged overlay rw 0 0
/dev/loop0 /mnt/keel-disc-foo squashfs ro 0 0
/dev/sdb1 /run/media/kyo/Backups4T ext4 rw 0 0
malformed
";
        let c = mount_candidates(m);
        assert_eq!(
            c,
            vec![
                PathBuf::from("/"),
                PathBuf::from("/mnt/backup"),
                PathBuf::from("/var/lib/docker/overlay2/x/merged"),
                PathBuf::from("/run/media/kyo/Backups4T"),
            ],
            "pseudo fs skipped, dedup keeps first, keel-* skipped, malformed skipped"
        );
    }

    #[test]
    fn probe_backups_dir_and_depth2_days() {
        let r = synth("probe");
        // plain dir → no
        assert!(!looks_like_backup_root(&r));
        // <mp>/backups → yes (even empty — the scan decides)
        std::fs::create_dir(r.join("backups")).unwrap();
        assert!(looks_like_backup_root(&r));
        let _ = std::fs::remove_dir_all(&r);

        let r = synth("probe2");
        // <mp>/<date>/<host>/manifest.yaml → yes (depth 2 under the root)
        day(&r, "2026-12-18/box", "box", "2026-12-18T00:00:00Z");
        assert!(looks_like_backup_root(&r), "depth-2 day dir hits the probe");
        let _ = std::fs::remove_dir_all(&r);

        let r = synth("probe3");
        // a file named "backups" is NOT a dir → no
        std::fs::write(r.join("backups"), b"x").unwrap();
        assert!(!looks_like_backup_root(&r));
        let _ = std::fs::remove_dir_all(&r);
    }

    #[test]
    fn discover_in_finds_roots_and_sorts() {
        let a = synth("discA");
        let b = synth("discB");
        let empty = synth("discEmpty");
        day(&a, "backups/2026-12-17/box", "box", "2026-12-17T10:00:00Z");
        day(&b, "backups/2026-12-18/box", "box", "2026-12-18T10:00:00Z");
        std::fs::create_dir(empty.join("backups")).unwrap(); // probe hit, no days

        let cands = vec![a.clone(), b.clone(), empty.clone(), synth("discNope")];
        let roots = discover_in(&cands);
        assert_eq!(roots.len(), 2, "empty root (no days) dropped, missing root skipped");
        assert_eq!(roots[0].root, b, "newest-day root first");
        assert_eq!(roots[0].days.len(), 1);
        assert_eq!(roots[1].root, a);
        assert!(!roots[0].auto_mounted);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn parse_unmounted_fs_picks_real_parts() {
        let out = r#"NAME="sda" PATH="/dev/sda" FSTYPE="" LABEL="" SIZE="0" MOUNTPOINT="" TYPE="disk"
NAME="sda1" PATH="/dev/sda1" FSTYPE="vfat" LABEL="BOOT" SIZE="536870912" MOUNTPOINT="" TYPE="part"
NAME="sda2" PATH="/dev/sda2" FSTYPE="ext4" LABEL="Borg4T" SIZE="2000400000000" MOUNTPOINT="" TYPE="part"
NAME="sda3" PATH="/dev/sda3" FSTYPE="crypto_LUKS" LABEL="" SIZE="1000000000" MOUNTPOINT="" TYPE="part"
NAME="sdb1" PATH="/dev/sdb1" FSTYPE="ext4" LABEL="mounted" SIZE="1000000000" MOUNTPOINT="/mnt/x" TYPE="part"
NAME="sdc1" PATH="/dev/sdc1" FSTYPE="swap" LABEL="" SIZE="1000000000" MOUNTPOINT="" TYPE="part"
NAME="nvme0n1" PATH="/dev/nvme0n1" FSTYPE="" LABEL="" SIZE="0" MOUNTPOINT="" TYPE="disk"
NAME="loop0" PATH="/dev/loop0" FSTYPE="squashfs" LABEL="" SIZE="1000000000" MOUNTPOINT="/snap/x" TYPE="loop"
NAME="zram0" PATH="/dev/zram0" FSTYPE="swap" LABEL="" SIZE="1000000000" MOUNTPOINT="" TYPE="disk"
"#;
        let c = parse_unmounted_fs(out);
        assert_eq!(
            c,
            vec![
                MountCandidate { dev: "/dev/sda1".into(), name: "sda1".into(), fstype: "vfat".into(), label: "BOOT".into(), size_bytes: 536870912 },
                MountCandidate { dev: "/dev/sda2".into(), name: "sda2".into(), fstype: "ext4".into(), label: "Borg4T".into(), size_bytes: 2000400000000 },
            ],
            "only unmounted real-fs partitions; crypto/swap/mounted/loop/disk out"
        );
    }

    #[test]
    fn discover_mountpoint_is_sweep_territory() {
        let mp = discover_mountpoint("sda2");
        assert_eq!(mp, Path::new("/mnt/keel-disc-sda2"));
        // STRING prefix (Path::starts_with is component-wise — the trap
        // mounts.rs documents for the sweep).
        assert!(
            mp.to_string_lossy().starts_with("/mnt/keel-"),
            "inside the sweep territory"
        );
    }

    #[test]
    #[cfg(feature = "tui")]
    fn held_guards_registry_roundtrips() {
        // No real mounts here — a guard on a never-mounted point tears
        // down harmlessly (umount fails, dir removal is best-effort).
        assert_eq!(held_count(), 0);
        let g = MountGuard::new(PathBuf::from("/mnt/keel-disc-test-nonexistent"), false);
        hold_guards(vec![g]);
        assert_eq!(held_count(), 1);
        teardown_held();
        assert_eq!(held_count(), 0);
    }
}
