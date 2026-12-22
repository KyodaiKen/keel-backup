//! The run pipeline: destination verification, per-source capture →
//! preflight → methods, manifest, retention.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::detect::{euid, free_bytes, parse_size};
use crate::engine::{self, SnapGuard};
use crate::profile::{Profile, SourceSpec};

use super::capture::{capture_source, spec_kind, Capture};
use super::methods::run_methods;
use super::support::{day_dir_for, describe_method, engine_label, mount_destination, nested_send_targets, prune_old, seal_artifacts, sh, sudo_owner, write_restore_script};
use super::types::{emit, EventArc, MethodKind, Plan, PlanItem, RunEvent};

/// Cumulative bytes moved by ONE source's streams — the run-total bar's
/// numerator (keel #9). Only successful streams advance it.
#[derive(Default)]
pub(crate) struct SourceProgress {
    pub(crate) raw: u64,
    pub(crate) written: u64,
}

/// Run-level mutable state shared by every source: failure bookkeeping
/// plus the one-shot borg bootstrap/passphrase state (pruning runs once
/// after the last source).
#[derive(Default)]
pub(crate) struct RunState {
    pub(crate) any_fail: bool,
    pub(crate) any_borg_ok: bool,
    pub(crate) borg_pass: String,
    pub(crate) borg_bootstrapped: bool,
}

