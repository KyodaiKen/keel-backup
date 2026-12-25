//! Destination mounting: the mount verification cluster —
//! path candidates, the root-filesystem guard (#12, Kyo field test
//! 2026-12-15), mounted-filesystem discovery (B2), writability probes
//! (UX1), findmnt parsing, nested btrfs send targets, and
//! [`mount_destination`] (adopt-or-mount, Kyo UX1 df2315e). Split out of
//! the monolithic plan/support.rs (refactor phase 1, 2026-12-25).

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::profile::{Destination, DestinationCandidate};

use crate::plan::types::{emit, EventArc, RunEvent};

/// Decide a `kind: path` destination candidate. Since #12 (Kyo field test
/// 2026-12-15) a path candidate must be an EXISTING, REAL mount point: keel
/// no longer creates it, and a plain directory is refused — the field failure
/// had a bare dir on the root fs masquerading as a destination. `Ok(())` =
/// usable; `Err(msg)` = caller falls through to the next candidate.
fn path_candidate(path: &Path, ev: &EventArc) -> Result<(), String> {
    if !path.is_dir() {
        return Err(format!(
            "path {} does not exist — keel no longer creates path candidates; mount the device at it first",
            path.display()
        ));
    }
    if !is_mount_point(path) {
        return Err(format!(
            "path {} is not a mount point — refusing to write backups onto the filesystem below it. {}",
            path.display(),
            mounted_fs_hint()
        ));
    }
    emit(ev, &RunEvent::Destination(format!("using mounted path {}", path.display())));
    Ok(())
}

/// #12: is `p` a real mount point? `mountpoint(1)` (util-linux — a hard
/// dependency next to mount/findmnt). Missing binary or lookup failure →
/// false (refuse, never guess).
fn is_mount_point(p: &Path) -> bool {
    std::process::Command::new("mountpoint")
        .arg("-q")
        .arg(p)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// #12 root-filesystem guard verdict for a destination used as-is.
enum RootFsVerdict {
    Ok,
    SameAsRoot,
    Unknown,
}

fn root_fs_verdict(mp: &Path) -> RootFsVerdict {
    let mp_dev = crate::detect::device_of(&mp.to_string_lossy());
    let root_dev = crate::detect::device_of("/");
    match (mp_dev, root_dev) {
        (Some(a), Some(b)) if a == b => RootFsVerdict::SameAsRoot,
        (Some(_), Some(_)) => RootFsVerdict::Ok,
        _ => RootFsVerdict::Unknown,
    }
}

/// B2 (Kyo 2026-12-23 live-USB test): real filesystems mounted right
/// now — the desktop mounts the backup SSD under /run/media/<user>/<label>,
/// and a novice who set the destination to a plain path (or the root
/// guard tripped) needs to SEE those mounts instead of guessing UUIDs.
/// Pseudo filesystems, the root device's own mounts, and keel's offline
/// /source mounts stay out; (target, fstype) pairs, findmnt order.
pub(crate) fn mounted_fs_candidates() -> Vec<(String, String)> {
    const PSEUDO: &[&str] = &[
        "tmpfs", "devtmpfs", "proc", "sysfs", "devpts", "cgroup", "cgroup2",
        "pstore", "tracefs", "debugfs", "securityfs", "ramfs", "squashfs",
        "overlay", "autofs", "mqueue", "hugetlbfs", "binfmt_misc", "fusectl",
        "configfs", "efivarfs", "bpf", "nsfs", "rpc_pipefs", "sunrpc",
    ];
    let out = match std::process::Command::new("findmnt")
        .args(["-rn", "-o", "TARGET,FSTYPE"])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let root_dev = crate::detect::device_of("/");
    let mut v = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(t), Some(fs)) = (it.next(), it.next()) else { continue };
        if t == "/" || PSEUDO.contains(&fs) {
            continue;
        }
        // keel's own territory: offline sources + destination mount points.
        if t.starts_with("/mnt/keel-") {
            continue;
        }
        // The live media's own mounts (initramfs trees, ISO images).
        if t.starts_with("/run/initramfs") || t.starts_with("/run/archiso") {
            continue;
        }
        // Same device as the root → the root filesystem's own family
        // (btrfs subvolume mounts of the root disk count, same as #12).
        if let Some(rd) = &root_dev {
            if crate::detect::device_of(t).as_deref() == Some(rd.as_str()) {
                continue;
            }
        }
        v.push((t.to_string(), fs.to_string()));
    }
    v
}

