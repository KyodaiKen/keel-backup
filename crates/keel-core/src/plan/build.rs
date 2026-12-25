//! Plan building: parse `methods:` lists, validate destination and
//! binaries, assemble the Plan. No side effects (reads profile + /proc only).

use std::path::Path;

use anyhow::{bail, Result};

use crate::detect::which;
use crate::engine;
use crate::profile::{Destination, DestinationCandidate, Profile, SourceSpec};

use super::support::day_dir_for;
use super::types::{Method, MethodKind, Plan, PlanItem};

/// Build the plan. No side effects (reads profile + /proc only).
/// Parse a source's `methods:` name list into method kinds.
/// Valid names are the four packagers — every source kind (trees included)
/// can use any of them: the capture runs once, each method packages it.
/// Default methods for a tree source (no `methods:` in the profile).
/// Kyo 2026-12-19: btrfs subvolumes default to **squashfs when the machine
/// has mksquashfs installed** — the packagers honour cache excludes while
/// btrfs-send silently ignores them (the P10b warning class). Fall back to
/// btrfs-send when the binary is missing (the fresh-CachyOS case); a missing
/// binary then fails the method at RUN time in isolation (push_bin_fail).
/// Non-btrfs trees keep the whole-tree tar default.
fn default_tree_methods(fs: &str, mksquashfs_on_path: bool) -> &'static [MethodKind] {
    if fs == "btrfs" {
        if mksquashfs_on_path {
            &[MethodKind::Squashfs]
        } else {
            &[MethodKind::Btrfs]
        }
    } else {
        &[MethodKind::Tar]
    }
}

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