pub fn run(plan: &mut Plan, profile: &mut Profile, ev: &EventArc, dry_run: bool) -> Result<()> {
    if euid() != 0 {
        bail!(
            "keel needs root (snapshots, mounting, umount) — re-run as: sudo keel run{}",
            if dry_run { " --dry-run" } else { "" }
        );
    }

    // Secrets from the locked-away env file, if configured. Values are never
    // logged; only key count and file path.
    if let Some(envf) = &profile.env_file {
        let p = crate::profile::expand_home(envf);
        let keys = crate::profile::load_env_file(&p)?;
        emit(
            ev,
            &RunEvent::Note(format!(
                "env file loaded: {} ({} secret key{})",
                p.display(),
                keys.len(),
                if keys.len() == 1 { "" } else { "s" }
            )),
        );
    }

    // Every source inactive (`active: false`)? Nothing to do — say so and
    // stop before mounting/creating a day dir (Kyo, 2026-12-14).
    if plan.items.is_empty() {
        emit(
            ev,
            &RunEvent::Note(
                "no active sources — every source is `active: false`; nothing to back up".into(),
            ),
        );
        return Ok(());
    }

    // ---- destination ---------------------------------------------------
    // mount_destination creates the mount point (`mkdir -p`) before its
    // first mount attempt, so it always exists by the time we get here.
    // UX1 (Kyo df2315e): an already-mounted destination may be ADOPTED —
    // mount_destination can rewrite `mount_point`, so read it AFTER the call.
    let mounted = mount_destination(&mut profile.destination, ev)?;
    let mp = profile.destination.mount_point.clone();

    // UX1 fix (Kyo 2026-12-22 offline field test): day_dir and the
    // destination description were frozen at BUILD time from the mount
    // point that existed THEN. If mount_destination adopted an existing
    // mount at a DIFFERENT target, every write would land in the stale
    // path — the offline run wrote its payloads into the live env's
    // overlay at /mnt/backup and lost them on reboot (SSD had no day
    // dir at all). Recompute both from the post-adoption mount point.
    plan.day_dir = day_dir_for(&profile.destination);
    plan.destination = super::build::describe_destination(&profile.destination);

    // Write test: prove writability BEFORE any snapshot exists.
    let probe = mp.join(format!(".keel-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"keel").with_context(|| {
        format!(
            "destination {} is not writable (drive unplugged, asleep, or read-only)",
            mp.display()
        )
    })?;
    let _ = std::fs::remove_file(&probe);

    if let Some(min) = &profile.destination.min_free {
        let need = parse_size(min)
            .with_context(|| format!("bad min_free value {min:?} (expected e.g. 50G)"))?;
        let have = free_bytes(&mp).context("statvfs of destination failed")?;
        if have < need {
            bail!(
                "destination has only {} free, profile requires {}",
                engine::human(have),
                engine::human(need)
            );
        }
    }

    let free = free_bytes(&mp).map(engine::human).unwrap_or_else(|| "?".into());
    emit(
        ev,
        &RunEvent::Destination(format!(
            "destination ready: {} (write-verified, {} free)",
            plan.destination, free
        )),
    );

    if dry_run {
        emit(ev, &RunEvent::DayDir(plan.day_dir.display().to_string()));
        for it in &plan.items {
            for m in &it.methods {
                emit(
                    ev,
                    &RunEvent::SourceStart {
                        idx: it.idx,
                        label: format!("{} [{}]", it.source, describe_method(m, profile)),
                        engine: engine_label(m.kind),
                        out_rel: m.artifact.clone(),
                    },
                );
            }
        }
        emit(ev, &RunEvent::Note(format!(
            "dry run: {} source(s) planned — nothing written",
            plan.items.len()
        )));
        if let Some(_w) = mounted {
            let _ = std::process::Command::new("umount").arg(&mp).output();
            emit(ev, &RunEvent::Note(format!("unmounted {}", mp.display())));
        }
        return Ok(());
    }

    // ---- day dir --------------------------------------------------------
    let day = plan.day_dir.clone();
    std::fs::create_dir_all(&day)
        .with_context(|| format!("creating day dir {}", day.display()))?;
    emit(ev, &RunEvent::DayDir(day.display().to_string()));

    // ---- upfront sizing pass (field-test 2026-12-17 Bug#1) ---------------
    // EVERY source × method gets size-estimated BEFORE the first capture:
    // the RUN TOTAL bar then shows the whole run's estimate from the start
    // instead of growing source by source (Kyo: "when the backup starts,
    // the size of every source AND method needs to be counted"). Each
    // source's SourceTotal is emitted HERE (once) — the per-source bars keep
    // their own denominators, the run-total bar gets the full estimate up
    // front. Sizing events give UI feedback so the walk does not look
    // frozen. Per-source preflight below reuses these results.
    let sizing = size_all_sources(plan, profile, ev);

    // Space preflight (Kyo, 2026-12-21): compare the run's total estimate
    // against the destination's free space NOW. Soft warning only (see
    // `space_warning`) — the min_free profile gate above stays the hard one.
    let est_total: u64 = sizing.values().filter_map(|pf| pf.total).sum();
    let est_known = sizing.values().any(|pf| pf.total.is_some());
    if let Some(w) = space_warning(est_known.then_some(est_total), free_bytes(&mp)) {
        emit(ev, &RunEvent::Note(format!("[!] {w}")));
    }

    // ---- sources --------------------------------------------------------
    let mut manifest = crate::manifest::RunManifest::new(plan, profile);
    let mut state = RunState::default();

    for it in &plan.items {
        let mut m_entries: Vec<crate::manifest::MethodEntry> = Vec::new();
        let mut guard = SnapGuard::new();

        // Stable filesystem identity (UUID + members + btrfs topology) for tree
        // sources — the key restore tooling uses to map this source onto a
        // user-chosen target disk (including a blank one). Best-effort: a
        // resolution failure never blocks the backup, it just leaves `fs` None.
        let fs = match &it.spec {
            SourceSpec::Tree { .. } =>
                crate::detect::fs_identity(std::path::Path::new(&it.source)).ok(),
            _ => None,
        };
        // Subvolume the source lives in (relative to the FS top) — restore
        // places received streams under this name so fstab's `subvol=`
        // entries (and the first boot) work. None = top-level / non-btrfs.
        // The OFFLINE flow overrides this (manifest_subvol): resolving the
        // MOUNT path would find the LIVE USB's subvolumes, not the source's
        // (B1, Kyo 2026-12-22).
        let subvol = it.manifest_subvol.clone().or_else(|| match &it.spec {
            SourceSpec::Tree { .. } => {
                let p = std::path::Path::new(&it.source);
                // Mounted subvol (findmnt `subvol=`) — the normal case.
                if let Some(s) = crate::detect::subvol_of(p) {
                    Some(s)
                } else {
                    // Kyo field report 2026-12-19: an UNMOUNTED nested
                    // subvolume root (lab-pc /var/lib/portables, /var/lib/
                    // machines, /.snapshots) has no mount point → subvol_of
                    // finds nothing → the manifest lost the name → restore
                    // could not rename the received stream (stranded under
                    // its `.keel-*` captured name). Detect the subvolume
                    // root by inode and record its filesystem-top path.
                    crate::detect::subvol_path_from_top(p)
                }
            }
            _ => None,
        });

        // ---- phase 1: capture (once, shared by all methods) -----------------
        let cap_res = capture_source(it, &day, ev, &mut guard);

        let (capture, _cap_engine) = match cap_res {
            Ok(c) => c,
            Err((cap_engine, err)) => {
                // Capture failed → every method of this source fails; the
                // other sources still run.
                for m in &it.methods {
                    m_entries.push(crate::manifest::MethodEntry {
                        engine: cap_engine.to_string(),
                        ok: false,
                        error: Some(format!("capture failed: {err}")),
                        snapshot: String::new(),
                        stream_rel: Some(m.artifact.clone()),
                        raw_bytes: None,
                        size_bytes: None,
                        archive: None,
                        repo: None,
                        extra: Default::default(),
                    });
                }
                state.any_fail = true;
                emit(
                    ev,
                    &RunEvent::SourceFail {
                        idx: it.idx,
                        err: format!("capture failed: {err}"),
                    },
                );
                seal_artifacts(&day, &m_entries, ev);
                manifest.entries.push(crate::manifest::SourceEntry {
                    name: it.name.clone(),
                    // B1: the offline flow overrides the manifest identity
                    // with the LIVE path (RESTORE.sh keys on "/").
                    source: it
                        .manifest_source
                        .clone()
                        .unwrap_or_else(|| it.source.clone()),
                    category: it.category.clone(),
                    kind: spec_kind(&it.spec).into(),
                    fs: fs.clone(),
                    subvol: subvol.clone(),
                    methods: m_entries,
                });
                continue;
            }
        };

        // ---- phase 2: packaging (per method) ---------------------------------
        let src: &Path = match &capture {
            Capture::Tree { read_from, .. } => read_from,
            Capture::Dir { dir, .. } => dir,
        };
        let base_extra: std::collections::BTreeMap<String, String> = match &capture {
            Capture::Dir { dir, extra } => {
                let mut e = extra.clone();
                e.insert(
                    "capture_rel".into(),
                    dir.strip_prefix(&day)
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|_| dir.display().to_string()),
                );
                e
            }
            Capture::Tree { .. } => Default::default(),
        };

        // ---- preflight (keel #9): nested send targets ----------------------
        // The upfront sizing pass (Bug#1) already computed this source's
        // nested targets AND emitted its SourceTotal — reuse, don't re-walk
        // or re-emit. Fallback (source missing from the sizing map, e.g. a
        // kind source with no tree): compute now, emitting the total.
        let nested_targets = match sizing.get(&it.idx) {
            Some(pf) => pf.nested_targets.clone(),
            None => source_preflight(it, plan, profile, src, ev).nested_targets,
        };

        // Mid-run space re-check (Kyo, 2026-12-21): free space can drop DURING
        // the run (another writer, a borg repo that grew since sizing). Same
        // soft warning, this source's estimate vs. the space RIGHT NOW — the
        // start-of-run check above cannot catch that.
        if let Some(w) = space_warning(
            sizing.get(&it.idx).and_then(|pf| pf.total),
            free_bytes(&mp),
        ) {
            emit(ev, &RunEvent::Note(format!("[!] source #{}: {w}", it.idx)));
        }

        // Cumulative raw bytes across this source's streams — every method,
        // base + nested: each stream's on_progress reports from 0, the
        // pipeline adds the offset before emitting. Also the SourceDone
        // payload — the run-total bar's numerator (keel #9). Only OK streams
        // accumulate: failed work doesn't advance the bar.
        let mut progress = SourceProgress::default();

        run_methods(
            it,
            profile,
            &day,
            &capture,
            src,
            &mut guard,
            &base_extra,
            &nested_targets,
            &mut progress,
            &mut state,
            &mut m_entries,
            ev,
        )?;

        // All methods for this source are done (ok or failed): tell the UI
        // the bar may complete now — with the ACTUAL bytes moved (keel #9:
        // the run-total bar's numerator), then release the shared snapshots
        // (or the guard's Drop will on panic).
        emit(ev, &RunEvent::SourceDone {
            idx: it.idx,
            raw: progress.raw,
            written: progress.written,
        });
        guard.consume();
        drop(guard);

        seal_artifacts(&day, &m_entries, ev);

        manifest.entries.push(crate::manifest::SourceEntry {
            name: it.name.clone(),
            // B1: the offline flow overrides the manifest identity
            // with the LIVE path (RESTORE.sh keys on "/").
            source: it
                .manifest_source
                .clone()
                .unwrap_or_else(|| it.source.clone()),
            category: it.category.clone(),
            kind: spec_kind(&it.spec).into(),
            fs: fs.clone(),
            subvol: subvol.clone(),
            methods: m_entries,
        });
    }


    // ---- manifest ---------------------------------------------------------
    let mf = day.join("manifest.yaml");
    // Decision 1 (2026-12-13): complete = every source has ≥1 ok method.
    // Method-level failures (a bad nested stream, one failed packager) are
    // recorded per-method and surfaced as events; they only make the run
    // incomplete when a whole source ends up without a successful method.
    manifest.complete = crate::manifest::all_sources_covered(&manifest.entries);
    manifest.write(&mf)?;
    if let Some((u, g)) = sudo_owner() {
        let _ = sh(&["chown".into(), format!("{u}:{g}"), mf.to_string_lossy().into_owned()]);
    }
    emit(ev, &RunEvent::Manifest(mf.display().to_string()));

    // ---- RESTORE.sh — part of the session, not a separate step ------------
    // A dead machine cannot run `keel restore` — the offline script must be
    // generated here, while the day dir is complete and the source is alive.
    // #15: generated even on a partial run (banner inside), skipped only when
    // there is no gpt capture at all.
    let failed_sources: Vec<String> = manifest
        .entries
        .iter()
        .filter(|e| e.methods.iter().any(|m| !m.ok))
        .map(|e| e.name.clone())
        .collect();
    match write_restore_script(
        &day,
        manifest.complete,
        manifest.entries.iter().any(|e| e.kind == "gpt"),
        &failed_sources,
        ev,
    ) {
        Ok(_) => {}
        Err(e) => {
            state.any_fail = true;
            emit(ev, &RunEvent::Note(format!("[!] RESTORE.sh FAILED: {e}")));
        }
    }

    // ---- borg retention (whole shared repo, once per run) ----------------
    if state.any_borg_ok {
        if let Some(bc) = &profile.methods.borg {
            // Kyo bug 2026-12-19: announce the phase BEFORE it runs — the
            // synchronous prune used to leave the TUI at 100% with nothing
            // on screen for its whole duration (67 s on the lab-pc repo).
            emit(ev, &RunEvent::Note(format!(
                "borg prune started — retention scan of {} (keep daily {}/{}/{} + keep-within 1d); can take a minute on big repos…",
                bc.repo.display(),
                bc.keep_daily,
                bc.keep_weekly,
                bc.keep_monthly
            )));
            match crate::borg::prune(
                &bc.repo,
                bc.keep_daily,
                bc.keep_weekly,
                bc.keep_monthly,
                &state.borg_pass,
                Some(ev),
            ) {
                Ok(true) => emit(
                    ev,
                    &RunEvent::Retained(format!(
                        "borg prune applied to {}: keep daily {}/weekly {}/monthly {} + keep-within 1d (same-day safety)",
                        bc.repo.display(),
                        bc.keep_daily,
                        bc.keep_weekly,
                        bc.keep_monthly
                    )),
                ),
                Ok(false) => emit(
                    ev,
                    &RunEvent::Retained(format!(
                        "borg pruning disabled (keep_daily/weekly/monthly all 0) — {} kept in full",
                        bc.repo.display()
                    )),
                ),
                Err(e) => emit(
                    ev,
                    &RunEvent::Note(format!(
                        "[!] borg prune FAILED (archives kept, retention NOT applied): {e:#}"
                    )),
                ),
            }
        }
    }

    // ---- streams retention -------------------------------------------------
    if let Some(keep) = profile.retention.keep {
        if let Some(msg) = prune_old(plan, keep) {
            emit(ev, &RunEvent::Retained(msg));
        }
    }

    // ---- unmount what we mounted ---------------------------------------------
    if let Some(_w) = mounted {
        let _ = std::process::Command::new("umount").arg(&mp).output();
        emit(ev, &RunEvent::Note(format!("unmounted {}", mp.display())));
    }

    if state.borg_bootstrapped {
        // Re-emit the safety notice at the end, where it is most visible.
        emit(ev, &RunEvent::Note("[!] this run generated a NEW borg passphrase — see the notice above; the old one (if any) no longer exists".to_string()));
    }

    emit(ev, &RunEvent::Done);

    if state.any_fail {
        if manifest.complete {
            bail!(
                "some methods failed — every source still has a successful method \
                 (see log; the manifest's per-method entries mark the failures)"
            );
        }
        bail!(
            "one or more sources have no successful method — manifest marked \
             incomplete (see log)"
        );
    }
    Ok(())
}

