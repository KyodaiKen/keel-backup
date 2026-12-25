//! Phase-2 packaging: turn one source's capture into its method artifacts
//! (btrfs-send, borg, tar, squashfs, plain).

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::detect::which;
use crate::engine::{self, SnapGuard};
use crate::profile::{Profile, SourceSpec};

use super::capture::Capture;
use super::run::{RunState, SourceProgress};
use super::types::{emit, EventArc, MethodKind, PlanItem, RunEvent};

/// Runtime binary gate (Kyo 2026-12-18, lab-pc): a missing packager binary
/// fails ONE method — isolated, manifest-recorded (`ok: false` + hint) —
/// while the source's other methods still run. The old plan-time `bail!`
/// made a whole profile un-plan-able because one method token named a tool
/// the machine didn't have (CachyOS: no mksquashfs).
#[allow(clippy::too_many_arguments)]
fn push_bin_fail(
    state: &mut RunState,
    m_entries: &mut Vec<crate::manifest::MethodEntry>,
    ev: &EventArc,
    idx: usize,
    base_extra: &std::collections::BTreeMap<String, String>,
    engine: &str,
    artifact: &str,
    err: String,
) {
    state.any_fail = true;
    m_entries.push(crate::manifest::MethodEntry {
        engine: engine.into(),
        ok: false,
        error: Some(err.clone()),
        snapshot: String::new(),
        stream_rel: if artifact.is_empty() {
            None
        } else {
            Some(artifact.into())
        },
        raw_bytes: None,
        size_bytes: None,
        archive: None,
        repo: None,
        extra: base_extra.clone(),
    });
    emit(ev, &RunEvent::SourceFail { idx, err });
}

