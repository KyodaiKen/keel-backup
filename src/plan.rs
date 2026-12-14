//! Run pipeline: destination handling → plan → engines → manifest → retention.
//!
//! Shared by the CLI (`keel run`) and the TUI (`keel`). Side effects only
//! happen after the destination is write-verified. `dry_run` verifies
//! everything (destination, plan, root) but writes no streams.
//!
//! Multi-method: each source declares its methods (e.g. `[btrfs, borg]`).
//! One consistent snapshot is taken per source and every method reads from
//! that same moment — the snapshot is deleted only after the last method has
//! finished (success or failure), per-source failures are isolated.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::detect::{euid, free_bytes, hostname, parse_size, which};
use crate::engine::{self, SnapGuard};
use crate::profile::{Destination, DestinationCandidate, Profile, SourceSpec};

/// Events emitted by the pipeline (CLI prints + bars, TUI renders).
/// Serde: the TUI's elevated run (#11) consumes `keel run --json-events`
/// as a child process and parses these back off stdout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RunEvent {
    /// Free-form info line.
    Note(String),
    /// Destination verdict.
    Destination(String),
    /// Day directory in use.
    DayDir(String),
    /// One source/method is starting.
    SourceStart {
        idx: usize,
        label: String,
        engine: String,
        out_rel: String,
    },
    /// Progress for a stream method: raw bytes streamed, compressed written.
    /// `raw` is CUMULATIVE across a source's streams (base + nested): each
    /// stream reports from 0, the pipeline adds the offset before emitting.
    Progress { idx: usize, raw: u64, written: u64 },
    /// Estimated total raw bytes for ALL streams of this source (base tree +
    /// nested subvolume streams + every packaging method). `None` → the bar
    /// stays count-up. Emitted ONCE per source, before the first stream
    /// starts. Feeds both the per-source bar and the run-total bar (keel
    /// #9): the run total weights each source by this estimate, so bigger
    /// tasks claim more of the bar.
    SourceTotal { idx: usize, total: Option<u64> },
    /// One method finished OK. Fires once PER stream — multi-subvolume
    /// sources emit it several times; the bar completes on SourceDone.
    SourceOk { idx: usize, engine: String, note: String },
    /// One source/method failed.
    SourceFail { idx: usize, err: String },
    /// Every stream of this source finished (ok or failed) — the progress
    /// bar for `idx` can complete now. `raw`/`written` are the bytes the
    /// source's OK streams actually moved (failed streams contribute 0):
    /// the run-total bar counts them toward its numerator (keel #9).
    SourceDone { idx: usize, raw: u64, written: u64 },
    /// Manifest file written.
    Manifest(String),
    /// Retention applied.
    Retained(String),
    /// Pipeline finished (success).
    Done,
}

/// Shared, thread-safe event sink (CLI handler / TUI state updater).
pub type EventArc = Arc<Mutex<dyn FnMut(&RunEvent) + Send>>;

/// Emit to the sink; a locked/hung UI must never wedge the backup.
pub fn emit(ev: &EventArc, e: &RunEvent) {
    if let Ok(mut f) = ev.lock() {
        f(e);
    }
}

/// One method for one source — a *packager*. Every source kind (trees,
/// pg_dump, podman_save, systemd_state, gpt, efi, creds) can use any subset
/// of these: the capture runs once, each method packages it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MethodKind {
    Btrfs,
    Borg,
    Tar,
    Squashfs,
    /// No packaging at all: the capture dir (plain files) IS the backup.
    /// Only meaningful for kind sources (gpt/efi/creds/…) whose capture is
    /// already a small, self-contained set of files.
    Plain,
}

#[derive(Debug, Clone)]
pub struct Method {
    pub kind: MethodKind,
    /// btrfs:    stream path relative to the day dir (`os/rootfs.zst`);
    /// tar:      archive relative to the day dir (`boot/boot.tar.zst`);
    /// squashfs: image relative to the day dir (`home/home.squashfs`);
    /// borg:     the archive name (no `::`).
    pub artifact: String,
}

