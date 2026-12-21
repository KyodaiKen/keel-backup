//! Phase-1 capture: run each source's capture engine ONCE (CoW snapshot
//! for trees, capture dir for kinds) so every method packages the same moment.

use std::path::{Path, PathBuf};

use crate::engine::{self, SnapGuard};
use crate::profile::SourceSpec;

use super::build::resolve_gpt_disk;
use super::types::{emit, EventArc, PlanItem, RunEvent};

/// Run the whole pipeline. `ev` receives events as they happen.
/// keel runs as root, but `run_as` engines exec as the target user and must
/// be able to create their artifact file. A root `create_dir_all` leaves the
/// dir root-owned 0755, so the user process can't write into it — and the
/// failure can be masked (machinectl shell exits 0 even when the inner
/// command fails), surfacing only as an empty/missing archive. Chown the
/// artifact dir to the user; on unknown user or failure the engine's own
/// error will surface instead. (Verified on FELINE, 2026-11-27.)
fn chown_dir_for_user(path: &Path, user: &str) {
    use std::os::unix::fs::chown;
    if let Some((uid, gid)) = crate::detect::user_ids(user) {
        let _ = chown(path, Some(uid), Some(gid));
    }
}

/// Phase-1 result for a source: what the methods package.
pub(crate) enum Capture {
    /// Tree source: read from the CoW snapshot (or the live tree when the
    /// snapshot failed — the btrfs method then fails with that error).
    Tree {
        read_from: PathBuf,
        snap: Option<PathBuf>,
        snap_err: Option<String>,
    },
    /// Non-tree source: the capture dir inside the day dir, plus the
    /// capture-level manifest extras (database, images, …).
    Dir {
        dir: PathBuf,
        extra: std::collections::BTreeMap<String, String>,
    },
}

/// Create the per-source capture dir, handing it to `run_as` when set.
fn prep_capture_dir(dir: &Path, run_as: Option<&str>) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("creating capture dir {}: {e:#}", dir.display()))?;
    if let Some(u) = run_as {
        chown_dir_for_user(dir, u);
    }
    Ok(())
}

/// Manifest `kind` for a source spec — what was captured (as opposed to the
/// *methods*, which are the packagers).
pub(crate) fn spec_kind(spec: &crate::profile::SourceSpec) -> &'static str {
    use crate::profile::SourceSpec as S;
    match spec {
        S::Tree { .. } => "tree",
        S::PgDump { .. } => "pg_dump",
        S::PodmanSave { .. } => "podman_save",
        S::SystemdState { .. } => "systemd_state",
        S::Gpt { .. } => "gpt",
        S::Efi { .. } => "efi",
        S::Creds { .. } => "creds",
    }
}

