//! Finished-day artifacts: RESTORE.sh generation (`write_restore_script`,
//! #15 partial-run banner) and artifact sealing ([`seal_artifacts`] —
//! chmod 600/644 + chown back to the sudo invoker via [`sudo_owner`]).
//! Split out of the monolithic plan/support.rs (refactor phase 1,
//! 2026-12-25).

use std::path::Path;

use anyhow::Result;

use super::sh;
use crate::plan::types::{emit, EventArc, RunEvent};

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
                "/!\\ /!\\ /!\\  PARTIAL RUN — RESTORE.sh generated WITH a PARTIAL banner: one or more \
                 sources have no successful method (see manifest.yaml). The script still works, \
                 but restoring from this day may leave the system missing data.".into(),
            ),
        );
    }
    let rs = day.join("RESTORE.sh");
    let lines = script.lines().count();
    std::fs::write(&rs, &script).map_err(|e| e.to_string())?;
    // 0755, NOT the artifacts' 0600: the script holds no secrets (the borg
    // passphrase is prompted at runtime) and the user must be able to run
    // `./RESTORE.sh` on the live image without hand-chmodding first (Kyo,
    // field-tested repeatedly 2026-12-17/18). Ownership still restored to
    // the invoking user (a root:root script is useless to the person
    // holding the USB stick).
    let owner = sudo_owner();
    sh(&["chmod".into(), "755".into(), rs.to_string_lossy().into_owned()])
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
            "RESTORE.sh generated ({lines} lines) — the offline restore for this day (executable 755{}",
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
                "{rel} -> {mode:o}{}",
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
                "{rel}/ (capture dir -> 700){}",
                if owner.is_some() { " (owner restored)" } else { "" }
            )),
            Err(err) => warnings.push(format!("{rel}: {err} (capture dir kept as-is)")),
        }
    }
    if !sealed.is_empty() {
        emit(ev, &RunEvent::Note(format!("sealed: {}", sealed.join("; "))));
    }
    for w in warnings {
        emit(ev, &RunEvent::Note(format!("[!] seal failed: {w}")));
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
        assert_eq!(mode_of(&day.join("RESTORE.sh")), "755", "executable — the user runs ./RESTORE.sh on the live image");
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

}