/// P10b (Kyo, 2026-12-15): exclude patterns that will NOT take effect for
/// a source's selected methods. Pure function — every display surface
/// (TUI plan tab, `keel plan`, the `keel run` banner) calls this, so the
/// wording stays in one place.
///
/// Cases:
/// 1. `btrfs` streams whole subvolumes: ALL excludes are ignored for it
///    (they still apply when tar/borg/squashfs are selected alongside).
/// 2. borg-only `re:`/`sh:` patterns: tar/squashfs treat them as literal
///    globs and match nothing (only borg understands them).
/// 3. bare simple names (`cache`, `.cache`): borg matches patterns against
///    the FULL path, so a bare name matches nothing there — the portable
///    form is `**/name` (tar honours bare names via basename matching,
///    squashfs ladders them, so those methods are fine).
pub fn exclude_warnings(excludes: &[String], methods: &[Method]) -> Vec<String> {
    let mut w = Vec::new();
    if excludes.is_empty() || methods.is_empty() {
        return w;
    }
    let n = excludes.len();
    // Case 1: btrfs ignores excludes entirely.
    let has_btrfs = methods.iter().any(|m| m.kind == MethodKind::Btrfs);
    let has_other = methods.iter().any(|m| m.kind != MethodKind::Btrfs);
    if has_btrfs {
        w.push(if has_other {
            format!(
                "{n} exclude pattern(s) ignored by btrfs-send (streams whole subvolumes) — they still apply to the other methods"
            )
        } else {
            format!(
                "ALL {n} exclude pattern(s) ignored — btrfs-send streams the whole subvolume and is the only method"
            )
        });
    }
    // Case 2: borg-only regex/shell patterns under tar/squashfs.
    let borg_only: Vec<&str> = excludes
        .iter()
        .map(|s| s.as_str())
        .filter(|s| s.starts_with("re:") || s.starts_with("sh:"))
        .collect();
    if !borg_only.is_empty() {
        for m in methods {
            let tag = match m.kind {
                MethodKind::Tar => "tar",
                MethodKind::Squashfs => "squashfs",
                _ => continue,
            };
            w.push(format!(
                "{tag}: borg-only exclude pattern(s) {borg_only:?} are treated as literal globs — they match nothing under {tag}"
            ));
        }
    }
    // Case 3: bare simple names under borg (need the `**/` portable form).
    let has_borg = methods.iter().any(|m| m.kind == MethodKind::Borg);
    if has_borg {
        let bare: Vec<&str> = excludes
            .iter()
            .map(|s| s.as_str())
            .filter(|s| {
                !s.starts_with("**/")
                    && !s.starts_with("re:")
                    && !s.starts_with("sh:")
                    && !s.contains('*')
                    && !s.contains('?')
                    && !s.contains('[')
            })
            .collect();
        if !bare.is_empty() {
            w.push(format!(
                "borg: bare exclude pattern(s) {bare:?} match nothing — borg matches the FULL path; use the `**/name` form (tar/squashfs are fine as-is)"
            ));
        }
    }
    w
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
        manifest_source: None,
        manifest_subvol: None,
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

/// Profile-level precondition for the resolved methods: the borg CONFIG
/// block (repo + passphrase_file). Binary presence (tar/zstd/mksquashfs/
/// borg) is deliberately NOT checked here anymore — a missing packager
/// fails its METHOD at run time, isolated like any other method error
/// (see `push_bin_fail` in plan/methods.rs), so a profile stays
/// loadable/editable/plannable on machines that lack one tool
/// (Kyo 2026-12-18, lab-pc: CachyOS ships no mksquashfs — the whole
/// profile was un-plan-able because of one method token).
fn check_method_cfg(i: usize, kind_list: &[MethodKind], borg_cfg: Option<&crate::profile::BorgMethod>) -> Result<()> {
    if kind_list.contains(&MethodKind::Borg) && borg_cfg.is_none() {
        bail!(
            "sources[{}]: method `borg` but the profile has no `methods.borg` block \n\
             (repo + passphrase_file are required)\n\
             TUI: press `e` (settings editor) — the borg fields appear once a source \n\
             selects borg; set repo + passphrase_file there, then save. \n\
             As YAML: add a `methods.borg` block with `repo` + `passphrase_file`.",
            i
        );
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
    // Single source of truth (support::day_dir_for) — `plan::run`
    // recomputes it AFTER mount_destination may have adopted a different
    // mount point (UX1 fix, 2026-12-22).
    let day_dir = day_dir_for(&profile.destination);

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
                // packagers. Defaults see `default_tree_methods`.
                let kind_list = parse_methods(
                    i,
                    methods.as_ref(),
                    default_tree_methods(&fs, which("mksquashfs").is_some()),
                )?;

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
                check_method_cfg(i, &kind_list, borg_cfg)?;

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
                    manifest_source: None,
                    manifest_subvol: None,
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
                        check_method_cfg(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                    manifest_source: None,
                    manifest_subvol: None,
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
                        check_method_cfg(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                    manifest_source: None,
                    manifest_subvol: None,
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
                        check_method_cfg(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                    manifest_source: None,
                    manifest_subvol: None,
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
                        check_method_cfg(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                    manifest_source: None,
                    manifest_subvol: None,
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
                        check_method_cfg(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                    manifest_source: None,
                    manifest_subvol: None,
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
                        check_method_cfg(i, &kl, borg_cfg)?;
                        kl.into_iter()
                            .map(|k| Method {
                                kind: k,
                                artifact: method_artifact(k, &category, &name),
                            })
                            .collect()
                    },
                    manifest_source: None,
                    manifest_subvol: None,
                });
            }
        }
    }

    // B3 (Kyo 2026-12-23 offline field test): a profile saved AFTER an
    // offline remap carries the /mnt/keel-offline-* paths — every rebuild
    // from it lost the manifest identity (only the picker's remap step set
    // it), so the manifest said `source: /mnt/keel-offline-…/@` and
    // RESTORE.sh failed with "no restorable OS capture". Stamp the
    // identity for ANY tree under an offline mount, right here — every
    // build path (TUI load/edit/rebuild, CLI run) produces the LIVE-path
    // manifest.
    stamp_offline_manifest_identity(&mut items);

    Ok(Plan {
        profile_path: profile_path.to_path_buf(),
        profile_name: profile.name.clone(),
        destination: describe_destination(&profile.destination),
        day_dir,
        items,
        skipped,
    })
}

/// B3: `/mnt/keel-offline-<disk>` when the path sits under such a mount
/// point (the offline picker's convention), None otherwise.
fn offline_mount_prefix(path: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let mut it = path.components();
    // Absolute paths start with RootDir — skip it; relative paths are
    // rejected outright (tree sources must be absolute).
    match it.next() {
        Some(Component::RootDir) => {}
        _ => return None,
    }
    if it.next()? != Component::Normal(std::ffi::OsStr::new("mnt")) {
        return None;
    }
    let Component::Normal(name) = it.next()? else {
        return None;
    };
    let name = name.to_string_lossy();
    let disk = name.strip_prefix("keel-offline-")?;
    if disk.is_empty() {
        return None;
    }
    Some(std::path::Path::new("/mnt").join(format!("keel-offline-{disk}")))
}

/// B3: the default subvolume's name — in a top-level view the default
/// subvolume is the one carrying the system's `/etc` (its `etc/fstab` is
/// also what `offline_fstab_map_at` reads). None when nothing has an
/// etc/fstab (the heuristic naming takes over).
fn discover_default_subvol(mp: &std::path::Path) -> Option<String> {
    for e in std::fs::read_dir(mp).ok()?.flatten() {
        let p = e.path();
        if p.is_dir() && p.join("etc").join("fstab").is_file() {
            if let Some(n) = p.file_name() {
                return Some(n.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// B3: stamp the manifest identity for every tree source under a
/// `/mnt/keel-offline-*` mount — the manifest's `source:` must be the
/// LIVE path (RESTORE.sh keys on "/" for the OS; the restore side places
/// by path), while the capture reads the offline mount. Items that
/// already carry an identity (the picker's remap step applies the same
/// derivation from the mount-time values) are left alone.
fn stamp_offline_manifest_identity(items: &mut [crate::plan::PlanItem]) {
    for it in items.iter_mut() {
        if it.manifest_source.is_some() {
            continue;
        }
        let Some(tree) = it.tree.as_deref() else { continue };
        let Some(mp) = offline_mount_prefix(tree) else { continue };
        let Ok(rel) = tree.strip_prefix(&mp) else { continue };
        let rel = rel.to_string_lossy().trim_start_matches('/').to_string();
        let top_level = crate::detect::mounted_subvolid(&mp).as_deref() == Some("5");
        // The default subvolume is the one carrying /etc — in a top-level
        // view it is the only directory with an etc/fstab. Plain view: the
        // mount IS the default subvolume (rel paths sit inside it).
        let root_subvol = if top_level {
            discover_default_subvol(&mp)
        } else {
            None
        };
        let map = crate::suggest::offline_fstab_map_at(&mp, root_subvol.as_deref());
        it.manifest_source = Some(if rel.is_empty() {
            "/".to_string()
        } else {
            crate::suggest::offline_live_path(&rel, root_subvol.as_deref(), &map, top_level)
        });
        it.manifest_subvol = if rel.is_empty() {
            // The mount itself is the root: its subvolume is the default.
            // None → run resolves the mount's `subvol=` option (findmnt).
            root_subvol
        } else {
            // Subvolume root under the mount → its filesystem-top name
            // ("@home", "@/var/lib/portables" → "@var/lib/portables").
            crate::detect::subvol_path_from_top(tree)
        };
    }
}

pub(crate) fn describe_destination(d: &Destination) -> String {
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
    // ASCII arrow: this description travels in the `destination ready`
    // Destination event into the TUI log (Kyo 2026-12-21: no ambiguous-
    // width glyphs in TUI-rendered strings).
    format!(
        "{} -> {}{}",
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
pub(crate) fn resolve_gpt_disk(idx: usize, device: Option<&std::path::Path>) -> Result<String> {
    let disk = match device {
        Some(d) => crate::engine::disk_name(d.to_str().unwrap_or("")),
        None => crate::detect::disk_for_mountpoint("/").ok_or_else(|| {
            anyhow::anyhow!(
                "sources[{}]: could not auto-detect the disk holding / (mountinfo -> /sys/dev/block failed) — set `device: /dev/…` explicitly",
                idx
            )
        })?,
    };
    if disk.is_empty() || !Path::new(&format!("/sys/block/{disk}")).is_dir() {
        // Kyo 2026-12-22 field report: on a LIVE USB, "/" is the live
        // media's own root — a pseudo device (Fedora-family live media
        // report a made-up name like "LiveOS_roots" in mountinfo), so the
        // GPT auto-detect resolves to a name that is not a disk. Name the
        // situation instead of leaving the user guessing at "wrong device
        // name?".
        let live = crate::detect::live_media_marker();
        bail!(
            "sources[{}]: disk {disk:?} not found in /sys/block (wrong device name?){}",
            idx,
            live
                .map(|m| format!(
                    " — live media ({m}): auto-detect resolved / to the live root's pseudo-device; mount an offline source so the plan re-seeds against the real disk, or set the GPT source's `device:` explicitly"
                ))
                .unwrap_or_default()
        );
    }
    Ok(disk)
}

#[cfg(test)]
mod tests {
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

    /// Default-method selection (Kyo 2026-12-19 ②): btrfs → squashfs when
    /// mksquashfs is installed, btrfs-send fallback otherwise; other fs → tar.
    #[test]
    fn default_tree_methods_kyo_decision() {
        assert_eq!(default_tree_methods("btrfs", true), &[MethodKind::Squashfs]);
        assert_eq!(default_tree_methods("btrfs", false), &[MethodKind::Btrfs]);
        assert_eq!(default_tree_methods("ext4", true), &[MethodKind::Tar]);
        assert_eq!(default_tree_methods("vfat", false), &[MethodKind::Tar]);
    }

    /// P10b: the three ignore-cases (btrfs / borg-only patterns / bare
    /// names under borg) + the clean case.
    #[test]
    fn exclude_warnings_cases() {
        let m = |k: MethodKind| Method { kind: k, artifact: String::new() };
        // No excludes (or no methods) → nothing.
        assert!(exclude_warnings(&[], &[m(MethodKind::Btrfs)]).is_empty());
        assert!(exclude_warnings(&["**/.cache".into()], &[]).is_empty());

        // Case 1: btrfs + others → "still apply" variant.
        let ex = vec!["**/.cache".to_string()];
        let w = exclude_warnings(&ex, &[m(MethodKind::Btrfs), m(MethodKind::Borg)]);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("ignored by btrfs-send") && w[0].contains("still apply"), "{:#?}", w);
        // btrfs ONLY → "only method" variant.
        let w = exclude_warnings(&ex, &[m(MethodKind::Btrfs)]);
        assert!(w[0].contains("only method"), "{w:?}");

        // Case 2: borg-only patterns under tar + squashfs → one warning each.
        let ex2 = vec!["re:(?i).*/[^/]*cache[^/]*(/|$)".to_string()];
        let w = exclude_warnings(&ex2, &[m(MethodKind::Borg), m(MethodKind::Tar), m(MethodKind::Squashfs)]);
        assert_eq!(w.len(), 2, "{w:?}");
        assert!(w[0].contains("tar:") && w[1].contains("squashfs:"), "{w:?}");
        // ...and none under borg alone.
        assert!(exclude_warnings(&ex2, &[m(MethodKind::Borg)]).is_empty());

        // Case 3: bare names under borg → use-**/ warning; tar/squashfs fine.
        let ex3 = vec!["cache".to_string()];
        let w = exclude_warnings(&ex3, &[m(MethodKind::Borg), m(MethodKind::Tar)]);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("borg:") && w[0].contains("**/name"), "{w:?}");

        // Clean: portable `**/` form + tar/borg/squashfs → nothing.
        assert!(exclude_warnings(&ex, &[m(MethodKind::Tar), m(MethodKind::Borg), m(MethodKind::Squashfs)]).is_empty());
    }

    /// B3 (Kyo 2026-12-23): the offline mount prefix parser — only
    /// `/mnt/keel-offline-<disk>` roots match; deeper paths pass through
    /// with the mount prefix intact.
    #[test]
    fn offline_mount_prefix_parses_the_convention() {
        let mp = std::path::Path::new("/mnt/keel-offline-nvme0n1");
        assert_eq!(offline_mount_prefix(&mp.join("@")), Some(mp.to_path_buf()));
        assert_eq!(offline_mount_prefix(&mp.join("@home/var/lib")), Some(mp.to_path_buf()));
        assert_eq!(offline_mount_prefix(mp), Some(mp.to_path_buf()));
        assert_eq!(offline_mount_prefix(std::path::Path::new("/home/kyo")), None);
        assert_eq!(offline_mount_prefix(std::path::Path::new("/mnt/backup")), None);
        assert_eq!(offline_mount_prefix(std::path::Path::new("/mnt/keel-offline-")), None);
        assert_eq!(offline_mount_prefix(std::path::Path::new("/x/mnt/keel-offline-sda")), None);
    }

    /// B3: the default subvolume is the directory carrying etc/fstab —
    /// a sibling without it never wins, and a bare mount yields None.
    #[test]
    fn discover_default_subvol_finds_the_etc_carrier() {
        let dir = std::env::temp_dir().join(format!("keel-defsubvol-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("@home")).unwrap();
        std::fs::create_dir_all(dir.join("@/etc")).unwrap();
        std::fs::write(dir.join("@/etc/fstab"), "# x\n").unwrap();
        assert_eq!(discover_default_subvol(&dir).as_deref(), Some("@"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(discover_default_subvol(&dir), None);
    }
}