#[derive(Debug, Clone)]
pub struct PlanItem {
    pub idx: usize,
    pub name: String,
    /// Display string (`/path`, `pg_dump database x`, `podman: img1, img2`, …).
    pub source: String,
    /// The tree path when the source is a tree (snapshot + tree engines read it);
    /// None for pg_dump / podman_save / systemd_state.
    pub tree: Option<PathBuf>,
    /// Exclude patterns (tree sources only).
    pub excludes: Vec<String>,
    /// The profile source spec (pg/podman params at run time).
    pub spec: SourceSpec,
    pub category: String,
    pub methods: Vec<Method>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub profile_path: PathBuf,
    pub profile_name: String,
    pub destination: String,
    pub day_dir: PathBuf,
    pub items: Vec<PlanItem>,
    /// Inactive sources (`active: false`, Kyo 2026-12-14): display-only
    /// entries for the TUI plan-tab checkbox. NOT validated, no methods,
    /// never run — `items` is exactly what a run backs up.
    pub skipped: Vec<PlanItem>,
}

/// Build the plan. No side effects (reads profile + /proc only).
/// Parse a source's `methods:` name list into method kinds.
/// Valid names are the four packagers — every source kind (trees included)
/// can use any of them: the capture runs once, each method packages it.
fn parse_methods(i: usize, methods: Option<&Vec<String>>, default: &[MethodKind]) -> Result<Vec<MethodKind>> {
    match methods {
        None => Ok(default.to_vec()),
        Some(names) => {
            if names.is_empty() {
                bail!("sources[{}]: `methods: []` would back this up with nothing", i);
            }
            names
                .iter()
                .map(|n| match n.trim() {
                    "btrfs" | "btrfs-send" => Ok(MethodKind::Btrfs),
                    "borg" => Ok(MethodKind::Borg),
                    "tar" | "tar-zstd" => Ok(MethodKind::Tar),
                    "squashfs" | "squash" => Ok(MethodKind::Squashfs),
                    "plain" => Ok(MethodKind::Plain),
                    other => bail!(
                        "sources[{}]: unknown method {other:?} (valid: btrfs, borg, tar, squashfs, plain)",
                        i
                    ),
                })
                .collect()
        }
    }
}

/// Display-only plan entry for an INACTIVE source (`active: false`): no
/// validation (the source may be broken while inactive — that is allowed),
/// no methods. The TUI plan tab shows it as an unchecked checkbox row; the
/// run never sees it (`items` carries only active sources).
fn inactive_item(i: usize, spec: &SourceSpec, category: String) -> PlanItem {
    let source = match spec {
        SourceSpec::Tree { path, .. } => path.display().to_string(),
        SourceSpec::PgDump { database, .. } => format!("pg_dump database {database}"),
        SourceSpec::PodmanSave { images, .. } => {
            if images.is_empty() {
                "podman commit".to_string()
            } else {
                format!("podman: {}", images.join(", "))
            }
        }
        SourceSpec::SystemdState { .. } => "systemd unit files (list-unit-files)".into(),
        SourceSpec::Gpt { device, .. } => match device {
            Some(d) => format!("GPT layout of {}", d.display()),
            None => "GPT layout (auto disk)".into(),
        },
        SourceSpec::Efi { .. } => "UEFI NVRAM boot variables (efibootmgr -v)".into(),
        SourceSpec::Creds { .. } => "credentials snapshot".into(),
    };
    let name = match spec.name() {
        Some(n) => n,
        None => match spec {
            SourceSpec::Tree { path, .. } => engine::name_for(path),
            SourceSpec::PgDump { database, .. } => format!("pg-{database}"),
            SourceSpec::Gpt { .. } => "gpt".into(),
            SourceSpec::Efi { .. } => "efi-nvram".into(),
            SourceSpec::Creds { .. } => "creds".into(),
            SourceSpec::SystemdState { .. } => "systemd-state".into(),
            SourceSpec::PodmanSave { .. } => "podman".into(),
        },
    };
    PlanItem {
        idx: i,
        name,
        source,
        tree: None,
        excludes: Vec::new(),
        spec: spec.clone(),
        category,
        methods: Vec::new(),
    }
}

/// Artifact path (relative to the day dir) for one packaging method. Identical
/// scheme for tree and non-tree sources so the day dir stays predictable.
fn method_artifact(kind: MethodKind, category: &str, name: &str) -> String {
    match kind {
        MethodKind::Btrfs => format!("{category}/{name}.zst"),
        MethodKind::Borg => crate::borg::archive_name(name),
        MethodKind::Tar => format!("{category}/{name}.tar.zst"),
        MethodKind::Squashfs => format!("{category}/{name}.squashfs"),
        // No artifact — the capture dir is the backup.
        MethodKind::Plain => String::new(),
    }
}