/// B2: the mounted-filesystems hint appended to a destination refusal —
/// names what the user could have meant instead of typing a UUID.
fn mounted_fs_hint() -> String {
    let cands = mounted_fs_candidates();
    if cands.is_empty() {
        return "No other mounted filesystem found — mount the backup device at the mount point first, or add `candidates:` (UUID/LABEL/device) so keel can mount it.".to_string();
    }
    let list: Vec<String> = cands.iter().map(|(t, fs)| format!("{t} ({fs})")).collect();
    format!(
        "Mounted filesystems found: {} — set the destination mount_point to one of them, or open the destination picker and Stamp the disk (keel adopts an existing mount).",
        list.join(", ")
    )
}

/// #12: refuse a destination that lives on the root filesystem — the
/// bedroom-pc field failure (~50 GB under /mnt/backup/backups on the root
/// disk, SSD unmounted). Unknown (findmnt unavailable/unresolvable) → warn
/// and proceed (Kyo 2026-12-15: fail-open on lookup failure). Note: btrfs
/// subvolumes share a device number, so a "backup" to a subvolume of the
/// root disk is caught too — same physical disk.
fn ensure_not_root_fs(mp: &Path, ev: &EventArc) -> Result<()> {
    match root_fs_verdict(mp) {
        RootFsVerdict::SameAsRoot => bail!(
            "destination {} is on the ROOT filesystem — keel will not write \
             backups onto the disk it is protecting. {}",
            mp.display(),
            mounted_fs_hint()
        ),
        RootFsVerdict::Unknown => emit(
            ev,
            &RunEvent::Destination(format!(
                "warning: cannot verify which filesystem {} lives on (findmnt unavailable?) — proceeding",
                mp.display()
            )),
        ),
        RootFsVerdict::Ok => {}
    }
    Ok(())
}

/// Where (if anywhere) is this mount spec (device path, UUID=…, LABEL=…)
/// currently mounted? `None` = could not check (findfs/findmnt missing or
/// failed — caller warns and proceeds); `Some(list)` = all mount targets of
/// the device (empty list = not mounted).
fn mounted_targets(spec: &str) -> Option<Vec<String>> {
    // Resolve UUID=/LABEL=/device to a canonical device node first —
    // `findmnt --source` matches the device, not the spec string.
    let dev = std::process::Command::new("findfs").arg(spec).output().ok()?;
    if !dev.status.success() {
        return None;
    }
    let dev = String::from_utf8_lossy(&dev.stdout).trim().to_string();
    if dev.is_empty() {
        return None;
    }
    let out = std::process::Command::new("findmnt")
        .args(["-n", "-o", "TARGET", "--source", &dev])
        .output()
        .ok()?;
    // findmnt may exit nonzero when nothing matches; stdout is the source
    // of truth either way (empty stdout = not mounted).
    Some(parse_findmnt_targets(&String::from_utf8_lossy(&out.stdout)))
}