/// Phase 2: run every packaging method of ONE source. Each method's
/// outcome lands in `m_entries`; the shared run state (failures, borg
/// bootstrap/passphrase) and the per-source byte counters (`progress` —
/// the run-total bar's numerator, keel #9) advance through the refs.
pub(crate) fn run_methods(
    it: &PlanItem,
    profile: &Profile,
    day: &Path,
    capture: &Capture,
    src: &Path,
    guard: &mut SnapGuard,
    base_extra: &std::collections::BTreeMap<String, String>,
    nested_targets: &[crate::subvol::SendTargetResolved],
    progress: &mut SourceProgress,
    state: &mut RunState,
    m_entries: &mut Vec<crate::manifest::MethodEntry>,
    ev: &EventArc,
) -> Result<()> {
    for m in &it.methods {
        match m.kind {
            MethodKind::Plain => {
                // No packaging: the capture dir (plain files) is the
                // backup. It gets sealed like any artifact at run end.
                let snap_label = match &capture {
                    Capture::Dir { dir, .. } => dir.display().to_string(),
                    Capture::Tree { read_from, .. } => read_from.display().to_string(),
                };
                m_entries.push(crate::manifest::MethodEntry {
                    engine: "plain".into(),
                    ok: true,
                    error: None,
                    snapshot: snap_label,
                    stream_rel: None,
                    raw_bytes: None,
                    size_bytes: None,
                    archive: None,
                    repo: None,
                    extra: base_extra.clone(),
                });
                emit(
                    ev,
                    &RunEvent::SourceOk {
                        idx: it.idx,
                        engine: "plain".into(),
                        note: "capture dir kept as the backup (no packaging, sealed at run end)".into(),
                    },
                );
            }
            MethodKind::Btrfs => {
                // btrfs-send needs a CoW snapshot: the tree's shared one,
                // or (for a dir capture) a snapshot of the capture dir.
                let snap: PathBuf = match &capture {
                    Capture::Tree { snap, snap_err, .. } => match snap {
                        Some(s) => s.clone(),
                        None => {
                            let snap_err = snap_err
                                .clone()
                                .unwrap_or_else(|| "no snapshot (source is not a btrfs subvolume?)".to_string());
                            let err =
                                format!("{snap_err} (method `btrfs` needs a btrfs subvolume)");
                            state.any_fail = true;
                            m_entries.push(crate::manifest::MethodEntry {
                                engine: "btrfs-send".into(),
                                ok: false,
                                error: Some(err.clone()),
                                snapshot: String::new(),
                                stream_rel: Some(m.artifact.clone()),
                                raw_bytes: None,
                                size_bytes: None,
                                archive: None,
                                repo: None,
                                extra: base_extra.clone(),
                            });
                            emit(ev, &RunEvent::SourceFail { idx: it.idx, err });
                            continue;
                        }
                    },
                    Capture::Dir { dir, .. } => match engine::snapshot(dir) {
                        Ok(s) => {
                            guard.add(s.clone());
                            s
                        }
                        Err(e) => {
                            let err = format!(
                                "{e:#} (method `btrfs` snapshots the capture dir — destination must be btrfs)"
                            );
                            state.any_fail = true;
                            m_entries.push(crate::manifest::MethodEntry {
                                engine: "btrfs-send".into(),
                                ok: false,
                                error: Some(err.clone()),
                                snapshot: String::new(),
                                stream_rel: Some(m.artifact.clone()),
                                raw_bytes: None,
                                size_bytes: None,
                                archive: None,
                                repo: None,
                                extra: base_extra.clone(),
                            });
                            emit(ev, &RunEvent::SourceFail { idx: it.idx, err });
                            continue;
                        }
                    },
                };
                let out = day.join(&m.artifact);
                if let Some(parent) = out.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                emit(
                    ev,
                    &RunEvent::SourceStart {
                        idx: it.idx,
                        label: it.source.clone(),
                        engine: "btrfs-send".into(),
                        out_rel: m.artifact.clone(),
                    },
                );
                let out_c = out.clone();
                let res = (|| -> anyhow::Result<engine::SentStream> {
                    engine::send_stream(&engine::SendStreamConfig {
                        snapshot: &snap,
                        out: &out_c,
                        zstd_level: profile.engines.zstd_level,
                        zstd_threads: profile.engines.zstd_threads,
                        on_progress: &|raw, written| {
                            emit(ev, &RunEvent::Progress {
                                idx: it.idx,
                                // Multi-stream sources share one bar: the
                                // written side is cumulative too (a second
                                // method must show the first one's bytes as
                                // well, not replace them).
                                raw: progress.raw + raw,
                                written: progress.written + written,
                            });
                        },
                    })
                })();
                match res {
                    Ok(s) => {
                        m_entries.push(crate::manifest::MethodEntry {
                            engine: "btrfs-send".into(),
                            ok: true,
                            error: None,
                            snapshot: s.snapshot.display().to_string(),
                            stream_rel: Some(m.artifact.clone()),
                            raw_bytes: Some(s.raw_bytes),
                            size_bytes: Some(s.size_bytes),
                            archive: None,
                            repo: None,
                            extra: base_extra.clone(),
                        });
                        progress.raw += s.raw_bytes;
                        progress.written += s.size_bytes;
                        emit(
                            ev,
                            &RunEvent::SourceOk {
                                idx: it.idx,
                                engine: "btrfs-send".into(),
                                note: format!(
                                    "{} raw -> {} compressed ({})",
                                    engine::human(s.raw_bytes),
                                    engine::human(s.size_bytes),
                                    m.artifact
                                ),
                            },
                        );
                    }
                    Err(e) => {
                        state.any_fail = true;
                        m_entries.push(crate::manifest::MethodEntry {
                            engine: "btrfs-send".into(),
                            ok: false,
                            error: Some(format!("{e:#}")),
                            snapshot: snap.display().to_string(),
                            stream_rel: Some(m.artifact.clone()),
                            raw_bytes: None,
                            size_bytes: None,
                            archive: None,
                            repo: None,
                            extra: base_extra.clone(),
                        });
                        emit(ev, &RunEvent::SourceFail { idx: it.idx, err: format!("{e:#}") });
                    }
                }
                // ---- multi-subvolume: each selected nested subvolume ----
                // gets its own send stream (the source's own stream above is
                // the base). Order: ancestors first (receive-safe); zstd
                // level: per-subvolume override else profile default. A
                // failure on one subvolume is recorded and isolated — the
                // rest still run.
                if let SourceSpec::Tree { .. } = &it.spec {
                    // Targets were computed in the preflight above (same
                    // discovery + same-fs filter + selection), so the
                    // progress bar could know the total up front.
                    if !nested_targets.is_empty() {
                        for t in nested_targets {
                            let sub_snap =
                                match engine::snapshot(std::path::Path::new(&t.abs_path)) {
                                    Ok(s) => {
                                        guard.add(s.clone());
                                        s
                                    }
                                    Err(e) => {
                                        state.any_fail = true;
                                        m_entries.push(crate::manifest::MethodEntry {
                                            engine: "btrfs-send".into(),
                                            ok: false,
                                            error: Some(format!("{e:#} (subvolume {})", t.name)),
                                            snapshot: String::new(),
                                            stream_rel: Some(t.artifact.clone()),
                                            raw_bytes: None,
                                            size_bytes: None,
                                            archive: None,
                                            repo: None,
                                            extra: base_extra.clone(),
                                        });
                                        emit(ev, &RunEvent::SourceFail {
                                            idx: it.idx,
                                            err: format!("subvolume {}: {e:#}", t.name),
                                        });
                                        continue;
                                    }
                                };
                            let out = day.join(&t.artifact);
                            if let Some(parent) = out.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            emit(
                                ev,
                                &RunEvent::SourceStart {
                                    idx: it.idx,
                                    label: format!("{} (subvolume {})", it.source, t.name),
                                    engine: "btrfs-send".into(),
                                    out_rel: t.artifact.clone(),
                                },
                            );
                            let out_c = out.clone();
                            let zstd_level = t.zstd_level;
                            let res = (|| -> anyhow::Result<engine::SentStream> {
                                engine::send_stream(&engine::SendStreamConfig {
                                    snapshot: &sub_snap,
                                    out: &out_c,
                                    zstd_level,
                                    zstd_threads: profile.engines.zstd_threads,
                                    on_progress: &|raw, written| {
                                        emit(ev, &RunEvent::Progress {
                                            idx: it.idx,
                                            raw: progress.raw + raw,
                                            written: progress.written + written,
                                        });
                                    },
                                })
                            })();
                            match res {
                                Ok(s) => {
                                    // #13: record where this nested stream belongs so
                                    // the restore generator can place it as a named
                                    // subvolume: `subvol` = the real btrfs name when
                                    // the subvolume is mounted with a subvol= option
                                    // (the normal case for data subvolumes), else the
                                    // mount-path-relative name; `abs` = the original
                                    // mount path.
                                    let mut n_extra = base_extra.clone();
                                    let real = crate::detect::subvol_of(std::path::Path::new(&t.abs_path));
                                    let sv_name = real.clone().unwrap_or_else(|| t.name.clone());
                                    if real.is_none() {
                                        emit(ev, &RunEvent::Note(format!(
                                            "subvolume {} is not mounted with a subvol= option — restore will place it as '{}' (from its mount path); if fstab uses another name, fix it after restore",
                                            t.name, sv_name
                                        )));
                                    }
                                    n_extra.insert("subvol".into(), sv_name);
                                    n_extra.insert("abs".into(), t.abs_path.clone());
                                    m_entries.push(crate::manifest::MethodEntry {
                                        engine: "btrfs-send".into(),
                                        ok: true,
                                        error: None,
                                        snapshot: s.snapshot.display().to_string(),
                                        stream_rel: Some(t.artifact.clone()),
                                        raw_bytes: Some(s.raw_bytes),
                                        size_bytes: Some(s.size_bytes),
                                        archive: None,
                                        repo: None,
                                        extra: n_extra,
                                    });
                                    progress.raw += s.raw_bytes;
                                    progress.written += s.size_bytes;
                                    emit(
                                        ev,
                                        &RunEvent::SourceOk {
                                            idx: it.idx,
                                            engine: "btrfs-send".into(),
                                            note: format!(
                                                "subvolume {}: {} raw -> {} compressed ({})",
                                                t.name,
                                                engine::human(s.raw_bytes),
                                                engine::human(s.size_bytes),
                                                t.artifact
                                            ),
                                        },
                                    );
                                }
                                Err(e) => {
                                    state.any_fail = true;
                                    m_entries.push(crate::manifest::MethodEntry {
                                        engine: "btrfs-send".into(),
                                        ok: false,
                                        error: Some(format!("{e:#}")),
                                        snapshot: sub_snap.display().to_string(),
                                        stream_rel: Some(t.artifact.clone()),
                                        raw_bytes: None,
                                        size_bytes: None,
                                        archive: None,
                                        repo: None,
                                        extra: base_extra.clone(),
                                    });
                                    emit(ev, &RunEvent::SourceFail {
                                        idx: it.idx,
                                        err: format!("subvolume {}: {e:#}", t.name),
                                    });
                                }
                            }
                        }
                    }
                }
            }
            MethodKind::Tar => {
                // Runtime binary gate (Kyo 2026-12-18, lab-pc): missing
                // packagers fail THIS method — isolated, manifest-recorded —
                // never the plan/profile load.
                if let Some(bin) = ["tar", "zstd"].into_iter().find(|b| which(b).is_none()) {
                    push_bin_fail(
                        state, m_entries, ev, it.idx, base_extra, "tar", &m.artifact,
                        format!("method `tar` but no `{bin}` binary on PATH"),
                    );
                    continue;
                }
                let out = day.join(&m.artifact);
                if let Some(parent) = out.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                emit(
                    ev,
                    &RunEvent::SourceStart {
                        idx: it.idx,
                        label: it.source.clone(),
                        engine: "tar".into(),
                        out_rel: m.artifact.clone(),
                    },
                );
                let out_c = out.clone();
                let excludes: Vec<String> = it.excludes.clone();
                let res = (|| -> anyhow::Result<engine::SentStream> {
                    engine::tar_stream(&engine::TarStreamConfig {
                        src,
                        excludes: &excludes,
                        out: &out_c,
                        zstd_level: profile.engines.zstd_level,
                        zstd_threads: profile.engines.zstd_threads,
                        on_progress: &|raw, written| {
                            emit(ev, &RunEvent::Progress {
                                idx: it.idx,
                                raw: progress.raw + raw,
                                written: progress.written + written,
                            });
                        },
                    })
                })();
                match res {
                    Ok(s) => {
                        m_entries.push(crate::manifest::MethodEntry {
                            engine: "tar".into(),
                            ok: true,
                            error: None,
                            snapshot: s.snapshot.display().to_string(),
                            stream_rel: Some(m.artifact.clone()),
                            raw_bytes: Some(s.raw_bytes),
                            size_bytes: Some(s.size_bytes),
                            archive: None,
                            repo: None,
                            extra: base_extra.clone(),
                        });
                        progress.raw += s.raw_bytes;
                        progress.written += s.size_bytes;
                        emit(
                            ev,
                            &RunEvent::SourceOk {
                                idx: it.idx,
                                engine: "tar".into(),
                                note: format!(
                                    "{} raw -> {} compressed ({})",
                                    engine::human(s.raw_bytes),
                                    engine::human(s.size_bytes),
                                    m.artifact
                                ),
                            },
                        );
                    }
                    Err(e) => {
                        state.any_fail = true;
                        m_entries.push(crate::manifest::MethodEntry {
                            engine: "tar".into(),
                            ok: false,
                            error: Some(format!("{e:#}")),
                            snapshot: src.display().to_string(),
                            stream_rel: Some(m.artifact.clone()),
                            raw_bytes: None,
                            size_bytes: None,
                            archive: None,
                            repo: None,
                            extra: base_extra.clone(),
                        });
                        emit(ev, &RunEvent::SourceFail { idx: it.idx, err: format!("{e:#}") });
                    }
                }
            }
            MethodKind::Borg => {
                // Runtime binary gate — the CONFIG block stays plan-time
                // (the Borg arm `.expect`s it); the binary itself is run-time.
                if which("borg").is_none() {
                    push_bin_fail(
                        state, m_entries, ev, it.idx, base_extra, "borg", "",
                        "method `borg` but no `borg` binary on PATH".to_string(),
                    );
                    continue;
                }
                let bc = profile.methods.borg.as_ref().expect("validated in build_plan");
                emit(
                    ev,
                    &RunEvent::SourceStart {
                        idx: it.idx,
                        label: it.source.clone(),
                        engine: "borg".into(),
                        out_rel: format!("{}::{}", bc.repo.display(), m.artifact),
                    },
                );
                let cfg = crate::borg::BorgCreateConfig {
                    repo: bc.repo.clone(),
                    passphrase_file: bc.passphrase_file.clone(),
                    snapshot: src.to_path_buf(),
                    archive: m.artifact.clone(),
                    compression: bc.compression.clone(),
                    excludes: it.excludes.clone(),
                };
                // field bug 250454e:1 — borg used to run fully synchronous
                // (`Command::output()`), emitting NOTHING for the whole
                // archive: the bar froze on the previous stream's leftover
                // values while the ETA counted up. Now borg runs with
                // `--log-json --progress` and its stderr archive_progress
                // stream feeds the SAME cumulative Progress path every
                // other method uses (raw = original_size, written =
                // deduplicated_size — what lands on the repo disk).
                let res = (|| -> anyhow::Result<(String, bool, Option<crate::borg::BorgStats>)> {
                    crate::borg::create(&cfg, &|raw, written| {
                        emit(ev, &RunEvent::Progress {
                            idx: it.idx,
                            raw: progress.raw + raw,
                            written: progress.written + written,
                        });
                    })
                })();
                match res {
                    Ok((pass, bootstrapped, stats)) => {
                        state.any_borg_ok = true;
                        state.borg_pass = pass;
                        // The bytes borg actually processed advance the
                        // run-total numerator (SourceDone) + the manifest —
                        // borg entries used to carry no sizes at all.
                        if let Some(s) = &stats {
                            progress.raw += s.original_size;
                            progress.written += s.deduplicated_size;
                        }
                        if bootstrapped {
                            state.borg_bootstrapped = true;
                            emit(
                                ev,
                                &RunEvent::Note(format!(
                                    "[!] NEW borg passphrase generated at {} (0400) — it is the \
                                     only key to this repo alongside the drive; store it safely",
                                    bc.passphrase_file.display()
                                )),
                            );
                        }
                        m_entries.push(crate::manifest::MethodEntry {
                            engine: "borg".into(),
                            ok: true,
                            error: None,
                            snapshot: src.display().to_string(),
                            stream_rel: None,
                            raw_bytes: stats.as_ref().map(|s| s.original_size),
                            size_bytes: stats.as_ref().map(|s| s.deduplicated_size),
                            archive: Some(m.artifact.clone()),
                            repo: Some(crate::manifest::clean_repo(&bc.repo.display().to_string())),
                            extra: base_extra.clone(),
                        });
                        emit(
                            ev,
                            &RunEvent::SourceOk {
                                idx: it.idx,
                                engine: "borg".into(),
                                note: match &stats {
                                    // "stored" = deduplicated_size: what
                                    // actually landed on the repo disk
                                    // (other methods show artifact size —
                                    // same semantic).
                                    Some(s) => format!(
                                        "{} raw -> {} stored (archive {})",
                                        engine::human(s.original_size),
                                        engine::human(s.deduplicated_size),
                                        m.artifact
                                    ),
                                    None => {
                                        format!("archive {} in {}", m.artifact, bc.repo.display())
                                    }
                                },
                            },
                        );
                    }
                    Err(e) => {
                        state.any_fail = true;
                        m_entries.push(crate::manifest::MethodEntry {
                            engine: "borg".into(),
                            ok: false,
                            error: Some(format!("{e:#}")),
                            snapshot: src.display().to_string(),
                            stream_rel: None,
                            raw_bytes: None,
                            size_bytes: None,
                            archive: Some(m.artifact.clone()),
                            repo: Some(crate::manifest::clean_repo(&bc.repo.display().to_string())),
                            extra: base_extra.clone(),
                        });
                        emit(ev, &RunEvent::SourceFail { idx: it.idx, err: format!("{e:#}") });
                    }
                }
            }
            MethodKind::Squashfs => {
                // Runtime binary gate — CachyOS (and minimal Fedora spins)
                // ship no mksquashfs; that must not block the profile.
                if which("mksquashfs").is_none() {
                    push_bin_fail(
                        state, m_entries, ev, it.idx, base_extra, "squashfs", &m.artifact,
                        "method `squashfs` but no `mksquashfs` binary on PATH (squashfs-tools)"
                            .to_string(),
                    );
                    continue;
                }
                let out = day.join(&m.artifact);
                if let Some(parent) = out.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // Defense in depth for the append crash (Kyo 2026-12-23):
                // `-noappend` in the argv is the real fix, but a re-run onto
                // an existing day should not leave a stale image around at
                // all — remove it before the engine ever looks at it.
                let _ = std::fs::remove_file(&out);
                emit(
                    ev,
                    &RunEvent::SourceStart {
                        idx: it.idx,
                        label: it.source.clone(),
                        engine: "squashfs".into(),
                        out_rel: m.artifact.clone(),
                    },
                );
                let out_c = out.clone();
                let ladders = engine::squashfs_excludes(&it.excludes);
                let res = (|| -> anyhow::Result<engine::SentStream> {
                    engine::squashfs(&engine::SquashfsConfig {
                        src,
                        excludes: &ladders,
                        out: &out_c,
                        zstd_level: profile.engines.zstd_level,
                        on_progress: &|raw, written| {
                            emit(ev, &RunEvent::Progress {
                                idx: it.idx,
                                raw: progress.raw + raw,
                                written: progress.written + written,
                            });
                        },
                    })
                })();
                match res {
                    Ok(s) => {
                        m_entries.push(crate::manifest::MethodEntry {
                            engine: "squashfs".into(),
                            ok: true,
                            error: None,
                            snapshot: s.snapshot.display().to_string(),
                            stream_rel: Some(m.artifact.clone()),
                            raw_bytes: Some(s.raw_bytes),
                            size_bytes: Some(s.size_bytes),
                            archive: None,
                            repo: None,
                            extra: base_extra.clone(),
                        });
                        progress.raw += s.raw_bytes;
                        progress.written += s.size_bytes;
                        emit(
                            ev,
                            &RunEvent::SourceOk {
                                idx: it.idx,
                                engine: "squashfs".into(),
                                note: format!(
                                    "{} raw -> {} imaged ({})",
                                    engine::human(s.raw_bytes),
                                    engine::human(s.size_bytes),
                                    m.artifact
                                ),
                            },
                        );
                    }
                    Err(e) => {
                        state.any_fail = true;
                        m_entries.push(crate::manifest::MethodEntry {
                            engine: "squashfs".into(),
                            ok: false,
                            error: Some(format!("{e:#}")),
                            snapshot: src.display().to_string(),
                            stream_rel: Some(m.artifact.clone()),
                            raw_bytes: None,
                            size_bytes: None,
                            archive: None,
                            repo: None,
                            extra: base_extra.clone(),
                        });
                        emit(ev, &RunEvent::SourceFail { idx: it.idx, err: format!("{e:#}") });
                    }
                }
            }
        // (only the four packagers exist — the match above is exhaustive)
        }
    }
    Ok(())
}