/// Binary/config preconditions for the resolved methods (tar needs tar+zstd,
/// squashfs needs mksquashfs, borg needs the config block + binary).
fn check_method_bins(i: usize, kind_list: &[MethodKind], borg_cfg: Option<&crate::profile::BorgMethod>) -> Result<()> {
    if kind_list.contains(&MethodKind::Tar) {
        if which("tar").is_none() {
            bail!("sources[{}]: method `tar` but no `tar` binary on PATH", i);
        }
        if which("zstd").is_none() {
            bail!("sources[{}]: method `tar` but no `zstd` binary on PATH", i);
        }
    }
    if kind_list.contains(&MethodKind::Squashfs) {
        if which("mksquashfs").is_none() {
            bail!(
                "sources[{}]: method `squashfs` but no `mksquashfs` binary on PATH (squashfs-tools)",
                i
            );
        }
    }
    if kind_list.contains(&MethodKind::Borg) {
        let bc = match borg_cfg {
            Some(bc) => bc,
            None => bail!(
                "sources[{}]: method `borg` but the profile has no `methods.borg` block \n(repo + passphrase_file are required)",
                i
            ),
        };
        if which("borg").is_none() {
            bail!("sources[{}]: method `borg` but no `borg` binary on PATH", i);
        }
        let _ = bc; // settings validated at run time
    }
    Ok(())
}