/// Phase 1: capture — run the source's capture engine ONCE, shared by all
/// its methods. Tree sources capture via a CoW snapshot; every other kind
/// writes into a per-source capture dir inside the day dir.
///
/// `Err` carries the capture-engine label + message so the caller can fail
/// every method of this source uniformly.
pub(crate) fn capture_source(
    it: &PlanItem,
    day: &Path,
    ev: &EventArc,
    guard: &mut SnapGuard,
) -> Result<(Capture, &'static str), (&'static str, String)> {
    match &it.spec {
        SourceSpec::Tree { .. } => {
            let snap_res = it.tree.as_ref().map(|t| engine::snapshot(t));
            // A btrfs subvolume root MUST capture through its CoW snapshot.
            // If the snapshot failed, fail the whole source instead of
            // silently degrading every method to the LIVE tree (field bug
            // 2026-12-17: mksquashfs then imaged live `/` incl. /proc, /sys
            // and /dev — thousands of "cannot open" warnings filled the
            // 64 KiB stderr pipe and deadlocked the child; tar/borg only
            // looked fine because --one-file-system masked the fallback).
            // Non-subvolume directories on btrfs and non-btrfs trees have
            // no snapshot at all — the engines read the live tree there,
            // as designed.
            let snap_failed = matches!(&snap_res, Some(Err(_)));
            if let (true, Some(t)) = (snap_failed, it.tree.as_deref()) {
                // Kyo df2315e#B2: OFFLINE backups do not need snapshots.
                // A READ-ONLY filesystem (the live-USB ro-mount of the
                // backup source) can never satisfy a btrfs snapshot — and
                // its tree is STATIC (no /proc-style live-tree hazard), so
                // capturing it directly is safe. The guard below only
                // matters on WRITABLE (live) filesystems.
                if crate::detect::is_btrfs_subvolume_root(t) && !crate::detect::is_read_only(t) {
                    let e = snap_res
                        .as_ref()
                        .and_then(|r| r.as_ref().err())
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "unknown error".to_string());
                    return Err((
                        "tree",
                        format!(
                            "btrfs snapshot of {} failed — refusing to capture the live tree: {e}",
                            t.display()
                        ),
                    ));
                }
            }
            let snap_opt = match &snap_res {
                Some(Ok(s)) => Some(s.clone()),
                _ => None,
            };
            if let Some(s) = &snap_opt {
                guard.add(s.clone());
            }
            let cap = Capture::Tree {
                read_from: snap_opt
                    .clone()
                    .unwrap_or_else(|| it.tree.clone().unwrap_or_default()),
                snap: snap_opt,
                snap_err: snap_res.as_ref().and_then(|r| r.as_ref().err()).map(|e| e.to_string()),
            };
            Ok((cap, "tree"))
        }
        SourceSpec::PgDump { database, user, host, port, run_as, .. } => {
            let dir = day.join(&it.category).join(&it.name);
            match prep_capture_dir(&dir, run_as.as_deref()) {
                Err(e) => Err(("pg-dump", e)),
                Ok(()) => {
                    let fname = format!("{}.dump", it.name);
                    let out = dir.join(&fname);
                    emit(
                        ev,
                        &RunEvent::SourceStart {
                            idx: it.idx,
                            label: it.source.clone(),
                            engine: "pg-dump".into(),
                            out_rel: format!("{}/{}", it.category, fname),
                        },
                    );
                    let res = engine::pg_dump(&engine::PgDumpConfig {
                        database,
                        user: user.as_deref(),
                        host: host.as_deref(),
                        port: *port,
                        run_as: run_as.as_deref(),
                        out: &out,
                    });
                    match res {
                        Ok(size) => {
                            emit(
                                ev,
                                &RunEvent::SourceOk {
                                    idx: it.idx,
                                    engine: "pg-dump".into(),
                                    note: format!(
                                        "dumped database {database} ({})",
                                        engine::human(size)
                                    ),
                                },
                            );
                            let mut extra = std::collections::BTreeMap::new();
                            extra.insert("database".into(), database.clone());
                            if let Some(u) = user {
                                extra.insert("run_as".into(), u.clone());
                            }
                            Ok((Capture::Dir { dir, extra }, "pg-dump"))
                        }
                        Err(e) => Err(("pg-dump", format!("{e:#}"))),
                    }
                }
            }
        }
        SourceSpec::PodmanSave { images, commit, run_as, .. } => {
            let dir = day.join(&it.category).join(&it.name);
            match prep_capture_dir(&dir, run_as.as_deref()) {
                Err(e) => Err(("podman-save", e)),
                Ok(()) => {
                    let fname = format!("{}.tar", it.name);
                    let out = dir.join(&fname);
                    emit(
                        ev,
                        &RunEvent::SourceStart {
                            idx: it.idx,
                            label: it.source.clone(),
                            engine: "podman-save".into(),
                            out_rel: format!("{}/{}", it.category, fname),
                        },
                    );
                    let commit_c = commit.as_ref().map(|c| engine::PodmanCommitSpec {
                        container: c.container.clone(),
                        tag: c.tag.clone(),
                    });
                    let res = engine::podman_save(&engine::PodmanSaveConfig {
                        images,
                        commit: commit_c.as_ref(),
                        run_as: run_as.as_deref(),
                        out: &out,
                    });
                    match res {
                        Ok(size) => {
                            emit(
                                ev,
                                &RunEvent::SourceOk {
                                    idx: it.idx,
                                    engine: "podman-save".into(),
                                    note: format!(
                                        "saved image(s) {} ({})",
                                        images.join(", "),
                                        engine::human(size)
                                    ),
                                },
                            );
                            let mut extra = std::collections::BTreeMap::new();
                            extra.insert("images".into(), images.join(", "));
                            if let Some(c) = commit {
                                extra.insert(
                                    "commit".into(),
                                    format!("{} -> {}", c.container, c.tag),
                                );
                            }
                            if let Some(u) = run_as {
                                extra.insert("run_as".into(), u.clone());
                            }
                            Ok((Capture::Dir { dir, extra }, "podman-save"))
                        }
                        Err(e) => Err(("podman-save", format!("{e:#}"))),
                    }
                }
            }
        }
        SourceSpec::SystemdState { .. } => {
            let dir = day.join(&it.category).join(&it.name);
            match prep_capture_dir(&dir, None) {
                Err(e) => Err(("systemd-state", e)),
                Ok(()) => {
                    let fname = format!("{}.yaml", it.name);
                    let out = dir.join(&fname);
                    emit(
                        ev,
                        &RunEvent::SourceStart {
                            idx: it.idx,
                            label: it.source.clone(),
                            engine: "systemd-state".into(),
                            out_rel: format!("{}/{}", it.category, fname),
                        },
                    );
                    let res = engine::systemd_state(&out);
                    match res {
                        Ok(size) => {
                            emit(
                                ev,
                                &RunEvent::SourceOk {
                                    idx: it.idx,
                                    engine: "systemd-state".into(),
                                    note: format!(
                                        "systemd unit states captured ({})",
                                        engine::human(size)
                                    ),
                                },
                            );
                            Ok((
                                Capture::Dir {
                                    dir,
                                    extra: Default::default(),
                                },
                                "systemd-state",
                            ))
                        }
                        Err(e) => Err(("systemd-state", format!("{e:#}"))),
                    }
                }
            }
        }
        SourceSpec::Gpt { device, .. } => {
            let dir = day.join(&it.category).join(&it.name);
            match prep_capture_dir(&dir, None) {
                Err(e) => Err(("gpt", e)),
                Ok(()) => match resolve_gpt_disk(it.idx, device.as_deref()) {
                    Err(e) => Err(("gpt", format!("resolving GPT disk: {e:#}"))),
                    Ok(disk) => {
                        let out = dir.join("gpt.txt");
                        let info_out = dir.join("gpt.info.yaml");
                        emit(
                            ev,
                            &RunEvent::SourceStart {
                                idx: it.idx,
                                label: it.source.clone(),
                                engine: "gpt".into(),
                                out_rel: format!("{}/gpt.txt", it.category),
                            },
                        );
                        let disk_c = disk.clone();
                        let res = engine::gpt(&disk_c, &out, &info_out);
                        match res {
                            Ok(size) => {
                                emit(
                                    ev,
                                    &RunEvent::SourceOk {
                                        idx: it.idx,
                                        engine: "gpt".into(),
                                        note: format!(
                                            "GPT layout of /dev/{disk} + partition info ({})",
                                            engine::human(size)
                                        ),
                                    },
                                );
                                let mut extra = std::collections::BTreeMap::new();
                                extra.insert("device".into(), format!("/dev/{disk}"));
                                Ok((Capture::Dir { dir, extra }, "gpt"))
                            }
                            Err(e) => Err(("gpt", format!("{e:#}"))),
                        }
                    }
                },
            }
        }
        SourceSpec::Efi { .. } => {
            let dir = day.join(&it.category).join(&it.name);
            match prep_capture_dir(&dir, None) {
                Err(e) => Err(("efi-nvram", e)),
                Ok(()) => {
                    let out = dir.join("nvram.txt");
                    emit(
                        ev,
                        &RunEvent::SourceStart {
                            idx: it.idx,
                            label: it.source.clone(),
                            engine: "efi-nvram".into(),
                            out_rel: format!("{}/nvram.txt", it.category),
                        },
                    );
                    let res = engine::efi_nvram(&out);
                    match res {
                        Ok(size) => {
                            emit(
                                ev,
                                &RunEvent::SourceOk {
                                    idx: it.idx,
                                    engine: "efi-nvram".into(),
                                    note: format!(
                                        "NVRAM boot variables ({})",
                                        engine::human(size)
                                    ),
                                },
                            );
                            Ok((
                                Capture::Dir {
                                    dir,
                                    extra: Default::default(),
                                },
                                "efi-nvram",
                            ))
                        }
                        Err(e) => Err(("efi-nvram", format!("{e:#}"))),
                    }
                }
            }
        }
        SourceSpec::Creds { include, .. } => {
            let dir = day.join(&it.category).join(&it.name);
            match prep_capture_dir(&dir, None) {
                Err(e) => Err(("creds", e)),
                Ok(()) => {
                    emit(
                        ev,
                        &RunEvent::SourceStart {
                            idx: it.idx,
                            label: it.source.clone(),
                            engine: "creds".into(),
                            out_rel: format!("{}/{}", it.category, it.name),
                        },
                    );
                    let res = engine::creds(include, &dir);
                    match res {
                        Ok((size, present, missing)) => {
                            emit(
                                ev,
                                &RunEvent::SourceOk {
                                    idx: it.idx,
                                    engine: "creds".into(),
                                    note: format!(
                                        "credentials snapshot ({} files, {} missing) ({})",
                                        present.len(),
                                        missing.len(),
                                        engine::human(size)
                                    ),
                                },
                            );
                            let mut extra = std::collections::BTreeMap::new();
                            extra.insert("present".into(), present.join(", "));
                            if !missing.is_empty() {
                                extra.insert("missing".into(), missing.join(", "));
                            }
                            Ok((Capture::Dir { dir, extra }, "creds"))
                        }
                        Err(e) => Err(("creds", format!("{e:#}"))),
                    }
                }
            }
        }
}
}
