//! Run support: destination mounting, restore-script generation, artifact
//! sealing (chmod 600), retention pruning.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::detect::hostname;
use crate::profile::{Destination, DestinationCandidate, Profile};

use super::types::{emit, EventArc, Method, MethodKind, Plan, RunEvent};

/// Generate RESTORE.sh for a finished day dir. Part of the backup session:
/// a dead machine cannot run `keel restore`, so the offline script is made
/// while the source still works. #15 (2026-12-13): the gate was relaxed — a
/// partial run (some source without a successful method) still gets its
/// RESTORE.sh, but with a loud PARTIAL banner at the top; refusing to write
/// it stranded the user with a dead machine and no offline path at all.
/// Ok(true) = written, Ok(false) = skipped (legitimately: a profile without
/// a bare-metal gpt source — e.g. borg-only offsite, where there is nothing
/// to restore offline), Err = generation/write failed (run marked failed).
pub(crate) fn write_restore_script(day: &Path, complete: bool, has_gpt: bool, failed: &[String], ev: &EventArc) -> Result<bool, String> {
    if !has_gpt {
        emit(
            ev,
            &RunEvent::Note("no bare-metal (gpt) source in this profile — no RESTORE.sh (nothing to restore offline)".into()),
        );
        return Ok(false);
    }
    let mut script = crate::restore::generate(day).map_err(|e| format!("{e:#}"))?;
    if !complete {
        script = with_partial_banner(&script, failed);
        emit(
            ev,
            &RunEvent::Note(
                "⚠⚠⚠  PARTIAL RUN — RESTORE.sh generated WITH a PARTIAL banner: one or more \
                 sources have no successful method (see manifest.yaml). The script still works, \
                 but restoring from this day may leave the system missing data.".into(),
            ),
        );
    }
    let rs = day.join("RESTORE.sh");
    let lines = script.lines().count();
    std::fs::write(&rs, &script).map_err(|e| e.to_string())?;
    // sealed like every other artifact: 0600 + ownership restored to the
    // invoking user (a root:root script is useless to the person holding
    // the USB stick)
    let owner = sudo_owner();
    sh(&["chmod".into(), "600".into(), rs.to_string_lossy().into_owned()])
        .map(|_| ())
        .map_err(|e| e)?;
    if let Some((u, g)) = owner {
        sh(&["chown".into(), format!("{u}:{g}"), rs.to_string_lossy().into_owned()])
            .map(|_| ())
            .map_err(|e| e)?;
    }
    emit(
        ev,
        &RunEvent::Note(format!(
            "RESTORE.sh generated ({lines} lines) — the offline restore for this day (sealed 600{})",
            if owner.is_some() { " + owner restored" } else { "" }
        )),
    );
    Ok(true)
}