pub fn build_plan(profile_path: &Path, profile: &Profile) -> Result<Plan> {
    if profile.sources.is_empty() {
        bail!(
            "profile '{}' lists no sources — nothing to back up (add entries under `sources:`)",
            profile.name
        );
    }
    let host = hostname();
    let date = engine::date_local();
    let backups_dir = if profile.destination.backups_dir.is_empty() {
        "backups"
    } else {
        &profile.destination.backups_dir
    };
    let day_dir = profile
        .destination
        .mount_point
        .join(backups_dir)
        .join(&date)
        .join(&host);

    let borg_cfg = profile.methods.borg.as_ref();

    let mut items = Vec::new();
    let mut skipped = Vec::new();
    for (i, spec) in profile.sources.iter().enumerate() {
        let category = if spec.category().is_empty() {
            "extra".into()
        } else {
            spec.category()
        };
        // Inactive source (Kyo, 2026-12-14): display-only for the TUI's
        // checkbox — not validated, not planned, never run.
        if !spec.active() {
            skipped.push(inactive_item(i, spec, category));
            continue;
        }
        match spec {
            SourceSpec::Tree { path, methods, excludes, name, .. } => {
                if !path.is_absolute() {
                    bail!("sources[{}].path must be absolute (got {})", i, path.display());
                }
                if !path.exists() {
                    bail!("sources[{}].path does not exist: {}", i, path.display());
                }
                let fs = crate::detect::fs_type(path).unwrap_or_default();

                // Resolve this source's methods: any subset of the four
                // packagers. Defaults: subvolumes get the fast stream, other
                // trees a whole-tree archive.
                let kind_list = parse_methods(i, methods.as_ref(), if fs == "btrfs" {
                    &[MethodKind::Btrfs]
                } else {
                    &[MethodKind::Tar]
                })?;

                if kind_list.contains(&MethodKind::Plain) {
                    bail!(
                        "sources[{}]: method `plain` only makes sense for kind sources (gpt/efi/creds/…) \n\na tree's backup must be packaged: methods: [btrfs], [tar], [squashfs] and/or [borg]",
                        i
                    );
                }

                if kind_list.contains(&MethodKind::Btrfs) && fs != "btrfs" {
                    bail!(
                        "sources[{}]: {} is on '{fs}' — method `btrfs` needs a btrfs subvolume \n\nfor non-btrfs trees use methods: [tar], [borg] and/or [squashfs]",
                        i, path.display()
                    );
                }
                check_method_bins(i, &kind_list, borg_cfg)?;

                let name = name.clone().unwrap_or_else(|| engine::name_for(path));
                let methods_art: Vec<Method> = kind_list
                    .iter()
                    .map(|k| Method {
                        kind: *k,
                        artifact: method_artifact(*k, &category, &name),
                    })
                    .collect();

                items.push(PlanItem {
                    idx: i,
                    name,
                    source: path.display().to_string(),
                    tree: Some(path.clone()),
                    excludes: excludes.clone(),
                    spec: spec.clone(),
                    category,
                    methods: methods_art,
                });
            }
            SourceSpec::PgDump { database, host, methods, .. } => {
                if database.trim().is_empty() {
                    bail!("sources[{}]: pg_dump source needs a non-empty `database`", i);
                }
                if which("pg_dump").is_none() {
                    bail!(
                        "sources[{}]: pg_dump source but no `pg_dump` binary on PATH (postgresql client tools)",
                        i
                    );
                }
                let name = spec.name().unwrap_or_else(|| format!("pg-{database}"));
                items.push(PlanItem {
                    idx: i,
                    name: name.clone(),
                    source: format!(
                        "pg_dump database {}{}",
                        database,
                        host.as_ref().map(|h| format!(" (host {h})")).unwrap_or_default()
                    ),
                    tree: None,
                    excludes: Vec::new(),
                    spec: spec.clone(),
                    category: category.clone(),
                    methods: {
                        let kl = parse_methods(i, methods.as_ref(), &[MethodKind::Tar])?;
                        check_method_bins(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                });
            }
            SourceSpec::PodmanSave { images, commit, methods, .. } => {
                if images.is_empty() && commit.is_none() {
                    bail!(
                        "sources[{}]: podman_save source needs at least one `images:` entry or a `commit:`",
                        i
                    );
                }
                if which("podman").is_none() {
                    bail!("sources[{}]: podman_save source but no `podman` binary on PATH", i);
                }
                let name = spec.name().unwrap_or_else(|| "podman".into());
                items.push(PlanItem {
                    idx: i,
                    name: name.clone(),
                    source: format!(
                        "podman: {}{}",
                        images.join(", "),
                        commit
                            .as_ref()
                            .map(|c| format!(" (+ commit {} → {})", c.container, c.tag))
                            .unwrap_or_default()
                    ),
                    tree: None,
                    excludes: Vec::new(),
                    spec: spec.clone(),
                    category: category.clone(),
                    methods: {
                        let kl = parse_methods(i, methods.as_ref(), &[MethodKind::Tar])?;
                        check_method_bins(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                });
            }
            SourceSpec::SystemdState { methods, .. } => {
                if which("systemctl").is_none() {
                    bail!("sources[{}]: systemd_state source but no `systemctl` binary on PATH", i);
                }
                let name = spec.name().unwrap_or_else(|| "systemd-state".into());
                items.push(PlanItem {
                    idx: i,
                    name: name.clone(),
                    source: "systemd unit files (list-unit-files)".into(),
                    tree: None,
                    excludes: Vec::new(),
                    spec: spec.clone(),
                    category: category.clone(),
                    methods: {
                        let kl = parse_methods(i, methods.as_ref(), &[MethodKind::Tar])?;
                        check_method_bins(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                });
            }
            SourceSpec::Gpt { device, methods, .. } => {
                if which("sfdisk").is_none() {
                    bail!("sources[{}]: gpt source but no `sfdisk` binary on PATH (util-linux)", i);
                }
                // Resolve the disk: explicit device, else the one holding `/`.
                let disk = resolve_gpt_disk(i, device.as_deref())?;
                let name = spec.name().unwrap_or_else(|| format!("gpt-{disk}"));
                items.push(PlanItem {
                    idx: i,
                    name: name.clone(),
                    source: format!("GPT layout of /dev/{disk}"),
                    tree: None,
                    excludes: Vec::new(),
                    spec: spec.clone(),
                    category: category.clone(),
                    methods: {
                        let kl = parse_methods(i, methods.as_ref(), &[MethodKind::Plain])?;
                        check_method_bins(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                });
            }            SourceSpec::Efi { methods, .. } => {
                if which("efibootmgr").is_none() {
                    bail!("sources[{}]: efi source but no `efibootmgr` binary on PATH (efibootmgr package; on bare BIOS systems there is no NVRAM to capture)", i);
                }
                let name = spec.name().unwrap_or_else(|| "efi-nvram".into());
                items.push(PlanItem {
                    idx: i,
                    name: name.clone(),
                    source: "UEFI NVRAM boot variables (efibootmgr -v)".into(),
                    tree: None,
                    excludes: Vec::new(),
                    spec: spec.clone(),
                    category: category.clone(),
                    methods: {
                        let kl = parse_methods(i, methods.as_ref(), &[MethodKind::Plain])?;
                        check_method_bins(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                });
            }
            SourceSpec::Creds { include, methods, .. } => {
                let name = spec.name().unwrap_or_else(|| "creds".into());
                items.push(PlanItem {
                    idx: i,
                    name: name.clone(),
                    source: format!("credentials snapshot ({} include extra{})", include.len(), if include.len() == 1 { "" } else { "s" }),
                    tree: None,
                    excludes: Vec::new(),
                    spec: spec.clone(),
                    category: category.clone(),
                    methods: {
                        let kl = parse_methods(i, methods.as_ref(), &[MethodKind::Plain])?;
                        check_method_bins(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                });
            }
        }
    }

    Ok(Plan {
        profile_path: profile_path.to_path_buf(),
        profile_name: profile.name.clone(),
        destination: describe_destination(&profile.destination),
        day_dir,
        items,
        skipped,
    })
}

fn describe_destination(d: &Destination) -> String {
    let cands: Vec<String> = d
        .candidates
        .iter()
        .map(|c| match c {
            DestinationCandidate::Uuid { uuid } => format!("uuid {uuid}"),
            DestinationCandidate::Path { path } => format!("path {}", path.display()),
            DestinationCandidate::Device { device } => format!("device {}", device.display()),
            DestinationCandidate::Label { label } => format!("label {label}"),
        })
        .collect();
    format!(
        "{} → {}{}",
        if cands.is_empty() {
            "no candidates (using mount point as-is)".to_string()
        } else {
            cands.join(" | ")
        },
        d.mount_point.display(),
        d.min_free
            .as_deref()
            .map(|m| format!(" (min free {m})"))
            .unwrap_or_default()
    )
}

/// Resolve the GPT source's disk: explicit `device` from the profile, else
/// auto-detect the disk holding `/`. Shared by plan build and run dispatch.
fn resolve_gpt_disk(idx: usize, device: Option<&std::path::Path>) -> Result<String> {
    let disk = match device {
        Some(d) => crate::engine::disk_name(d.to_str().unwrap_or("")),
        None => crate::detect::disk_for_mountpoint("/").ok_or_else(|| {
            anyhow::anyhow!(
                "sources[{}]: could not auto-detect the disk holding / (mountinfo → /sys/dev/block failed) — set `device: /dev/…` explicitly",
                idx
            )
        })?,
    };
    if disk.is_empty() || !Path::new(&format!("/sys/block/{disk}")).is_dir() {
        bail!("sources[{}]: disk {disk:?} not found in /sys/block (wrong device name?)", idx);
    }
    Ok(disk)
}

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
enum Capture {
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
fn spec_kind(spec: &crate::profile::SourceSpec) -> &'static str {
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

pub fn run(plan: &Plan, profile: &Profile, ev: &EventArc, dry_run: bool) -> Result<()> {
    if euid() != 0 {
        bail!(
            "keel needs root (snapshots, mounting, umount) — re-run as: sudo keel run{}",
            if dry_run { " --dry-run" } else { "" }
        );
    }

    // Secrets from the locked-away env file, if configured. Values are never
    // logged; only key count and file path.
    if let Some(envf) = &profile.env_file {
        let p = expand_home(envf);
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
    let mounted = mount_destination(&profile.destination, ev)?;
    let mp = profile.destination.mount_point.clone();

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

    // ---- sources --------------------------------------------------------
    let mut manifest = crate::manifest::RunManifest::new(plan, profile);
    let mut any_fail = false;
    let mut any_borg_ok = false;
    let mut borg_pass = String::new();
    let mut borg_bootstrapped = false;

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
        let subvol = match &it.spec {
            SourceSpec::Tree { .. } =>
                crate::detect::subvol_of(std::path::Path::new(&it.source)),
            _ => None,
        };

        // ---- phase 1: capture (once, shared by all methods) -----------------
        // Tree source: the CoW snapshot of the subvolume is the capture; all
        // methods read from it (btrfs-send requires it).
        // Non-tree source: the capture engine runs once, writing its output
        // into a per-source capture dir inside the day dir. Each method then
        // packages that dir (tar / borg / squashfs / btrfs-send).
        let cap_res: Result<(Capture, &'static str), (&'static str, String)> = match &it.spec {
            SourceSpec::Tree { .. } => {
                let snap_res = it.tree.as_ref().map(|t| engine::snapshot(t));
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
                                        format!("{} → {}", c.container, c.tag),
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
        };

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
                any_fail = true;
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
                    source: it.source.clone(),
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

        // ---- preflight (keel #9): nested send targets + the finite total ----
        // Both computed ONCE per source, before any stream starts: the
        // per-source bar AND the run-total bar weight this source by the
        // bytes its engines will actually move. The Btrfs arm below reuses
        // the same target plan (one discovery, one selection).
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
            // Swap-aware exclusion (TODO #8b): btrfs refuses CoW snapshots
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
        // tar = both). borg has no byte signal (no on_progress, repo-side
        // dedup) → contributes 0; its chunk of the run-total bar stays
        // unfilled, honestly.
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
            if let Some(tree) = &it.tree {
                est += crate::estimate::estimate_tree_bytes_with(tree, &opts);
            }
            for t in &nested_targets {
                est += crate::estimate::estimate_tree_bytes_with(
                    std::path::Path::new(&t.abs_path),
                    &opts,
                );
            }
        }
        if it.methods.iter().any(|m| m.kind == MethodKind::Tar) {
            // The tar archive layout, calibrated byte-exact against GNU
            // tar 1.35 (headers + 512-rounded data + 10240 block padding,
            // hardlinks once, sparse files at full size — tar to a pipe
            // doesn't detect them). Walks what tar reads: the snapshot or
            // capture dir, with the profile's tar excludes applied.
            est += crate::estimate::estimate_tar_bytes(src, &it.excludes);
        }
        if it.methods.iter().any(|m| m.kind == MethodKind::Squashfs) {
            // Matches the engine's `du -sb` raw estimate: apparent sizes,
            // hardlinks deduped, mounts CROSSED (du -sb has no -x, and so
            // does mksquashfs), excludes NOT pruned — the engine's du
            // counts excluded files too, so denominator and numerator stay
            // on the same basis.
            est += crate::estimate::estimate_tree_bytes_with(
                src,
                &crate::estimate::EstimateOpts {
                    exclude: &[],
                    basis: crate::estimate::SizeBasis::Apparent,
                    xdev: false,
                },
            );
        }
        emit(ev, &RunEvent::SourceTotal {
            idx: it.idx,
            total: if est > 0 { Some(est) } else { None },
        });

        // Cumulative raw bytes across this source's streams — every method,
        // base + nested: each stream's on_progress reports from 0, the
        // pipeline adds the offset before emitting. Also the SourceDone
        // payload — the run-total bar's numerator (keel #9). Only OK streams
        // accumulate: failed work doesn't advance the bar.
        let mut src_raw_cum: u64 = 0;
        let mut src_written_cum: u64 = 0;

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
                                any_fail = true;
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
                                any_fail = true;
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
                    let name = it.name.clone();
                    let out_c = out.clone();
                    let res = (|| -> anyhow::Result<engine::SentStream> {
                        engine::send_stream(&engine::SendStreamConfig {
                            name: &name,
                            snapshot: &snap,
                            out: &out_c,
                            zstd_level: profile.engines.zstd_level,
                            zstd_threads: profile.engines.zstd_threads,
                            on_progress: &|raw, written| {
                                emit(ev, &RunEvent::Progress {
                                    idx: it.idx,
                                    raw: src_raw_cum + raw,
                                    written,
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
                            src_raw_cum += s.raw_bytes;
                            src_written_cum += s.size_bytes;
                            emit(
                                ev,
                                &RunEvent::SourceOk {
                                    idx: it.idx,
                                    engine: "btrfs-send".into(),
                                    note: format!(
                                        "{} raw → {} compressed ({})",
                                        engine::human(s.raw_bytes),
                                        engine::human(s.size_bytes),
                                        m.artifact
                                    ),
                                },
                            );
                        }
                        Err(e) => {
                            any_fail = true;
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
                            for t in &nested_targets {
                                let sub_snap =
                                    match engine::snapshot(std::path::Path::new(&t.abs_path)) {
                                        Ok(s) => {
                                            guard.add(s.clone());
                                            s
                                        }
                                        Err(e) => {
                                            any_fail = true;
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
                                let name = format!("{}--{}", it.name, t.name.replace('/', "_"));
                                let out_c = out.clone();
                                let zstd_level = t.zstd_level;
                                let res = (|| -> anyhow::Result<engine::SentStream> {
                                    engine::send_stream(&engine::SendStreamConfig {
                                        name: &name,
                                        snapshot: &sub_snap,
                                        out: &out_c,
                                        zstd_level,
                                        zstd_threads: profile.engines.zstd_threads,
                                        on_progress: &|raw, written| {
                                            emit(ev, &RunEvent::Progress {
                                                idx: it.idx,
                                                raw: src_raw_cum + raw,
                                                written,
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
                                        src_raw_cum += s.raw_bytes;
                                        src_written_cum += s.size_bytes;
                                        emit(
                                            ev,
                                            &RunEvent::SourceOk {
                                                idx: it.idx,
                                                engine: "btrfs-send".into(),
                                                note: format!(
                                                    "subvolume {}: {} raw → {} compressed ({})",
                                                    t.name,
                                                    engine::human(s.raw_bytes),
                                                    engine::human(s.size_bytes),
                                                    t.artifact
                                                ),
                                            },
                                        );
                                    }
                                    Err(e) => {
                                        any_fail = true;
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
                    let name = it.name.clone();
                    let out_c = out.clone();
                    let excludes: Vec<String> = it.excludes.clone();
                    let res = (|| -> anyhow::Result<engine::SentStream> {
                        engine::tar_stream(&engine::TarStreamConfig {
                            name: &name,
                            src,
                            excludes: &excludes,
                            out: &out_c,
                            zstd_level: profile.engines.zstd_level,
                            zstd_threads: profile.engines.zstd_threads,
                            on_progress: &|raw, written| {
                                emit(ev, &RunEvent::Progress {
                                    idx: it.idx,
                                    raw: src_raw_cum + raw,
                                    written,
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
                            src_raw_cum += s.raw_bytes;
                            src_written_cum += s.size_bytes;
                            emit(
                                ev,
                                &RunEvent::SourceOk {
                                    idx: it.idx,
                                    engine: "tar".into(),
                                    note: format!(
                                        "{} raw → {} compressed ({})",
                                        engine::human(s.raw_bytes),
                                        engine::human(s.size_bytes),
                                        m.artifact
                                    ),
                                },
                            );
                        }
                        Err(e) => {
                            any_fail = true;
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
                    match crate::borg::create(&cfg) {
                        Ok((pass, bootstrapped)) => {
                            any_borg_ok = true;
                            borg_pass = pass;
                            if bootstrapped {
                                borg_bootstrapped = true;
                                emit(
                                    ev,
                                    &RunEvent::Note(format!(
                                        "⚠ NEW borg passphrase generated at {} (0400) — it is the \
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
                                raw_bytes: None,
                                size_bytes: None,
                                archive: Some(m.artifact.clone()),
                                repo: Some(bc.repo.display().to_string()),
                                extra: base_extra.clone(),
                            });
                            emit(
                                ev,
                                &RunEvent::SourceOk {
                                    idx: it.idx,
                                    engine: "borg".into(),
                                    note: format!("archive {} in {}", m.artifact, bc.repo.display()),
                                },
                            );
                        }
                        Err(e) => {
                            any_fail = true;
                            m_entries.push(crate::manifest::MethodEntry {
                                engine: "borg".into(),
                                ok: false,
                                error: Some(format!("{e:#}")),
                                snapshot: src.display().to_string(),
                                stream_rel: None,
                                raw_bytes: None,
                                size_bytes: None,
                                archive: Some(m.artifact.clone()),
                                repo: Some(bc.repo.display().to_string()),
                                extra: base_extra.clone(),
                            });
                            emit(ev, &RunEvent::SourceFail { idx: it.idx, err: format!("{e:#}") });
                        }
                    }
                }
                MethodKind::Squashfs => {
                    let out = day.join(&m.artifact);
                    if let Some(parent) = out.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    emit(
                        ev,
                        &RunEvent::SourceStart {
                            idx: it.idx,
                            label: it.source.clone(),
                            engine: "squashfs".into(),
                            out_rel: m.artifact.clone(),
                        },
                    );
                    let name = it.name.clone();
                    let out_c = out.clone();
                    let ladders = engine::squashfs_excludes(&it.excludes);
                    let res = (|| -> anyhow::Result<engine::SentStream> {
                        engine::squashfs(&engine::SquashfsConfig {
                            name: &name,
                            src,
                            excludes: &ladders,
                            out: &out_c,
                            zstd_level: profile.engines.zstd_level,
                            on_progress: &|raw, written| {
                                emit(ev, &RunEvent::Progress {
                                    idx: it.idx,
                                    raw: src_raw_cum + raw,
                                    written,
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
                            src_raw_cum += s.raw_bytes;
                            src_written_cum += s.size_bytes;
                            emit(
                                ev,
                                &RunEvent::SourceOk {
                                    idx: it.idx,
                                    engine: "squashfs".into(),
                                    note: format!(
                                        "{} raw → {} imaged ({})",
                                        engine::human(s.raw_bytes),
                                        engine::human(s.size_bytes),
                                        m.artifact
                                    ),
                                },
                            );
                        }
                        Err(e) => {
                            any_fail = true;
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

        // All methods for this source are done (ok or failed): tell the UI
        // the bar may complete now — with the ACTUAL bytes moved (keel #9:
        // the run-total bar's numerator), then release the shared snapshots
        // (or the guard's Drop will on panic).
        emit(ev, &RunEvent::SourceDone {
            idx: it.idx,
            raw: src_raw_cum,
            written: src_written_cum,
        });
        guard.consume();
        drop(guard);

        seal_artifacts(&day, &m_entries, ev);

        manifest.entries.push(crate::manifest::SourceEntry {
            name: it.name.clone(),
            source: it.source.clone(),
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
            any_fail = true;
            emit(ev, &RunEvent::Note(format!("⚠ RESTORE.sh FAILED: {e}")));
        }
    }

    // ---- borg retention (whole shared repo, once per run) ----------------
    if any_borg_ok {
        if let Some(bc) = &profile.methods.borg {
            match crate::borg::prune(
                &bc.repo,
                bc.keep_daily,
                bc.keep_weekly,
                bc.keep_monthly,
                &borg_pass,
            ) {
                Ok(true) => emit(
                    ev,
                    &RunEvent::Retained(format!(
                        "borg prune applied to {}: keep daily {}/weekly {}/monthly {}",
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
                        "⚠ borg prune FAILED (archives kept, retention NOT applied): {e:#}"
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

    if borg_bootstrapped {
        // Re-emit the safety notice at the end, where it is most visible.
        emit(ev, &RunEvent::Note("⚠ this run generated a NEW borg passphrase — see the notice above; the old one (if any) no longer exists".to_string()));
    }

    emit(ev, &RunEvent::Done);

    if any_fail {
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

/// Generate RESTORE.sh for a finished day dir. Part of the backup session:
/// a dead machine cannot run `keel restore`, so the offline script is made
/// while the source still works. #15 (2026-12-13): the gate was relaxed — a
/// partial run (some source without a successful method) still gets its
/// RESTORE.sh, but with a loud PARTIAL banner at the top; refusing to write
/// it stranded the user with a dead machine and no offline path at all.
/// Ok(true) = written, Ok(false) = skipped (legitimately: a profile without
/// a bare-metal gpt source — e.g. borg-only offsite, where there is nothing
/// to restore offline), Err = generation/write failed (run marked failed).
fn write_restore_script(day: &Path, complete: bool, has_gpt: bool, failed: &[String], ev: &EventArc) -> Result<bool, String> {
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

fn engine_label(k: MethodKind) -> String {
    match k {
        MethodKind::Btrfs => "btrfs-send".into(),
        MethodKind::Borg => "borg".into(),
        MethodKind::Tar => "tar".into(),
        MethodKind::Squashfs => "squashfs".into(),
        MethodKind::Plain => "plain".into(),
    }
}

fn describe_method(m: &Method, profile: &Profile) -> String {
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

fn expand_home(p: &Path) -> PathBuf {
    if let Some(rest) = p.to_str().and_then(|s| s.strip_prefix("~/")) {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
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
fn nested_send_targets(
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
fn mount_destination(dest: &Destination, ev: &EventArc) -> Result<Option<()>> {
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
fn sudo_owner() -> Option<(u32, u32)> {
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
fn seal_artifacts(day: &Path, entries: &[crate::manifest::MethodEntry], ev: &EventArc) {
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
fn sh(args: &[String]) -> Result<String, String> {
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
fn prune_old(plan: &Plan, keep: u32) -> Option<String> {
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
mod skip_tests {
    use super::*;

    /// Inactive sources (Kyo, 2026-12-14) are skipped in build_plan: they
    /// land in `plan.skipped` display-only and are never validated — an
    /// inactive source with a nonexistent path must NOT bail the whole plan.
    #[test]
    fn build_plan_skips_inactive_sources_without_validation() {
        let dir = std::env::temp_dir().join(format!("keel-plan-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let prof_yaml = format!(
            "name: skiptest\ndestination:\n  mount_point: {}\nsources:\n  - path: /\n    name: root\n  - path: /definitely/not/here\n    name: ghost\n    active: false\n",
            dir.display()
        );
        let pp = dir.join("profile.yaml");
        std::fs::write(&pp, &prof_yaml).unwrap();
        let prof: Profile = serde_yaml::from_str(&prof_yaml).unwrap();

        let plan = build_plan(&pp, &prof).expect("inactive source must not bail the plan");
        assert_eq!(plan.items.len(), 1, "only the active source is planned");
        assert_eq!(plan.items[0].idx, 0);
        assert_eq!(plan.skipped.len(), 1, "the inactive one is skipped");
        assert_eq!(plan.skipped[0].idx, 1);
        assert_eq!(plan.skipped[0].name, "ghost");
        assert!(plan.skipped[0].methods.is_empty(), "skipped items carry no methods");

        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod seal_tests {
    use super::*;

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
}