/// One source's preflight result: the nested btrfs send targets (reused by
/// the send loop — one discovery, one selection). The finite total estimate
/// (keel #9) is emitted as a SourceTotal EVENT, not carried here — the run
/// loop only needs the nested targets from the cache.
pub(crate) struct SourcePreflight {
    pub(crate) nested_targets: Vec<crate::subvol::SendTargetResolved>,
    /// Kyo 2026-12-21 (space safety net): this source's upfront size
    /// estimate (the `SourceTotal` the sizing pass emitted) — the per-source
    /// and run-total space warnings compare against it. None = nothing to
    /// size (kind source without a tree).
    pub(crate) total: Option<u64>,
}

/// Pure space-warning decision (Kyo, 2026-12-21 — unit-testable without a
/// small filesystem): `Some(msg)` when the size estimate exceeds the known
/// free destination space. `None` when either side is unknown (nothing to
/// compare) or the estimate fits. SOFT by design: borg's stored bytes sit
/// well below the raw estimate (dedup + compression), so exceeding the
/// estimate does NOT prove ENOSPC — this warns, it never bails.
pub(crate) fn space_warning(estimate: Option<u64>, free: Option<u64>) -> Option<String> {
    let (est, fr) = (estimate?, free?);
    if est > fr {
        Some(format!(
            "size estimate ({}) exceeds free destination space ({}) — the run may fail with ENOSPC",
            engine::human(est),
            engine::human(fr)
        ))
    } else {
        None
    }
}