/// #15: prepend the PARTIAL banner right after the shebang, so anyone who
/// opens RESTORE.sh on the live USB sees immediately that this day is
/// incomplete. Pure string work — tested separately from the file IO.
fn with_partial_banner(script: &str, failed: &[String]) -> String {
    let mut banner = String::from(
        "# =====================================================================\n\
#  ***  PARTIAL RUN — THIS DAY'S BACKUP IS INCOMPLETE  ***\n\
#  One or more sources have NO successful method — see manifest.yaml\n\
#  (complete: false, and entries whose methods show ok: false).\n",
    );
    if !failed.is_empty() {
        banner.push_str(&format!("#  Sources with failed methods: {}\n", failed.join(", ")));
    }
    banner.push_str(
        "#  Restoring from this script may leave the system missing data.\n\
# =====================================================================\n",
    );
    match script.split_once('\n') {
        Some((first, rest)) => format!("{first}\n{banner}{rest}"),
        None => format!("{script}\n{banner}"),
    }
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

pub(crate) fn expand_home(p: &Path) -> PathBuf {
    expand_home_with(p, invoking_home().as_deref())
}

/// Home of the user who STARTED keel — not the home of the running process.
/// Under `sudo`, `HOME` is reset to the target user's home (/root), but the
/// `~` in a profile belongs to the invoking user (field-test bug #11:
/// `~/secrets/keel.env` was looked up as `/root/secrets/keel.env` → "not
/// found"). `SUDO_UID` names the invoking user; `getent` resolves their home
/// NSS-style (a raw /etc/passwd parse would miss LDAP/systemd-homed users).
fn invoking_home() -> Option<PathBuf> {
    if let Some(uid) = std::env::var_os("SUDO_UID") {
        let out = std::process::Command::new("getent")
            .arg("passwd")
            .arg(&uid)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let line = std::str::from_utf8(&out.stdout).ok()?.trim_end();
        // passwd field 6 = home directory
        return line
            .split(':')
            .nth(5)
            .filter(|h| !h.is_empty())
            .map(PathBuf::from);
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

/// Decide a `kind: path` destination candidate. An existing directory is
/// used as-is; a missing one is created (keel runs under `sudo`, and a path
/// candidate points at a directory the user already chose — creating it is
/// the friendly reading, not a surprise). `Ok(())` = usable; `Err(msg)` =
/// caller falls through to the next candidate.
fn path_candidate(path: &Path, ev: &EventArc) -> Result<(), String> {
    if path.is_dir() {
        emit(ev, &RunEvent::Destination(format!("using pre-mounted path {}", path.display())));
        return Ok(());
    }
    match std::fs::create_dir_all(path) {
        Ok(()) => {
            emit(ev, &RunEvent::Destination(format!("created path {}", path.display())));
            Ok(())
        }
        Err(e) => Err(format!("path {} not usable: {e}", path.display())),
    }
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
/// mounted something (and must unmount it later), `None` when we used an
/// already-mounted `path` candidate (or no candidates at all).
pub(crate) fn mount_destination(dest: &Destination, ev: &EventArc) -> Result<Option<()>> {
    let mp = dest.mount_point.clone();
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
                    Ok(()) => return Ok(None),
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
        match std::process::Command::new("mount").arg(&spec).arg(&mp).output() {
            Ok(o) if o.status.success() => {
                emit(ev, &RunEvent::Destination(format!("mounted {desc} → {}", mp.display())));
                return Ok(Some(()));
            }
            Ok(o) => last_err = format!("{desc}: {}", String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => last_err = format!("{desc}: {e}"),
        }
    }
    bail!("could not mount any destination candidate — last error: {last_err}")
}

/// The uid/gid that invoked us via `sudo` (if any) — used to hand root-made
/// artifacts back to the owner so they can read, move, or delete them later.
pub(crate) fn sudo_owner() -> Option<(u32, u32)> {
    let u = std::env::var("SUDO_UID").ok().and_then(|v| v.parse().ok())?;
    let g = std::env::var("SUDO_GID").ok().and_then(|v| v.parse().ok())?;
    Some((u, g))
}

/// Lock down finished artifacts before the manifest is written:
///   * `creds` engine output → 0600 (shadow, SSH keys — the crown jewels)
///   * other artifacts       → 0644
///   * when run via sudo     → chown files + parent dirs back to the invoking
///     user (root-owned 0644+ files would otherwise lock the owner out —
///     he can't even `rm` them).
/// Never fatal: sealing problems are reported, not escalated.
pub(crate) fn seal_artifacts(day: &Path, entries: &[crate::manifest::MethodEntry], ev: &EventArc) {
    let owner = sudo_owner();
    if let Some((u, g)) = owner {
        let _ = sh(&["chown".into(), format!("{u}:{g}"), day.to_string_lossy().into_owned()]);
    }
    let mut sealed: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for e in entries {
        if !e.ok {
            continue;
        }
        let Some(rel) = e.stream_rel.as_deref() else { continue };
        let p = day.join(rel);
        if !p.is_file() {
            continue; // e.g. borg archive inside the repo — nothing local to seal
        }
        // Backups are private by default: /etc tars carry private keys
        // (trusted-key.key), rootfs streams carry everything. 0600 for all.
        let mode = 0o600;
        let mut steps: Vec<Vec<String>> = vec![
            vec!["chmod".into(), format!("{mode:o}"), p.to_string_lossy().into_owned()],
        ];
        if let Some((u, g)) = owner {
            let spec = format!("{u}:{g}");
            steps.push(vec!["chown".into(), spec.clone(), p.to_string_lossy().into_owned()]);
            if let Some(parent) = p.parent() {
                steps.push(vec!["chown".into(), spec, parent.to_string_lossy().into_owned()]);
            }
        }
        let mut res = Ok(());
        for args in &steps {
            if let Err(err) = sh(args) {
                res = Err(format!("{}: {err}", args[0]));
                break;
            }
        }
        match res {
            Ok(()) => sealed.push(format!(
                "{rel} → {mode:o}{}",
                if owner.is_some() { " (owner restored)" } else { "" }
            )),
            Err(err) => warnings.push(format!("{rel}: {err} (artifact kept as-is)")),
        }
    }
    // Capture dirs (keel/3 plain-file captures) carry the same secrets as
    // the artifacts — the creds capture holds shadow & friends. `go-rwx`
    // strips group/other bits without loosening stricter owner modes
    // (a 0000 shadow stays 0000; 644 → 600).
    let mut caps: Vec<String> = Vec::new();
    for e in entries {
        if let Some(rel) = e.extra.get("capture_rel").cloned() {
            if !caps.contains(&rel) {
                caps.push(rel);
            }
        }
    }
    for rel in caps {
        let p = day.join(&rel);
        if !p.is_dir() {
            continue;
        }
        let mut steps: Vec<Vec<String>> = vec![
            vec!["chmod".into(), "go-rwx".into(), p.to_string_lossy().into_owned()],
            vec![
                "find".into(),
                p.to_string_lossy().into_owned(),
                "-exec".into(),
                "chmod".into(),
                "go-rwx".into(),
                "{}".into(),
                "+".into(),
            ],
        ];
        if let Some((u, g)) = owner {
            steps.push(vec![
                "chown".into(),
                "-R".into(),
                format!("{u}:{g}"),
                p.to_string_lossy().into_owned(),
            ]);
        }
        let mut res = Ok(());
        for args in &steps {
            if let Err(err) = sh(args) {
                res = Err(format!("{}: {err}", args[0]));
                break;
            }
        }
        match res {
            Ok(()) => sealed.push(format!(
                "{rel}/ (capture dir → 700){}",
                if owner.is_some() { " (owner restored)" } else { "" }
            )),
            Err(err) => warnings.push(format!("{rel}: {err} (capture dir kept as-is)")),
        }
    }
    if !sealed.is_empty() {
        emit(ev, &RunEvent::Note(format!("sealed: {}", sealed.join("; "))));
    }
    for w in warnings {
        emit(ev, &RunEvent::Note(format!("⚠ seal failed: {w}")));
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
    use std::sync::{Arc, Mutex};

    fn entry(engine: &str, rel: &str, ok: bool) -> crate::manifest::MethodEntry {
        crate::manifest::MethodEntry {
            engine: engine.into(),
            ok,
            error: None,
            snapshot: String::new(),
            stream_rel: Some(rel.into()),
            raw_bytes: None,
            size_bytes: None,
            archive: None,
            repo: None,
            extra: Default::default(),
        }
    }

    fn mode_of(p: &Path) -> String {
        let out = std::process::Command::new("stat")
            .args(["-c", "%a", p.to_string_lossy().as_ref()])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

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
        let r = mount_destination(&dest, &ev);
        assert!(mp.is_dir(), "mount point must exist before mounting");
        // The bogus UUID cannot mount in the test environment — that is
        // fine; what matters is the directory was created first.
        assert!(r.is_err(), "a bogus UUID must still fail to mount");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn path_candidate_creates_missing_destination() {
        // Regression (smoke 2026-12-10): a `kind: path` destination that did
        // not exist yet was a hard failure ("path … not found"); keel now
        // creates it — the user already chose the directory, and keel runs
        // under sudo anyway.
        let ev: EventArc = Arc::new(Mutex::new(|_: &RunEvent| {}));
        let base = std::env::temp_dir().join(format!("keel-pathcand-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // missing → created
        let missing = base.join("keel-test");
        assert!(path_candidate(&missing, &ev).is_ok());
        assert!(missing.is_dir());
        // nested-missing → created with parents
        let nested = base.join("a/b/c");
        assert!(path_candidate(&nested, &ev).is_ok());
        assert!(nested.is_dir());
        // existing → still ok (idempotent)
        assert!(path_candidate(&missing, &ev).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn seal_locks_all_artifacts_to_600() {
        let day = std::env::temp_dir().join(format!("keel-seal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&day);
        std::fs::create_dir_all(day.join("extra")).unwrap();
        std::fs::create_dir_all(day.join("boot")).unwrap();
        let creds_f = day.join("extra/creds.tar.zst");
        let boot_f = day.join("boot/boot.tar.zst");
        std::fs::write(&creds_f, b"x").unwrap();
        std::fs::write(&boot_f, b"x").unwrap();
        // both start loose, as zstd leaves them (0644)
        std::process::Command::new("chmod").args(["644", creds_f.to_string_lossy().as_ref()])
            .status().unwrap();

        let ev: EventArc = Arc::new(Mutex::new(|_: &RunEvent| {}));
        let entries = vec![
            entry("creds", "extra/creds.tar.zst", true),
            entry("tar", "boot/boot.tar.zst", true),
            entry("creds", "extra/never-wrote-this", false), // failed → untouched
        ];
        seal_artifacts(&day, &entries, &ev);

        assert_eq!(mode_of(&creds_f), "600", "creds artifact must be locked to 0600");
        assert_eq!(mode_of(&boot_f), "600", "all artifacts are private by default");
        let _ = std::fs::remove_dir_all(&day);
    }

    #[test]
    fn write_restore_script_synthetic_day() {
        // completed day dir with a gpt capture → RESTORE.sh is written as
        // part of the session (not an optional follow-up step)
        let day = std::env::temp_dir().join(format!("keel-rst-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&day);
        std::fs::create_dir_all(day.join("boot/gpt-test")).unwrap();
        std::fs::write(day.join("boot/gpt-test/gpt.txt"), "label: gpt\n").unwrap();
        std::fs::write(
            day.join("boot/gpt-test/gpt.info.yaml"),
            r#"disk: test
partitions:
- num: 1
  start: 2048
  size: 1000000
  fstype: vfat
  role: efi
- num: 3
  start: 1024000
  size: 100000000
  fstype: btrfs
  role: root
"#,
        )
        .unwrap();
        std::fs::write(
            day.join("manifest.yaml"),
            r#"host: test
completed_utc: 2026-01-01T00:00:00Z
complete: true
entries:
- name: rootfs
  source: /
  category: os
  kind: tree
  methods:
  - engine: btrfs-send
    ok: true
    stream_rel: os/rootfs.zst
- name: gpt
  source: gpt
  category: boot
  kind: gpt
  methods:
  - engine: plain
    ok: true
    extra:
      capture_rel: boot/gpt-test
"#,
        )
        .unwrap();

        let ev: EventArc = Arc::new(Mutex::new(|_: &RunEvent| {}));
        assert!(write_restore_script(&day, true, true, &[], &ev).unwrap(), "must be written");
        let rs = std::fs::read_to_string(day.join("RESTORE.sh")).unwrap();
        assert!(rs.starts_with("#!"), "must be a shell script, got: {}…", &rs[..20.min(rs.len())]);
        assert!(!rs.contains("PARTIAL"), "a complete run must NOT carry the banner");
        assert_eq!(mode_of(&day.join("RESTORE.sh")), "600", "sealed like any artifact");
        // legit skip: no gpt source (borg-only offsite) — nothing to restore offline
        assert!(!write_restore_script(&day, true, false, &[], &ev).unwrap(), "must skip (no gpt)");
        // #15: an incomplete run STILL gets its script — with the PARTIAL banner.
        let failed = vec!["home".to_string(), "mnt-data".to_string()];
        assert!(write_restore_script(&day, false, true, &failed, &ev).unwrap(), "partial run must still write");
        let rs = std::fs::read_to_string(day.join("RESTORE.sh")).unwrap();
        assert!(rs.starts_with("#!"), "still a shell script");
        assert!(rs.contains("PARTIAL RUN"), "partial script must carry the banner");
        assert!(rs.contains("home, mnt-data"), "banner must list the failed sources");
        let _ = std::fs::remove_dir_all(&day);
    }

    #[test]
    fn partial_banner_goes_right_after_shebang() {
        let s = "#!/usr/bin/env bash\necho hi\n";
        let failed = vec!["rootfs".to_string()];
        let b = with_partial_banner(s, &failed);
        assert!(b.starts_with("#!/usr/bin/env bash\n# =="), "banner must sit under the shebang");
        assert!(b.contains("PARTIAL RUN"));
        assert!(b.contains("Sources with failed methods: rootfs"), "failed sources listed");
        assert!(b.ends_with("echo hi\n"), "original body preserved");
        // no trailing newline / single line: banner still lands after line one
        let b2 = with_partial_banner("#!/x", &[]);
        assert!(b2.starts_with("#!/x\n"));
        assert!(b2.contains("PARTIAL RUN"));
        assert!(!b2.contains("Sources with failed methods"), "empty list adds no line");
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