/// UX1: can keel write into `p`? A probe file (created + removed) is the
/// only honest answer — statvfs RO flags miss ACL/ownership refusals.
fn is_writable_dir(p: &Path) -> bool {
    let probe = p.join(format!(".keel-adopt-probe-{}", std::process::id()));
    match std::fs::write(&probe, b"keel") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Pure parser for `findmnt -n -o TARGET` output.
fn parse_findmnt_targets(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Nested send targets for a btrfs Tree source: discovery + same-filesystem
/// filter + selection/ancestors/order. Shared by the preflight total estimate
/// and the send loop (computed once, before any stream starts).
pub(crate) fn nested_send_targets(
    source: &str,
    subvolumes: &crate::profile::SubvolumeSelection,
    per: &[crate::profile::SubvolumeOverride],
    default_zstd: u8,
    category: &str,
    source_name: &str,
    covered_by: &[String],
) -> Vec<crate::subvol::SendTargetResolved> {
    if source.is_empty() {
        return Vec::new();
    }
    // Only subvolumes on the SAME filesystem as the source: engine::snapshot
    // anchors snapshots at the source's filesystem, and separate disks (e.g.
    // the destination) must not be swept into this source. btrfs gives each
    // subvolume a distinct st_dev, so the filesystem is compared via findmnt's
    // device.
    let src_dev = crate::detect::device_of(source);
    let discovered: Vec<String> = crate::detect::find_nested_subvolumes(&[source])
        .into_iter()
        // #12 dedup: subvolumes another source in this profile already backs
        // up as its own tree source are not sent again from here (bedroom-PC:
        // /mnt/hdd standalone + nested under / would duplicate ~33 GB).
        .filter(|subvol| !covered_by.iter().any(|o| crate::subvol::covered_by_source(subvol, o)))
        .filter(|subvol| {
            match (src_dev.as_deref(), crate::detect::device_of(subvol).as_deref()) {
                (Some(a), Some(b)) => a == b,
                _ => true, // unresolvable → best effort, keep
            }
        })
        .collect();
    crate::subvol::send_targets_for(
        source,
        &discovered,
        subvolumes,
        per,
        default_zstd,
        category,
        source_name,
    )
}

/// Mount the first candidate that works. Returns `Some(())` when keel
/// mounted something (and must unmount it later), `None` when the
/// destination is used as-is (already-mounted device, usable path
/// candidate, or no candidates at all).
///
/// #12 guards (Kyo field test 2026-12-15): the write target is ALWAYS
/// `mount_point` (day_dir is built from it), so every as-is path verifies
/// it is not on the root filesystem; and after a successful mount,
/// `mountpoint -q` must agree.
///
/// UX1 (Kyo df2315e): a candidate already mounted at a DIFFERENT target is
/// no longer refused outright — it is ADOPTED when that mount is writable
/// and verifiably not on the root filesystem (`dest.mount_point` is
/// rewritten, callers must read it AFTER this call); otherwise it is
/// unmounted so the configured mount point can be used. An unmount that
/// fails still bails with guidance.
pub(crate) fn mount_destination(dest: &mut Destination, ev: &EventArc) -> Result<Option<()>> {
    let mp = dest.mount_point.clone();
    if dest.candidates.is_empty() {
        // No candidates: the mount point is used as-is — it must carry a
        // real filesystem of its own (guard BEFORE creating anything, so a
        // refusal leaves no litter behind).
        ensure_not_root_fs(&mp, ev)?;
    }
    // `mkdir -p` semantics first: mount(8) refuses a target directory that
    // does not exist, so a fresh system with an absent mount point used to
    // die with "could not mount any destination candidate" and no hint
    // (Kyo, 2026-12-13 — /mnt/backup had to be created by hand). The
    // Destination doc promises "created if missing" — make it true for
    // every candidate kind, and for the no-candidates case too (the mount
    // point is then used as-is).
    std::fs::create_dir_all(&mp)
        .with_context(|| format!("creating mount point {}", mp.display()))?;
    if dest.candidates.is_empty() {
        return Ok(None);
    }
    let mut last_err = String::from("no candidates");
    for c in &dest.candidates {
        let spec_desc: Option<(String, String)> = match c {
            DestinationCandidate::Path { path } => {
                match path_candidate(path, ev) {
                    // Usable: nothing was mounted, nothing to unmount later.
                    // The WRITE TARGET (mount_point) still must not live on
                    // the root filesystem — the path candidate and the
                    // mount point are not required to be the same dir.
                    Ok(()) => {
                        ensure_not_root_fs(&mp, ev)?;
                        return Ok(None);
                    }
                    // Not usable: fall through to the next candidate.
                    Err(msg) => {
                        last_err = msg;
                        None
                    }
                }
            }
            DestinationCandidate::Uuid { uuid } => Some((format!("UUID={uuid}"), format!("uuid {uuid}"))),
            DestinationCandidate::Label { label } => Some((format!("LABEL={label}"), format!("label {label}"))),
            DestinationCandidate::Device { device } => {
                Some((device.to_string_lossy().to_string(), format!("device {}", device.display())))
            }
        };
        let Some((spec, desc)) = spec_desc else { continue };
        // #12: refuse a candidate whose device is already mounted at a
        // different target — configuration conflict, Kyo's call: refuse and
        // ask to unmount (never silently write through a second mount).
        match mounted_targets(&spec) {
            None => emit(
                ev,
                &RunEvent::Destination(format!(
                    "warning: cannot verify where {desc} is mounted (findfs/findmnt unavailable?) — proceeding"
                )),
            ),
            Some(targets) => {
                let mp_key = mp.to_string_lossy().trim_end_matches('/').to_string();
                if targets.iter().any(|t| t.trim_end_matches('/') == mp_key) {
                    // Already mounted at the configured point: use it as-is
                    // (keel did not mount it → nothing to unmount later).
                    emit(
                        ev,
                        &RunEvent::Destination(format!("{desc} already mounted at {}", mp.display())),
                    );
                    return Ok(None);
                }
                if let Some(t) = targets.first() {
                    let tpath = Path::new(t);
                    // UX1: adopt the existing mount when it is writable and
                    // verifiably NOT the root filesystem — the write target
                    // becomes `t`. NOTE: callers that already built a Plan
                    // (day_dir frozen at build time) MUST recompute it from
                    // the rewritten mount_point — `plan::run` does exactly
                    // that via `day_dir_for` (2026-12-22 offline field test:
                    // without the recompute the payloads went to the stale
                    // /mnt/backup on the live overlay and vanished on reboot).
                    if is_writable_dir(tpath)
                        && matches!(root_fs_verdict(tpath), RootFsVerdict::Ok)
                    {
                        emit(
                            ev,
                            &RunEvent::Destination(format!(
                                "{desc} already mounted at {t} — adopting that mount point (writable, not the root filesystem)"
                            )),
                        );
                        dest.mount_point = tpath.to_path_buf();
                        return Ok(None);
                    }
                    // Not adoptable (unwritable, root fs, or unverifiable):
                    // free the configured mount point by unmounting it.
                    emit(
                        ev,
                        &RunEvent::Destination(format!(
                            "{desc} is mounted at {t} — unmounting it to use the configured mount point {}",
                            mp.display()
                        )),
                    );
                    match std::process::Command::new("umount").arg(t).output() {
                        Ok(o) if o.status.success() => {} // fall through to the mount below
                        Ok(o) => bail!(
                            "destination candidate {desc} is already mounted at {t}, that \
                             mount cannot be adopted (not writable / root filesystem / \
                             unverifiable) and the unmount failed ({}) — unmount {t} \
                             manually and re-run",
                            String::from_utf8_lossy(&o.stderr).trim()
                        ),
                        Err(e) => bail!(
                            "destination candidate {desc} is already mounted at {t} and the \
                             unmount could not be started ({e}) — unmount {t} manually and re-run"
                        ),
                    }
                }
            }
        }
        match std::process::Command::new("mount").arg(&spec).arg(&mp).output() {
            Ok(o) if o.status.success() => {
                // #12 safety net: mount(8) said yes — verify it really is a
                // mount point before trusting it with the backup.
                if !is_mount_point(&mp) {
                    bail!(
                        "mount of {desc} at {} reported success but {} is not a mount point — \
                         refusing to write there",
                        mp.display(),
                        mp.display()
                    );
                }
                emit(ev, &RunEvent::Destination(format!("mounted {desc} -> {}", mp.display())));
                return Ok(Some(()));
            }
            Ok(o) => last_err = format!("{desc}: {}", String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => last_err = format!("{desc}: {e}"),
        }
    }
    bail!("could not mount any destination candidate — last error: {last_err}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn mount_destination_creates_missing_mount_point() {
        // Kyo, 2026-12-13: /mnt/backup did not exist; mount(8) refuses a
        // missing target dir, so every UUID candidate failed with a
        // confusing "could not mount any destination candidate". The mount
        // point must be created (mkdir -p) BEFORE the first mount attempt.
        let ev: EventArc = Arc::new(Mutex::new(|_: &RunEvent| {}));
        let base = std::env::temp_dir().join(format!("keel-mpd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mp = base.join("mnt").join("backup"); // two levels missing
        let dest = Destination {
            candidates: vec![DestinationCandidate::Uuid {
                uuid: "00000000-0000-0000-0000-0000deadbeef".into(),
            }],
            mount_point: mp.clone(),
            backups_dir: "backups".into(),
            min_free: None,
        };
        let mut dest = dest;
        let r = mount_destination(&mut dest, &ev);
        assert!(mp.is_dir(), "mount point must exist before mounting");
        // The bogus UUID cannot mount in the test environment — that is
        // fine; what matters is the directory was created first.
        assert!(r.is_err(), "a bogus UUID must still fail to mount");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn path_candidate_requires_existing_mount_point() {
        // #12 (Kyo 2026-12-15): tightened — a `kind: path` candidate must be
        // an existing REAL mount point. keel no longer creates it (the field
        // failure: a bare dir on the root fs masqueraded as a destination).
        let ev: EventArc = Arc::new(Mutex::new(|_: &RunEvent| {}));
        let base = std::env::temp_dir().join(format!("keel-pathcand-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // missing → refused, and NOT created
        let missing = base.join("keel-test");
        assert!(path_candidate(&missing, &ev).is_err());
        assert!(!missing.exists(), "keel must not create path candidates");
        // existing plain dir (not a mount point in the test env) → refused
        std::fs::create_dir_all(&missing).unwrap();
        let e = path_candidate(&missing, &ev).unwrap_err();
        assert!(e.contains("not a mount point") || e.contains("does not exist"), "{e}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// UX1 (Kyo df2315e): the adoption gate's writability probe — an
    /// existing directory is writable (probe created + removed, nothing
    /// left behind); a missing path is not.
    #[test]
    fn adopt_probe_checks_writability_without_litter() {
        let base = std::env::temp_dir().join(format!("keel-adopt-test-{}", std::process::id()));
        assert!(!is_writable_dir(&base), "missing dir is not writable");
        std::fs::create_dir_all(&base).unwrap();
        assert!(is_writable_dir(&base), "existing dir is writable");
        let leftovers: Vec<_> = std::fs::read_dir(&base)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(leftovers.is_empty(), "probe must clean up after itself");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn parse_findmnt_targets_trims_and_filters() {
        assert_eq!(
            parse_findmnt_targets("/mnt/ssd\n/other/\n\n"),
            vec!["/mnt/ssd".to_string(), "/other/".to_string()]
        );
        assert!(parse_findmnt_targets("").is_empty());
    }

}