/// Upfront sizing pass (field-test 2026-12-17 Bug#1): estimate EVERY source
/// × method BEFORE the first capture, so the RUN TOTAL bar shows the whole
/// run's estimate from the start. Emits one `Sizing` event per source (UI
/// feedback — the tree walks can take a while) AND every source's
/// `SourceTotal` — the run-total denominator is complete before the first
/// byte moves. Per-source preflight then REUSES these results (no re-walk,
/// no re-emit).
fn size_all_sources(
    plan: &Plan,
    profile: &Profile,
    ev: &EventArc,
) -> BTreeMap<usize, SourcePreflight> {
    let n = plan.items.len();
    let mut out: BTreeMap<usize, SourcePreflight> = BTreeMap::new();
    let mut done = 0usize;
    for it in &plan.items {
        done += 1;
        // Tree sources estimate from their live tree (the snapshot the run
        // will capture is CoW — identical content). Kind sources (pg_dump
        // etc.) have no tree — nothing to size upfront (their capture dir
        // does not exist yet); they stay count-up.
        let pf = match &it.tree {
            Some(tree) => source_preflight(it, plan, profile, tree, ev),
            None => {
                let pf = SourcePreflight {
                    nested_targets: Vec::new(),
                    total: None,
                };
                emit(ev, &RunEvent::SourceTotal { idx: it.idx, total: None });
                pf
            }
        };
        out.insert(it.idx, pf);
        emit(ev, &RunEvent::Sizing { done, total: n });
    }
    out
}

/// Preflight (keel #9): nested send targets + the finite per-source total.
///
/// Both computed ONCE per source, before any stream starts: the per-source
/// bar AND the run-total bar weight this source by the bytes its engines
/// will actually move. The Btrfs arm of `run_methods` reuses the same
/// target plan (one discovery, one selection). Emits SourceTotal.
fn source_preflight(
    it: &PlanItem,
    plan: &Plan,
    profile: &Profile,
    src: &Path,
    ev: &EventArc,
) -> SourcePreflight {
    let has_btrfs = it.methods.iter().any(|m| m.kind == MethodKind::Btrfs);
    let nested_targets: Vec<crate::subvol::SendTargetResolved> = if has_btrfs {
        let nested_plan: Vec<crate::subvol::SendTargetResolved> =
            match &it.spec {
                SourceSpec::Tree { subvolumes, per, .. } => {
                    // #12: every OTHER tree source's path counts as
                    // coverage — its base stream owns that tree.
                    let covered_by: Vec<String> = plan
                        .items
                        .iter()
                        .filter(|o| o.idx != it.idx)
                        .filter_map(|o| {
                            o.tree.as_ref().map(|p| p.display().to_string())
                        })
                        .collect();
                    nested_send_targets(
                        &it
                            .tree
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default(),
                        subvolumes,
                        per,
                        profile.engines.zstd_level,
                        &it.category,
                        &it.name,
                        &covered_by,
                    )
                }
                _ => Vec::new(),
            };
        // Swap-aware exclusion (#8b): btrfs refuses CoW snapshots
        // of subvolumes whose own tree holds an active swapfile (EBUSY
        // "Text file busy" — bedroom-PC `/swap`). Such targets are
        // skipped with a loud note instead of killing the run; they are
        // filtered before the estimate block so the progress total
        // matches what will stream.
        let active_swap = crate::swap::active();
        if active_swap.is_empty() {
            nested_plan
        } else {
            let (keep, skipped): (Vec<_>, Vec<_>) = nested_plan
                .into_iter()
                .partition(|t| !crate::swap::blocks_snapshot(&t.abs_path, &active_swap));
            for t in &skipped {
                emit(
                    ev,
                    &RunEvent::Note(format!(
                        "skipping {} — its tree holds active swap (snapshot would fail with EBUSY); swapoff it first if it must be backed up",
                        t.abs_path
                    )),
                );
            }
            keep
        }
    } else {
        Vec::new()
    };

    // ---- finite total for the bars (keel #9) ---------------------------
    // ONE SourceTotal per source, before any stream starts: the sum of
    // the per-method estimates, so a source with several packaging
    // methods is weighted by the bytes ALL of them will stream (btrfs +
    // tar + borg = all three; P9-B: borg got its denominator in
    // commit 2c51c5c — it streams original_size, and the estimate
    // mirrors what borg will process).
    //
    // SNAPSHOT-EQUIVALENT EXCLUSION BASE (field-test Bug 20a7115:2):
    // the engines image the CoW SNAPSHOT (`Capture::Tree::read_from`),
    // in which every mount point under the tree is an EMPTY directory —
    // /proc, /sys, /dev, /run, the destination mount, nested subvol
    // mounts, bind mounts. Every estimate walk must skip exactly those,
    // or the denominator carries bytes no stream will ever move: the old
    // live-tree walk (xdev:false, no excludes) swept /proc/kcore's
    // 128 TiB st_size into `/`'s squashfs/tar/borg totals — every bar
    // pinned at ~0%, ETA in the hundreds of hours, run TOTAL frozen.
    // xdev stays as the second line of defence (unmounted nested
    // subvolumes); mount_points_under catches bind mounts (same st_dev).
    // The btrfs arm below builds its own SUPERSET (nested targets +
    // other sources + mounts) — it was already correct.
    let snap_excl: Vec<std::path::PathBuf> = crate::estimate::mount_points_under(src);
    // KEEL_DEBUG_SIZING: per-method estimate dump on stderr (diagnostics for
    // the inflated-denominator field report). stderr only — the
    // --json-events stdout stream stays clean; unset in normal runs.
    let dbg = std::env::var_os("KEEL_DEBUG_SIZING").is_some();
    if dbg {
        eprintln!(
            "[keel-sizing] source {} src={} excludes={:?} snap_excl={:?}",
            it.name,
            src.display(),
            it.excludes,
            snap_excl
        );
    }
    let mut est: u64 = 0;
    if has_btrfs {
        // Deterministic exclusion set (keel #10): the tree walk must
        // never count bytes its own streams don't own. Nested
        // subvolumes get their own send streams (counted below), other
        // tree sources own their trees (#12 coverage), and every live
        // mount point under the source tree is someone else's
        // filesystem. The old st_dev-only xdev check was kernel
        // behaviour, not a guarantee — bedroom-PC's rootfs estimate
        // swept nested subvolumes in and the bar stalled at a fraction
        // of the real total. st_dev stays as a second line of defence
        // (unmounted subvolumes).
        let mut excl: Vec<std::path::PathBuf> = Vec::new();
        for t in &nested_targets {
            excl.push(std::path::PathBuf::from(&t.abs_path));
        }
        for o in &plan.items {
            if o.idx != it.idx {
                if let Some(t) = &o.tree {
                    excl.push(t.clone());
                }
            }
        }
        if let Some(tree) = &it.tree {
            excl.extend(crate::estimate::mount_points_under(tree));
        }
        // OnDisk basis: btrfs send streams extents, not logical size —
        // holes and fs-level compression must not inflate the
        // denominator (hardlinks deduped).
        let opts = crate::estimate::EstimateOpts {
            exclude: &excl,
            basis: crate::estimate::SizeBasis::OnDisk,
            xdev: true,
        };
        if dbg {
            eprintln!("[keel-sizing]   btrfs excl={excl:?}");
        }
        if let Some(tree) = &it.tree {
            let v = crate::estimate::estimate_tree_bytes_with(tree, &opts);
            if dbg {
                eprintln!("[keel-sizing]   btrfs tree={} est={v}", tree.display());
            }
            est += v;
        }
        for t in &nested_targets {
            let v = crate::estimate::estimate_tree_bytes_with(
                std::path::Path::new(&t.abs_path),
                &opts,
            );
            if dbg {
                eprintln!("[keel-sizing]   btrfs nested={} est={v}", t.abs_path);
            }
            est += v;
        }
    }
    if it.methods.iter().any(|m| m.kind == MethodKind::Tar) {
        // The tar archive layout, calibrated byte-exact against GNU
        // tar 1.35 (headers + 512-rounded data + 10240 block padding,
        // hardlinks once, sparse files at full size — tar to a pipe
        // doesn't detect them). Walks what tar reads: the SNAPSHOT
        // (mount points are empty dirs there → snap_excl), with the
        // profile's tar excludes applied.
        let v = crate::estimate::estimate_tar_bytes(src, &it.excludes, &snap_excl);
        if dbg {
            eprintln!("[keel-sizing]   tar est={v}");
        }
        est += v;
    }
    if it.methods.iter().any(|m| m.kind == MethodKind::Squashfs) {
        // Matches the engine's `du -sb` raw estimate: apparent sizes,
        // hardlinks deduped. The engine's du (and mksquashfs) run on
        // the SNAPSHOT — mount points are empty dirs there — so the
        // walk skips them all (snap_excl + xdev), NOT crossing mounts
        // like the old live-tree walk did (field-test Bug 20a7115:2).
        // Live-tree sources (non-btrfs: no snapshot) get the same gate
        // INSIDE the engine now — `submount_excludes` + `du --exclude`
        // (field round 4: mksquashfs imaged the mounted ESP under /boot).
        // Profile excludes are NOT pruned: du -sb counts excluded files
        // too, so denominator and numerator stay on the same basis
        // (mksquashfs prunes them from its work total — a small
        // documented drift; the bar clamps).
        let v = crate::estimate::estimate_tree_bytes_with(
            src,
            &crate::estimate::EstimateOpts {
                exclude: &snap_excl,
                basis: crate::estimate::SizeBasis::Apparent,
                xdev: true,
            },
        );
        if dbg {
            eprintln!("[keel-sizing]   squashfs est={v}");
        }
        est += v;
    }
    if it.methods.iter().any(|m| m.kind == MethodKind::Borg) {
        // P9-B: borg's denominator. Unlike the squashfs/du basis, borg
        // PRUNES its excludes — the estimate prunes them too (the
        // `**/name` ladder matches at any depth through both the
        // member-relative and the absolute path form). Snapshot basis
        // too: snap_excl skips the mount points (empty dirs in the
        // snapshot borg walks).
        let v = crate::estimate::estimate_borg_bytes(src, &it.excludes, &snap_excl);
        if dbg {
            eprintln!("[keel-sizing]   borg est={v}");
        }
        est += v;
    }
    if dbg {
        eprintln!("[keel-sizing]   TOTAL source {} = {est}", it.name);
    }
    let total = if est > 0 { Some(est) } else { None };
    emit(ev, &RunEvent::SourceTotal { idx: it.idx, total });
    SourcePreflight { nested_targets, total }
}

#[cfg(test)]
mod tests {
    use super::space_warning;

    /// Kyo 2026-12-21 (space safety net): the soft warning fires only when
    /// BOTH sides are known and the estimate exceeds the free space — an
    /// unknown side (kind source, failed statvfs) never warns.
    #[test]
    fn space_warning_fires_only_on_known_overflow() {
        assert!(space_warning(Some(100), Some(50)).is_some());
        assert!(
            space_warning(Some(50), Some(50)).is_none(),
            "exact fit passes"
        );
        assert!(space_warning(Some(49), Some(50)).is_none());
        assert!(space_warning(None, Some(50)).is_none(), "unknown estimate skips");
        assert!(space_warning(Some(100), None).is_none(), "unknown free skips");
        assert!(space_warning(None, None).is_none());
        let msg = space_warning(Some(100), Some(50)).unwrap();
        assert!(msg.contains("ENOSPC"), "{msg}");
    }
}
